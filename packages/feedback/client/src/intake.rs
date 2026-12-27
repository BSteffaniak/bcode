//! The intake session and the turns that hand it new items.

use std::time::Duration;

use bcode_client::{BcodeClient, ClientError};
use std::fmt::Write as _;

use bcode_feedback_models::contract::client as endpoints;
use bcode_feedback_models::{
    Actor, ClaimIntakeSessionRequest, FEEDBACK_INTAKE_APP_ID, FeedbackChange, FeedbackItem,
    IntakeSession, triage_idempotency_key, validate_instructions,
};
use bcode_session_models::{
    SessionEvent, SessionEventKind, SessionHistoryDirection, SessionHistoryQuery, SessionId,
    SessionOrigin, TurnAdmission, TurnAdmissionMetadata, TurnContext, TurnContextBlock, TurnId,
    TurnOrigin, TurnRejectionReason,
};

use crate::{FeedbackClientError, call};

/// Standing instructions carried with every item. Durable so later turns, and summaries made
/// by compaction, still see what each turn was.
const INSTRUCTIONS: &str = "\
A person just gave the feedback in this message, or changed feedback you triaged before (the \
message then lists what changed). Triage it:
1. Search earlier feedback (feedback.search) for duplicates or related items and link them \
(feedback.link).
2. Record triage with feedback.triage: a one-line title, a summary of the problem and what they \
expected, category, severity and tags. Keep the fields the person set themselves. Put questions \
only the person can answer in open_questions instead of guessing, and do not ask again what \
they already answered.
3. Reply in a few sentences: what you recorded, what it relates to, and any question.
Use what you have learned about this person from earlier feedback in this conversation.";

/// Most bytes of the changes a re-triage turn lists; older changes are left out beyond it.
pub const MAX_CHANGES_BYTES: usize = 16 * 1024;
/// Most bytes of one quoted text in a listed change.
const MAX_QUOTE_BYTES: usize = 2 * 1024;

/// A submitted intake turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntakeReceipt {
    /// The intake session.
    pub session_id: SessionId,
    /// The turn triaging an item or deciding a batch of reports.
    pub turn_id: TurnId,
    /// Sequence of the accepted user message.
    pub accepted_event_sequence: u64,
}

/// Return the intake session, creating and claiming one when none exists or it was deleted.
///
/// Concurrent callers each create a candidate; exactly one claim wins, and the losers delete
/// their candidate and use the winner.
///
/// # Errors
/// * [`FeedbackClientError::IntakeIncompatible`] when this Bcode cannot even read the stored
///   session. One that it can read but not write is returned, and submitting to it fails.
/// * [`FeedbackClientError::IntakeOwnedElsewhere`] when another daemon owns it.
/// * [`FeedbackClientError::Intake`] when the session cannot be checked, created, or claimed.
/// * [`call`]'s errors when the stored session cannot be read or claimed in the store.
pub async fn ensure_intake_session(client: &BcodeClient) -> Result<SessionId, FeedbackClientError> {
    let current: IntakeSession = call::<endpoints::IntakeSessionEndpoint>(client, &()).await?;
    if let Some(id) = &current.session_id {
        let id: SessionId = id.parse().map_err(|_| {
            FeedbackClientError::Intake(format!("stored intake session {id} is not a session id"))
        })?;
        match client.session_summary(id).await {
            Ok(_) => return Ok(id),
            Err(ClientError::Server { code, .. }) if code == "session_not_found" => {}
            Err(ClientError::Server { code, message }) if is_unwritable_session_code(&code) => {
                return Err(FeedbackClientError::IntakeIncompatible {
                    session_id: id.to_string(),
                    message,
                });
            }
            Err(ClientError::Server { code, message })
                if is_owned_elsewhere_session_code(&code) =>
            {
                return Err(FeedbackClientError::IntakeOwnedElsewhere {
                    session_id: id.to_string(),
                    message,
                });
            }
            Err(error) => {
                return Err(FeedbackClientError::Intake(format!(
                    "intake session unavailable: {error}"
                )));
            }
        }
    }
    claim_new_intake_session(client, current.session_id).await
}

/// Replace an intake session this Bcode cannot write with a fresh one.
///
/// The replacement is claimed against `stale`, so when several dispatchers replace it at once,
/// exactly one fresh session wins and the others use it.
///
/// # Errors
/// [`FeedbackClientError::Intake`] when the fresh session cannot be created or claimed, or
/// [`call`]'s errors from the claim.
pub async fn replace_intake_session(
    client: &BcodeClient,
    stale: &str,
) -> Result<SessionId, FeedbackClientError> {
    claim_new_intake_session(client, Some(stale.to_owned())).await
}

/// Whether a daemon error code means this Bcode can read a session at most, never write it.
#[must_use]
pub fn is_unwritable_session_code(code: &str) -> bool {
    matches!(
        code,
        "session_requires_features"
            | "session_writer_incompatible"
            | "session_degraded_read_only"
            | "session_format_incompatible"
    )
}

/// Whether a daemon error code means another Bcode daemon owns the session right now, so this
/// daemon can neither read its canonical storage nor write to it until that owner releases it.
#[must_use]
pub fn is_owned_elsewhere_session_code(code: &str) -> bool {
    matches!(code, "session_active_elsewhere" | "session_database_locked")
}

async fn claim_new_intake_session(
    client: &BcodeClient,
    expected: Option<String>,
) -> Result<SessionId, FeedbackClientError> {
    let directory = bcode_config::default_state_dir().join("feedback");
    std::fs::create_dir_all(&directory).map_err(|error| {
        FeedbackClientError::Intake(format!("{}: {error}", directory.display()))
    })?;
    let mut origin = SessionOrigin::new(FEEDBACK_INTAKE_APP_ID);
    origin.app_display_name = Some("Feedback".into());
    let created = client
        .create_session_with_origin(Some("Feedback intake".into()), directory, Some(origin))
        .await
        .map_err(|error| {
            FeedbackClientError::Intake(format!("creating the intake session: {error}"))
        })?;
    let claimed: IntakeSession = call::<endpoints::ClaimIntakeSessionEndpoint>(
        client,
        &ClaimIntakeSessionRequest {
            expected,
            session_id: created.id.to_string(),
        },
    )
    .await?;
    let winner = claimed.session_id.ok_or_else(|| {
        FeedbackClientError::Intake("intake session claim returned nothing".into())
    })?;
    if winner != created.id.to_string() {
        // Another submitter won the race; this candidate never received a turn.
        let _ = client.delete_session(created.id).await;
    }
    winner.parse().map_err(|_| {
        FeedbackClientError::Intake(format!("intake session {winner} is not a session id"))
    })
}

/// Submit a recorded item to the intake session as a follow-up turn, as the first delivery
/// generation. Submission is idempotent per item; see [`submit_generation`].
///
/// # Errors
/// The failures of [`submit_generation`], as:
///
/// * [`FeedbackClientError::Invalid`] for [`SubmitFailure::Invalid`].
/// * [`FeedbackClientError::IntakeOwnedElsewhere`] for [`SubmitFailure::OwnedElsewhere`].
/// * [`FeedbackClientError::Intake`] for the others.
pub async fn submit_to_intake(
    client: &BcodeClient,
    session_id: SessionId,
    item: &FeedbackItem,
    app_instructions: Option<&str>,
) -> Result<IntakeReceipt, FeedbackClientError> {
    submit_generation(client, session_id, item, app_instructions, 1)
        .await
        .map_err(|failure| match failure {
            SubmitFailure::Invalid(message) => FeedbackClientError::Invalid(message),
            SubmitFailure::OwnedElsewhere(message) => FeedbackClientError::IntakeOwnedElsewhere {
                session_id: session_id.to_string(),
                message,
            },
            SubmitFailure::Transient(message)
            | SubmitFailure::Refused(message)
            | SubmitFailure::Unwritable(message) => FeedbackClientError::Intake(message),
        })
}

/// Why an intake turn was not admitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmitFailure {
    /// The request is malformed; resending it cannot succeed.
    Invalid(String),
    /// The daemon or session could not take the turn now; the same generation may be resent.
    Transient(String),
    /// The session refused or cancelled this generation's turn; resending it cannot succeed.
    Refused(String),
    /// This Bcode cannot write the intake session; it uses storage features this build lacks.
    Unwritable(String),
    /// Another Bcode daemon owns the intake session; it is usable here once that owner releases it.
    OwnedElsewhere(String),
}

/// Submit `generation` of an item's delivery to the intake session as a follow-up turn.
///
/// `app_instructions` tells the agent what the reporting application offers, such as its own
/// tools for capturing context around the feedback. Every submission of one generation uses
/// the same idempotency key, so the session admits at most one turn for it: resending after a
/// lost acknowledgement returns the turn already admitted.
///
/// # Errors
/// * [`SubmitFailure::Invalid`] when `app_instructions` is empty or longer than
///   [`bcode_feedback_models::MAX_APP_INSTRUCTIONS_BYTES`].
/// * [`SubmitFailure::Transient`] when the daemon cannot be reached, the session is
///   unavailable, or submitting fails in another way not listed here.
/// * [`SubmitFailure::Refused`] when the session's execution policy rejects the turn or the
///   generation's turn was cancelled before it started.
/// * [`SubmitFailure::Unwritable`] when this Bcode cannot write the session.
/// * [`SubmitFailure::OwnedElsewhere`] when another daemon owns the session.
pub async fn submit_generation(
    client: &BcodeClient,
    session_id: SessionId,
    item: &FeedbackItem,
    app_instructions: Option<&str>,
    generation: u32,
) -> Result<IntakeReceipt, SubmitFailure> {
    let context = intake_context(item, app_instructions)
        .map_err(|error| SubmitFailure::Invalid(error.to_string()))?;
    let admission = TurnAdmissionMetadata {
        origin: Some(TurnOrigin {
            producer: FEEDBACK_INTAKE_APP_ID.into(),
            correlation_id: Some(item.id.to_string()),
            display_label: Some(format!("Feedback {} · {}", item.id, item.app)),
        }),
        idempotency_key: Some(triage_idempotency_key(item.id, generation)),
        context,
        ..TurnAdmissionMetadata::default()
    };
    let receipt = match client
        .submit_turn(session_id, turn_text(&item.redacted()), admission)
        .await
        .map_err(|error| match error {
            ClientError::Server { code, message } if is_unwritable_session_code(&code) => {
                SubmitFailure::Unwritable(message)
            }
            ClientError::Server { code, message } if is_owned_elsewhere_session_code(&code) => {
                SubmitFailure::OwnedElsewhere(message)
            }
            error => SubmitFailure::Transient(format!("submitting to the intake session: {error}")),
        })? {
        TurnAdmission::Accepted(receipt)
        | TurnAdmission::Existing(receipt)
        | TurnAdmission::Deferred(receipt) => receipt,
        TurnAdmission::Rejected(TurnRejectionReason::SessionUnavailable) => {
            return Err(SubmitFailure::Transient(
                "the intake session is unavailable".into(),
            ));
        }
        TurnAdmission::Rejected(TurnRejectionReason::ExecutionPolicy) => {
            return Err(SubmitFailure::Refused(
                "the intake session's execution policy rejected the turn".into(),
            ));
        }
        TurnAdmission::CancelledBeforeStart(_) => {
            return Err(SubmitFailure::Refused(
                "the intake turn was cancelled before it started".into(),
            ));
        }
    };
    Ok(IntakeReceipt {
        session_id,
        turn_id: receipt.turn_id,
        accepted_event_sequence: receipt.accepted_event_sequence,
    })
}

/// Wait up to `timeout` for an intake turn to end and return the agent's reply.
///
/// `watcher` must have been created with [`BcodeClient::watch_session`] before the turn was
/// submitted, so its outcome cannot be missed.
///
/// `Ok` does not mean the turn succeeded: a failed or cancelled turn also returns its text, or a
/// sentence saying there was no reply.
///
/// # Errors
/// [`FeedbackClientError::Intake`] when observation fails or times out; the turn is not
/// cancelled.
pub async fn wait_for_reply(
    client: &BcodeClient,
    watcher: &mut bcode_client::SessionWatcher,
    receipt: &IntakeReceipt,
    timeout: Duration,
) -> Result<String, FeedbackClientError> {
    let outcome = watcher
        .wait_for_turn_outcome(&receipt.turn_id.to_string(), timeout)
        .await
        .map_err(|error| {
            FeedbackClientError::Intake(format!("waiting for the intake agent: {error}"))
        })?;
    let page = client
        .session_history_page(
            receipt.session_id,
            SessionHistoryQuery {
                cursor: None,
                limit: 64,
                direction: SessionHistoryDirection::Backward,
            },
        )
        .await
        .map_err(|error| {
            FeedbackClientError::Intake(format!("reading the intake reply: {error}"))
        })?;
    Ok(final_reply(&page.events, &receipt.turn_id)
        .unwrap_or_else(|| format!("The turn ended without a reply ({outcome:?}).")))
}

/// The text of `turn`'s last output position: the reply after its final tool round.
#[must_use]
pub fn final_reply(events: &[SessionEvent], turn: &TurnId) -> Option<String> {
    let mut segments: Vec<(u64, u32, &str)> = Vec::new();
    for event in events {
        match &event.kind {
            SessionEventKind::PositionedAssistantResponseSegment {
                turn_id,
                output_position,
                segment_order,
                text,
                ..
            } if *turn_id == turn.0 => {
                segments.push((output_position.get(), *segment_order, text));
            }
            SessionEventKind::AssistantResponseSegment {
                turn_id,
                segment_order,
                text,
                ..
            } if *turn_id == turn.0 => segments.push((0, *segment_order, text)),
            _ => {}
        }
    }
    let last = segments.iter().map(|(position, ..)| *position).max()?;
    segments.retain(|(position, ..)| *position == last);
    segments.sort_by_key(|(_, order, _)| *order);
    let reply: String = segments.iter().map(|(.., text)| *text).collect();
    (!reply.trim().is_empty()).then_some(reply)
}

/// The message of an item's intake turn: its text, or, when it changed since it was last
/// triaged, what changed and the fields the person set, then its text. `item` must already be
/// redacted.
#[must_use]
pub fn turn_text(item: &FeedbackItem) -> String {
    let last_triage = item
        .history
        .iter()
        .rposition(|event| matches!(event.change, FeedbackChange::Triaged { .. }));
    let Some(last_triage) = last_triage else {
        return item.text.clone();
    };
    let mut changes: Vec<String> = item.history[last_triage + 1..]
        .iter()
        .filter_map(|event| describe(&event.change, event.by))
        .collect();
    if changes.is_empty() {
        return item.text.clone();
    }
    // Keep the newest changes within the bound.
    let mut bytes = 0;
    let keep = changes
        .iter()
        .rev()
        .take_while(|change| {
            bytes += change.len() + 3;
            bytes <= MAX_CHANGES_BYTES
        })
        .count();
    let omitted = changes.len() - keep;
    changes.drain(..omitted);
    let mut text = format!(
        "{} changed since you triaged it.\n\nChanges since then:\n",
        item.id
    );
    if omitted > 0 {
        let _ = writeln!(text, "- ({omitted} earlier changes left out)");
    }
    for change in &changes {
        let _ = writeln!(text, "- {change}");
    }
    let fields = item.overrides.fields();
    if !fields.is_empty() {
        let names: Vec<String> = fields
            .iter()
            .map(|field| format!("{field:?}").to_lowercase())
            .collect();
        let _ = writeln!(
            text,
            "\nFields the person set, which keep their values: {}",
            names.join(", ")
        );
    }
    let _ = write!(text, "\nCurrent feedback:\n{}", item.text);
    text
}

/// One change as a line for the agent, or `None` for changes it does not need.
pub fn describe(change: &FeedbackChange, by: Actor) -> Option<String> {
    let who = match by {
        Actor::User => "The person",
        Actor::Agent => "An agent",
    };
    Some(match change {
        FeedbackChange::Edited { previous, .. } => format!(
            "{who} edited the text. Previous wording: {}",
            quote(previous)
        ),
        FeedbackChange::Note { text } => format!("{who} added a note: {}", quote(text)),
        FeedbackChange::Answered { question, answer } => {
            format!("{who} answered {}: {}", quote(question), quote(answer))
        }
        FeedbackChange::FieldsSet { fields } => {
            format!(
                "{who} set {}",
                serde_json::to_string(fields).unwrap_or_default()
            )
        }
        FeedbackChange::FieldsCleared { fields } => {
            let names: Vec<String> = fields
                .iter()
                .map(|field| format!("{field:?}").to_lowercase())
                .collect();
            format!("{who} handed {} back to triage", names.join(", "))
        }
        FeedbackChange::FacetSet { facet } => {
            format!("{who} set context {}={}", facet.key, facet.model_value())
        }
        FeedbackChange::FacetRemoved { key } => format!("{who} removed context {key}"),
        FeedbackChange::Attached { ordinal, name } => {
            format!("{who} attached {name} (attachment {ordinal})")
        }
        FeedbackChange::Detached { name, .. } => format!("{who} removed the attachment {name}"),
        FeedbackChange::StatusChanged { to, note, .. } => {
            let note = note.as_deref().map_or_default(quote);
            format!(
                "{who} set the status to {to:?}{}{note}",
                if note.is_empty() { "" } else { ": " }
            )
        }
        FeedbackChange::Linked { kind, target } => {
            format!("{who} linked it ({kind:?}) to {target}")
        }
        FeedbackChange::RetriageRequested { reason } => format!("Triage again because {reason}"),
        FeedbackChange::Occurred { repeat: false, .. } => "It was reported again".to_owned(),
        FeedbackChange::MergedInto { survivor, .. } => format!("{who} merged it into {survivor}"),
        FeedbackChange::Absorbed { loser, .. } => format!("{who} merged {loser} into it"),
        FeedbackChange::MergeUndone { other, .. } => format!("{who} undid its merge with {other}"),
        FeedbackChange::RegressionSuspected { .. } => {
            "It was reported again after a person verified it fixed".to_owned()
        }
        FeedbackChange::Triaged { .. }
        | FeedbackChange::Filed { .. }
        | FeedbackChange::Occurred { repeat: true, .. }
        | FeedbackChange::OccurrenceDetached { .. }
        | FeedbackChange::Decided { .. }
        | FeedbackChange::RegressionCleared
        | FeedbackChange::Unrecognized => return None,
    })
}

/// `text` quoted on one line, cut at [`MAX_QUOTE_BYTES`].
fn quote(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.len() <= MAX_QUOTE_BYTES {
        return format!("\"{flat}\"");
    }
    let mut end = MAX_QUOTE_BYTES;
    while !flat.is_char_boundary(end) {
        end -= 1;
    }
    format!("\"{}…\"", &flat[..end])
}

/// Durable context blocks describing the item; sensitive facet values are withheld.
///
/// # Errors
/// [`FeedbackClientError::Invalid`] when `app_instructions` is empty or longer than
/// [`bcode_feedback_models::MAX_APP_INSTRUCTIONS_BYTES`].
pub fn intake_context(
    item: &FeedbackItem,
    app_instructions: Option<&str>,
) -> Result<TurnContext, FeedbackClientError> {
    let mut blocks = vec![
        TurnContextBlock::new("feedback-item", format!("{}\n\n{INSTRUCTIONS}", item.id)),
        TurnContextBlock::new("app", item.app.clone()),
    ];
    if let Some(instructions) = app_instructions {
        validate_instructions(instructions)
            .map_err(|error| FeedbackClientError::Invalid(error.to_string()))?;
        blocks.push(TurnContextBlock::new("app-instructions", instructions));
    }
    if !item.facets.is_empty() {
        let facets = item
            .facets
            .iter()
            .map(|facet| format!("{}={}", facet.key, facet.model_value()))
            .collect::<Vec<_>>()
            .join("\n");
        blocks.push(TurnContextBlock::new("facets", facets));
    }
    Ok(TurnContext {
        blocks,
        ..TurnContext::default()
    })
}

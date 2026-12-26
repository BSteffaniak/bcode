//! Delivering uncertain reports to the intake agent and telling reporting sessions what became
//! of their reports.
//!
//! The intake agent receives a batch of reports in one turn, each with its shortlisted items
//! (their summaries, notes, history and occurrences), and settles each with
//! `feedback.adjudicate`. The turn's idempotency key derives from the batch key and generation,
//! so redelivery after a lost acknowledgement finds the turn already admitted.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use bcode_client::{BcodeClient, ClientError};
use bcode_feedback_models::contract::client as endpoints;
use bcode_feedback_models::{
    AdjudicationBatch, AdjudicationCase, AdjudicationFailedRequest, AdjudicationStartedRequest,
    FEEDBACK_INTAKE_APP_ID, FeedbackChange, FeedbackItem, LeaseAdjudicationRequest,
    MAX_ADJUDICATION_BATCH, NoticeQuery, NoticesShownRequest, ReportNotice, ReportReceipt,
    bounded_note, clip,
};
use bcode_session_models::{
    SessionEvent, SessionEventKind, SessionId, TurnAdmission, TurnAdmissionMetadata, TurnContext,
    TurnContextBlock, TurnOrigin, TurnRejectionReason,
};

use crate::dispatch::DELIVERY_LEASE;
use crate::intake::{IntakeReceipt, SubmitFailure, ensure_intake_session};
use crate::{FeedbackClientError, call};

/// Source id of the notices this module posts to reporting sessions.
pub const NOTICE_SOURCE: &str = bcode_feedback_models::FEEDBACK_PLUGIN_ID;
/// Notices posted per pass.
const NOTICES_PER_PASS: usize = 16;
/// Most bytes of one batch's turn text.
const MAX_BATCH_TEXT_BYTES: usize = 48 * 1024;
/// Most bytes of one quoted field in a batch.
const MAX_FIELD_BYTES: usize = 1024;

/// Standing instructions for a batch of reports.
const INSTRUCTIONS: &str = "\
Agents or the host reported problems with an application; an automatic filter could not tell \
whether each is a known problem. For every report in this message:
1. Compare it with its shortlisted items (feedback.get reads one in full; feedback.search finds \
others). The same problem means the same cause and fix, not just the same area or tool family.
2. Settle it with feedback.adjudicate: decision attach with the item it duplicates, new when it \
is a distinct problem, or related with the items it shares an area or likely fix with. When \
unsure, keep it separate: new or related. Give your reasoning; it is recorded.
3. Reports marked AUDIT were already attached by the filter: adjudicate them too, saying \
attach to the same item if you agree; your verdict is recorded and nothing changes.
4. If two existing items are the same problem, feedback.merge them (feedback.unmerge undoes it).
Reply with one line per report saying what you decided.";

/// Settle reports left received by an interruption, and held reports a cap may now allow.
///
/// One call takes at most 16 of them, oldest first.
///
/// # Errors
/// [`call`]'s errors.
pub async fn settle_reports(
    client: &BcodeClient,
) -> Result<Vec<ReportReceipt>, FeedbackClientError> {
    call::<endpoints::SettleReportsEndpoint>(client, &()).await
}

/// Lease and deliver the next batch of reports awaiting the intake agent.
///
/// Returns the admitted turn, or `None` when no batch was leased or its delivery failed.
///
/// # Errors
/// [`call`]'s errors when the store cannot be reached. Delivery failures are recorded on the
/// reports, to be retried or filed as new items (audits are dropped instead of filed).
pub async fn deliver_reports(
    client: &BcodeClient,
    holder: &str,
    ignore_retry_delay: bool,
) -> Result<Option<IntakeReceipt>, FeedbackClientError> {
    let batch: Option<AdjudicationBatch> = call::<endpoints::LeaseAdjudicationEndpoint>(
        client,
        &LeaseAdjudicationRequest {
            holder: holder.to_owned(),
            lease_ms: u64::try_from(DELIVERY_LEASE.as_millis()).unwrap_or(u64::MAX),
            limit: MAX_ADJUDICATION_BATCH,
            ignore_retry_delay,
        },
    )
    .await?;
    let Some(batch) = batch else {
        return Ok(None);
    };
    let outcome = match ensure_intake_session(client).await {
        Ok(session_id) => submit_batch(client, session_id, &batch)
            .await
            .map_err(|failure| (Some(session_id.to_string()), failure)),
        Err(FeedbackClientError::IntakeOwnedElsewhere {
            session_id,
            message,
        }) => Err((Some(session_id), SubmitFailure::OwnedElsewhere(message))),
        Err(error) => Err((None, SubmitFailure::Transient(error.to_string()))),
    };
    match outcome {
        Ok(receipt) => {
            let () = call::<endpoints::AdjudicationStartedEndpoint>(
                client,
                &AdjudicationStartedRequest {
                    key: batch.key.clone(),
                    holder: batch.holder.clone(),
                    session_id: receipt.session_id.to_string(),
                    turn_id: receipt.turn_id.to_string(),
                },
            )
            .await?;
            Ok(Some(receipt))
        }
        Err((session_id, failure)) => {
            let (reason, retry) = delivery_failure(session_id.as_deref(), failure);
            tracing::warn!(batch = %batch.key, %reason, "feedback: reports not delivered");
            let () = call::<endpoints::AdjudicationFailedEndpoint>(
                client,
                &AdjudicationFailedRequest {
                    key: batch.key.clone(),
                    holder: batch.holder.clone(),
                    reason: bounded_note(&reason),
                    retry,
                },
            )
            .await?;
            Ok(None)
        }
    }
}

/// The reason recorded on a batch's reports for `failure`, and whether to deliver it again.
///
/// While another daemon owns the intake session, the reports keep waiting: they are not filed
/// as new items unread, and the reason says how to free the session.
fn delivery_failure(session_id: Option<&str>, failure: SubmitFailure) -> (String, bool) {
    match failure {
        SubmitFailure::OwnedElsewhere(reason) => (
            crate::dispatch::owned_elsewhere_reason(
                session_id.unwrap_or("of feedback"),
                &reason,
                "the reports wait and are tried again, less often each time",
            ),
            true,
        ),
        SubmitFailure::Transient(reason) | SubmitFailure::Unwritable(reason) => (reason, true),
        SubmitFailure::Invalid(reason) | SubmitFailure::Refused(reason) => (reason, false),
    }
}

/// Submit `batch` to the intake session as one idempotent turn.
///
/// # Errors
/// A [`SubmitFailure`] saying whether resending can succeed.
pub async fn submit_batch(
    client: &BcodeClient,
    session_id: SessionId,
    batch: &AdjudicationBatch,
) -> Result<IntakeReceipt, SubmitFailure> {
    let admission = TurnAdmissionMetadata {
        origin: Some(TurnOrigin {
            producer: FEEDBACK_INTAKE_APP_ID.into(),
            correlation_id: Some(batch.key.clone()),
            display_label: Some(format!(
                "Feedback reports · {} to decide",
                batch.cases.len()
            )),
        }),
        idempotency_key: Some(batch.idempotency_key()),
        context: TurnContext {
            blocks: vec![TurnContextBlock::new("feedback-reports", INSTRUCTIONS)],
            ..TurnContext::default()
        },
        ..TurnAdmissionMetadata::default()
    };
    let receipt = match client
        .submit_turn(session_id, batch_text(batch), admission)
        .await
        .map_err(|error| match error {
            ClientError::Server { code, message } if crate::is_unwritable_session_code(&code) => {
                SubmitFailure::Unwritable(message)
            }
            ClientError::Server { code, message }
                if crate::is_owned_elsewhere_session_code(&code) =>
            {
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

/// The turn text of a batch: each report and its shortlist, bounded.
#[must_use]
pub fn batch_text(batch: &AdjudicationBatch) -> String {
    let mut text = format!("{} report(s) to decide.\n", batch.cases.len());
    for case in &batch.cases {
        let mut section = String::new();
        case_text(&mut section, case);
        if text.len() + section.len() > MAX_BATCH_TEXT_BYTES {
            let _ = writeln!(
                text,
                "\n(More reports are in this batch than fit; feedback.get and feedback.search \
                 have the rest.)"
            );
            break;
        }
        text.push_str(&section);
    }
    text
}

fn case_text(out: &mut String, case: &AdjudicationCase) {
    let report = &case.report;
    let _ = writeln!(
        out,
        "\n## {}{} — {} ({}, from {})",
        report.id,
        if case.audit { " AUDIT" } else { "" },
        report.report.title,
        report.report.app,
        report.reporter.kind.as_str()
    );
    if case.audit
        && let Some(item) = report.item
    {
        let _ = writeln!(out, "The filter attached it to {item}.");
    }
    if let Some(fingerprint) = &report.fingerprint {
        let _ = writeln!(out, "Fingerprint: {fingerprint}");
    }
    for (label, value) in [
        ("What happened", Some(&report.report.what_happened)),
        ("Expected", report.report.expected.as_ref()),
        ("Impact", report.report.impact.as_ref()),
        ("Evidence", report.report.evidence.as_ref()),
        ("Area", report.report.area.as_ref()),
    ] {
        if let Some(value) = value {
            let _ = writeln!(out, "{label}: {}", clip(value, MAX_FIELD_BYTES));
        }
    }
    if case.candidates.is_empty() {
        let _ = writeln!(out, "No shortlisted items; search if you suspect one.");
        return;
    }
    let _ = writeln!(out, "Shortlisted items:");
    for candidate in &case.candidates {
        let item = &candidate.item;
        let _ = writeln!(
            out,
            "- {} [{}] {} (filter score {:.2}; {})",
            item.id,
            item.status.as_str(),
            item.headline(),
            f64::from(candidate.score_permille) / 1000.0,
            candidate.signals.join(", ")
        );
        candidate_details(out, item);
    }
}

fn candidate_details(out: &mut String, item: &FeedbackItem) {
    if let Some(summary) = item
        .triage
        .as_ref()
        .and_then(|triage| triage.summary.as_ref())
    {
        let _ = writeln!(out, "  Summary: {}", clip(summary, MAX_FIELD_BYTES));
    } else {
        let _ = writeln!(out, "  Text: {}", clip(&item.text, MAX_FIELD_BYTES));
    }
    if let Some(summary) = &item.occurrence_summary {
        let _ = writeln!(
            out,
            "  Reported {} times in {} sessions",
            summary.count, summary.sessions
        );
    }
    for occurrence in item.occurrences.iter().take(3) {
        let _ = writeln!(
            out,
            "  Occurrence {} via {}: {}",
            occurrence.id,
            occurrence.matcher.as_str(),
            clip(&occurrence.context, 200)
        );
    }
    for event in item.history.iter().rev().take(5) {
        if let FeedbackChange::Note { text }
        | FeedbackChange::Decided {
            reasoning: text, ..
        } = &event.change
        {
            let _ = writeln!(out, "  Note: {}", clip(text, 400));
        }
    }
}

/// Tokens a turn used, from its usage observations in `events`: the largest cumulative
/// observation of each provider request, summed. `None` when there are none.
pub(crate) fn turn_tokens(events: &[SessionEvent], turn_id: &str) -> Option<u64> {
    let mut requests: BTreeMap<String, u64> = BTreeMap::new();
    for (index, event) in events.iter().enumerate() {
        if let SessionEventKind::ModelUsage {
            turn_id: turn,
            usage,
        } = &event.kind
            && turn == turn_id
        {
            let total = usage.total_tokens.map_or_else(
                || {
                    u64::from(usage.input_tokens.unwrap_or(0))
                        + u64::from(usage.output_tokens.unwrap_or(0))
                },
                u64::from,
            );
            let request = usage
                .request_id
                .clone()
                .unwrap_or_else(|| format!("observation-{index}"));
            let entry = requests.entry(request).or_default();
            *entry = (*entry).max(total);
        }
    }
    (!requests.is_empty()).then(|| requests.values().sum())
}

/// Tell reporting sessions what became of their reports, with a quiet one-line note each.
///
/// Returns how many notices were posted or given up on because they can never be shown. One
/// call handles at most 16.
///
/// # Errors
/// [`call`]'s errors.
pub async fn post_notices(client: &BcodeClient) -> Result<usize, FeedbackClientError> {
    let notices: Vec<ReportNotice> = call::<endpoints::PendingNoticesEndpoint>(
        client,
        &NoticeQuery {
            limit: NOTICES_PER_PASS,
        },
    )
    .await?;
    let mut done = Vec::new();
    for notice in &notices {
        let Ok(session_id) = notice.session_id.parse::<SessionId>() else {
            done.push(notice.report);
            continue;
        };
        match client
            .append_presentation_note(
                session_id,
                NOTICE_SOURCE.to_owned(),
                format!("feedback-report:{}", notice.report),
                notice.text.clone(),
                bcode_command::CommandTextFormat::PlainText,
            )
            .await
        {
            Ok(()) => done.push(notice.report),
            // A session that no longer exists will never show it.
            Err(ClientError::Server { code, .. }) if code == "session_not_found" => {
                done.push(notice.report);
            }
            Err(error) => {
                tracing::debug!(%error, report = %notice.report, "feedback: notice not posted yet");
            }
        }
    }
    let posted = done.len();
    if !done.is_empty() {
        let () =
            call::<endpoints::NoticesShownEndpoint>(client, &NoticesShownRequest { reports: done })
                .await?;
    }
    Ok(posted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_owned_elsewhere_keeps_reports_waiting_and_says_how_to_free_it() {
        let (reason, retry) = delivery_failure(
            Some("5508658a"),
            SubmitFailure::OwnedElsewhere("owned by another daemon".into()),
        );
        assert!(retry, "reports are not filed as new items unread");
        for part in [
            "owned by another daemon",
            "bcode session diagnose 5508658a",
            "bcode session release-owner 5508658a",
        ] {
            assert!(reason.contains(part), "{part} missing: {reason}");
        }
        assert_eq!(
            delivery_failure(None, SubmitFailure::Refused("no".into())),
            ("no".to_owned(), false)
        );
    }
}

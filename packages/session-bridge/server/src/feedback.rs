//! Feedback requests: recording and triaging feedback for the application.

use std::future::Future;
use std::pin::Pin;

use bcode_feedback_client::FeedbackClientError;
use bcode_feedback_models::{
    FeedbackChange, FeedbackItem, FeedbackStatus, RecordFeedbackRequest, RecordForTriageRequest,
    TriageDispatchState, TriageIntent,
};
use bcode_session_bridge_models::{
    BridgeError, BridgeResponse, FEEDBACK_REPORT_PROTOCOL_VERSION, FeedbackIntake,
};
use bcode_session_models::SessionId;

use crate::{Bridge, Handled};

/// `triage_error` code: delivery failed and will be retried; the item is queued.
pub const TRIAGE_QUEUED: &str = "feedback_triage_queued";
/// `triage_error` code: delivery stopped until a person asks again.
pub const TRIAGE_BLOCKED: &str = "feedback_triage_blocked";

/// A feedback failure with its stable code.
pub fn error(failure: &FeedbackClientError) -> BridgeError {
    BridgeError {
        code: failure.code().to_owned(),
        message: failure.to_string(),
    }
}

/// Error code for an item an application cannot decode at the negotiated protocol version.
pub const UNSUPPORTED_STATUS: &str = "feedback_status_unsupported";

/// Adapt a feedback response to the negotiated protocol `version`.
///
/// Sessions negotiated below [`FEEDBACK_REPORT_PROTOCOL_VERSION`] cannot decode statuses and
/// history changes added since, and drop an answer that contains one. Items with such a status,
/// like `merged`, are left out of pages, and reading one alone is refused with
/// [`UNSUPPORTED_STATUS`], naming the protocol that has it. When the request `changes` an item,
/// the change is already saved and must not look refused, or the application repeats it: the item
/// is returned as `dismissed`, the older status that also takes it out of the open ones. An item
/// returned alone comes without the newer history entries. Other responses pass through.
pub fn for_version(result: Handled, version: u32, changes: bool) -> Handled {
    if version >= FEEDBACK_REPORT_PROTOCOL_VERSION {
        return result;
    }
    match result {
        Ok(BridgeResponse::FeedbackPage(mut page)) => {
            page.items.retain(|item| older_status(item.status));
            Ok(BridgeResponse::FeedbackPage(page))
        }
        Ok(BridgeResponse::Feedback { item }) if changes || older_status(item.status) => {
            Ok(BridgeResponse::Feedback {
                item: older_item(item),
            })
        }
        Ok(BridgeResponse::FeedbackSubmitted {
            item,
            intake,
            triage_error,
        }) => Ok(BridgeResponse::FeedbackSubmitted {
            item: older_item(item),
            intake,
            triage_error,
        }),
        Ok(BridgeResponse::Feedback { item }) => Err(BridgeError {
            code: UNSUPPORTED_STATUS.to_owned(),
            message: format!(
                "{} has status {}, which needs session bridge protocol \
                 {FEEDBACK_REPORT_PROTOCOL_VERSION}; version {version} was negotiated: update \
                 the application",
                item.id,
                item.status.as_str()
            ),
        }),
        other => other,
    }
}

/// Whether a session below [`FEEDBACK_REPORT_PROTOCOL_VERSION`] knows the status.
const fn older_status(status: FeedbackStatus) -> bool {
    matches!(
        status,
        FeedbackStatus::Open
            | FeedbackStatus::AgentResolved
            | FeedbackStatus::Verified
            | FeedbackStatus::Dismissed
    )
}

/// Whether a session below [`FEEDBACK_REPORT_PROTOCOL_VERSION`] can decode the change. This names
/// the kinds it knows, so that a kind added later is left out.
const fn older_change(change: &FeedbackChange) -> bool {
    match change {
        FeedbackChange::StatusChanged { from, to, .. } => older_status(*from) && older_status(*to),
        FeedbackChange::Edited { .. }
        | FeedbackChange::Note { .. }
        | FeedbackChange::Answered { .. }
        | FeedbackChange::FieldsSet { .. }
        | FeedbackChange::FieldsCleared { .. }
        | FeedbackChange::FacetSet { .. }
        | FeedbackChange::FacetRemoved { .. }
        | FeedbackChange::Attached { .. }
        | FeedbackChange::Detached { .. }
        | FeedbackChange::Linked { .. }
        | FeedbackChange::Triaged { .. }
        | FeedbackChange::RetriageRequested { .. } => true,
        _ => false,
    }
}

/// The item as a session below [`FEEDBACK_REPORT_PROTOCOL_VERSION`] can decode it.
fn older_item(mut item: FeedbackItem) -> FeedbackItem {
    if !older_status(item.status) {
        item.status = FeedbackStatus::Dismissed;
    }
    item.merged_into = None;
    item.history.retain(|event| older_change(&event.change));
    item
}

impl Bridge {
    /// Record `item` together with the decision to triage it, then try to deliver it to the
    /// intake session at once.
    ///
    /// The item and its triage request are written in one transaction, so triage cannot be
    /// lost once the item is saved. When delivery cannot finish now and is not blocked, the item
    /// stays queued and the daemon's dispatcher delivers it later, even after this application is
    /// gone. The response reports either case in the item's `triage_dispatch` and in
    /// `triage_error`. With `claim`,
    /// the intake session is claimed for this bridge's registered tools before the turn
    /// starts, so the intake agent can call them; a failed claim does not stop triage. With
    /// `skip_triage`, the item is recorded as skipping triage and nothing is delivered.
    pub(crate) async fn feedback_submit(
        &self,
        item: &RecordFeedbackRequest,
        instructions: Option<&str>,
        claim: bool,
        skip_triage: bool,
    ) -> Handled {
        let triage = if skip_triage {
            TriageIntent::Skipped
        } else {
            TriageIntent::Requested {
                instructions: instructions.map(str::to_owned),
            }
        };
        let item = bcode_feedback_client::record_for_triage(
            &self.client,
            &RecordForTriageRequest {
                item: item.clone(),
                triage,
            },
        )
        .await
        .map_err(|failure| error(&failure))?;
        if skip_triage {
            return Ok(BridgeResponse::FeedbackSubmitted {
                item,
                intake: None,
                triage_error: None,
            });
        }
        let holder = bcode_feedback_client::holder("bridge");
        let claim_tools = |session_id: SessionId| -> Pin<
            Box<dyn Future<Output = Result<(), String>> + Send + '_>,
        > {
            Box::pin(async move {
                self.with_tools(|handle| async move { handle.claim_session(session_id).await })
                    .await
                    .map(|_| ())
                    .map_err(|error| error.message)
            })
        };
        let delivered = bcode_feedback_client::deliver(
            &self.client,
            item.id,
            &holder,
            claim.then_some(&claim_tools as bcode_feedback_client::ClaimIntake<'_>),
        )
        .await;
        Ok(match delivered {
            Ok(delivery) => {
                let triage_error = delivery.failure.map(|message| BridgeError {
                    code: failure_code(&delivery.item).to_owned(),
                    message,
                });
                BridgeResponse::FeedbackSubmitted {
                    intake: delivery
                        .intake
                        .map(|receipt| FeedbackIntake {
                            session_id: receipt.session_id.to_string(),
                            turn_id: receipt.turn_id.to_string(),
                        })
                        .or_else(|| started_intake(&delivery.item)),
                    item: delivery.item,
                    triage_error,
                }
            }
            // The store could not record the attempt; the request stays queued for the
            // daemon's dispatcher.
            Err(failure) => BridgeResponse::FeedbackSubmitted {
                item,
                intake: None,
                triage_error: Some(BridgeError {
                    code: TRIAGE_QUEUED.to_owned(),
                    message: failure.to_string(),
                }),
            },
        })
    }
}

/// The stable code of a failed delivery, from the state it left the item in.
fn failure_code(item: &FeedbackItem) -> &'static str {
    match item.triage_dispatch.as_ref().map(|dispatch| dispatch.state) {
        Some(TriageDispatchState::Blocked) => TRIAGE_BLOCKED,
        _ => TRIAGE_QUEUED,
    }
}

/// The intake turn an item's request already started, such as one another dispatcher
/// delivered first.
fn started_intake(item: &FeedbackItem) -> Option<FeedbackIntake> {
    let dispatch = item.triage_dispatch.as_ref()?;
    if dispatch.state != TriageDispatchState::Started {
        return None;
    }
    Some(FeedbackIntake {
        session_id: dispatch.session_id.clone()?,
        turn_id: dispatch.turn_id.clone()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    /// The `change` of every history entry that protocol 4 has. Its clients cannot decode others.
    const PROTOCOL_4_CHANGES: [&str; 13] = [
        "edited",
        "note",
        "answered",
        "fields_set",
        "fields_cleared",
        "facet_set",
        "facet_removed",
        "attached",
        "detached",
        "status_changed",
        "linked",
        "triaged",
        "retriage_requested",
    ];
    const PROTOCOL_4_STATUSES: [&str; 4] = ["open", "agent_resolved", "verified", "dismissed"];

    /// An item with every kind of change: first those that protocol 4 has, then newer ones.
    fn item(status: &str) -> FeedbackItem {
        let changes = [
            json!({"change": "edited", "previous": "a", "text": "b"}),
            json!({"change": "note", "text": "a"}),
            json!({"change": "answered", "question": "a", "answer": "b"}),
            json!({"change": "fields_set", "fields": {}}),
            json!({"change": "fields_cleared", "fields": []}),
            json!({"change": "facet_set", "facet": {"key": "a.b", "value": "c"}}),
            json!({"change": "facet_removed", "key": "a.b"}),
            json!({"change": "attached", "ordinal": 1, "name": "a"}),
            json!({"change": "detached", "ordinal": 1, "name": "a"}),
            json!({"change": "status_changed", "from": "open", "to": "dismissed"}),
            json!({"change": "linked", "kind": "related", "target": 2}),
            json!({"change": "triaged", "title": "a"}),
            json!({"change": "retriage_requested", "reason": "a"}),
            json!({"change": "status_changed", "from": "open", "to": "merged"}),
            json!({"change": "status_changed", "from": "merged", "to": "open"}),
            json!({"change": "filed", "report": 1, "reporter": "agent"}),
            json!({"change": "occurred", "occurrence": 1, "matcher": "origin",
                   "score_permille": 1000}),
            json!({"change": "occurrence_detached", "occurrence": 1}),
            json!({"change": "decided", "report": 1, "decision": "new", "reasoning": "a"}),
            json!({"change": "merged_into", "survivor": 2, "merge": 1, "reasoning": "a"}),
            json!({"change": "absorbed", "loser": 2, "merge": 1, "occurrences": 0, "notes": 0}),
            json!({"change": "merge_undone", "merge": 1, "other": 2}),
            json!({"change": "regression_suspected"}),
            json!({"change": "regression_cleared"}),
            json!({"change": "of_a_later_build"}),
        ];
        let history = changes.map(|mut change| {
            change["at_ms"] = 1.into();
            change["by"] = "user".into();
            change
        });
        serde_json::from_value(json!({
            "id": 1, "app": "app", "text": "text", "created_at_ms": 1, "updated_at_ms": 1,
            "triage_state": "pending", "status": status, "merged_into": 2, "history": history,
        }))
        .expect("item")
    }

    fn assert_decodable_by_protocol_4(answer: &BridgeResponse) -> Value {
        let item = serde_json::to_value(answer).expect("json")["item"].take();
        let known = |value: &Value, names: &[&str]| {
            assert!(
                value.as_str().is_some_and(|name| names.contains(&name)),
                "{value} in {item}"
            );
        };
        known(&item["status"], &PROTOCOL_4_STATUSES);
        assert_eq!(item.get("merged_into"), None);
        let history = item["history"].as_array().expect("history");
        assert_eq!(history.len(), PROTOCOL_4_CHANGES.len(), "{item}");
        for event in history {
            known(&event["change"], &PROTOCOL_4_CHANGES);
            for status in ["from", "to"].iter().filter_map(|side| event.get(side)) {
                known(status, &PROTOCOL_4_STATUSES);
            }
        }
        item
    }

    #[test]
    fn protocol_4_receives_only_the_statuses_and_changes_that_it_has() {
        let single = |status| BridgeResponse::Feedback { item: item(status) };
        for (status, shown) in [
            ("open", "open"),
            ("merged", "dismissed"),
            ("new", "dismissed"),
        ] {
            let submitted = BridgeResponse::FeedbackSubmitted {
                item: item(status),
                intake: None,
                triage_error: None,
            };
            for answer in [single(status), submitted] {
                let answer = for_version(Ok(answer), 4, true).expect("the change is saved");
                assert_eq!(assert_decodable_by_protocol_4(&answer)["status"], shown);
            }
        }
        let read = for_version(Ok(single("open")), 4, false).expect("open items can be read");
        assert_decodable_by_protocol_4(&read);
        let refused = for_version(Ok(single("merged")), 4, false).expect_err("needs protocol 5");
        assert_eq!(refused.code, UNSUPPORTED_STATUS);
    }

    #[test]
    fn protocol_5_receives_items_as_they_are() {
        let answer = BridgeResponse::Feedback {
            item: item("merged"),
        };
        let same = for_version(Ok(answer.clone()), FEEDBACK_REPORT_PROTOCOL_VERSION, true);
        assert_eq!(same.expect("answer"), answer);
    }
}

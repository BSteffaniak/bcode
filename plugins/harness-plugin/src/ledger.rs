//! The outcome ledger behind `harness.ledger`, and its bounded summaries in `harness.context`
//! and `harness.queue`.
//!
//! The host keeps the ledger as durable state of the calling session. This module shapes
//! requests and presents bounded results; the continuation gate (loop plugin) decides what the
//! ledger means for continuing a turn.

use bcode_session_models::outcome_ledger::{
    MAX_LEDGER_CHANGES, MAX_LEDGER_CHILDREN, MAX_LEDGER_EVIDENCE, MAX_LEDGER_EVIDENCE_BYTES,
    MAX_LEDGER_ITEM_TEXT_BYTES, MAX_LEDGER_ITEMS, MAX_LEDGER_REASON_BYTES, MAX_SUMMARY_ITEMS,
    MAX_SUMMARY_TEXT_BYTES, NATIVE_DELEGATION_LEDGER_OPERATION, NativeLedgerChange,
    NativeLedgerItemView, NativeLedgerRequest, NativeLedgerResponse,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::delegation::{ManagedApplication, Outcome};

/// Read and update the outcome ledger.
pub const LEDGER_TOOL: &str = "harness.ledger";

/// `harness.ledger` input: changes applied in order, all or none; none only reads.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LedgerInput {
    /// Changes, at most [`MAX_LEDGER_CHANGES`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<NativeLedgerChange>,
}

impl LedgerInput {
    fn request(&self) -> Result<NativeLedgerRequest, String> {
        let request = NativeLedgerRequest {
            changes: self.changes.clone(),
        };
        request.validate()?;
        Ok(request)
    }

    /// Validate the input.
    ///
    /// # Errors
    ///
    /// * Too many changes, or any invalid change.
    pub fn validate(&self) -> Result<(), String> {
        self.request().map(drop)
    }

    /// Whether the invocation only reads.
    #[must_use]
    pub const fn read_only(&self) -> bool {
        self.changes.is_empty()
    }
}

fn read(app: &dyn ManagedApplication) -> Option<NativeLedgerResponse> {
    crate::native::call::<NativeLedgerResponse>(
        app,
        NATIVE_DELEGATION_LEDGER_OPERATION,
        &NativeLedgerRequest::default(),
    )
    .ok()
}

fn present(response: &NativeLedgerResponse) -> Value {
    let mut output = json!({
        "counts": response.counts,
        "items": response.items,
    });
    if !response.skipped.is_empty() {
        output["skipped"] = json!(response.skipped);
    }
    output
}

/// `harness.ledger`: apply changes, then show the ledger.
#[must_use]
pub fn ledger(app: &dyn ManagedApplication, input: &LedgerInput) -> Outcome {
    let request = match input.request() {
        Ok(request) => request,
        Err(message) => {
            return Outcome::error(
                json!({"status":"failed","reason":"invalid_request","hint":message}),
            );
        }
    };
    match crate::native::call::<NativeLedgerResponse>(
        app,
        NATIVE_DELEGATION_LEDGER_OPERATION,
        &request,
    ) {
        Ok(response) => {
            let mut output = if response.items.is_empty() {
                json!({
                    "items": [],
                    "note": "This session's outcome ledger is empty. Record each outcome the user asked for with an add change.",
                })
            } else {
                present(&response)
            };
            if response.delegated_worker {
                output["note"] = Value::String(WORKER_NOTE.to_owned());
            }
            Outcome::ok(output)
        }
        Err(failure) => crate::native::native_failure(None, "ledger", &failure),
    }
}

/// Shown when a delegated worker (a child with no children or queue of its own) uses the
/// ledger. The call still applies: refusing would break a child that records outcomes just
/// before it delegates, and the note steers an ordinary worker back to its handoff.
const WORKER_NOTE: &str = "This session is a delegated worker: it has a parent and no delegated children or queued tasks of its own. The outcome ledger records the user's requested outcomes for the coordinating session, and Bcode does not continue a worker's turns for its ledger. Report your outcome, its evidence and anything unfinished or blocked in your final response, which is your handoff to the coordinator. Use the ledger only if you delegate or queue work of your own.";

fn summary_item(item: &NativeLedgerItemView) -> Value {
    let mut value = json!({
        "id": item.id,
        "state": item.state,
        "text": bcode_session_models::delegation::bounded_single_line(&item.text, MAX_SUMMARY_TEXT_BYTES),
    });
    if let Some(reason) = &item.reason {
        value["reason"] = json!(bcode_session_models::delegation::bounded_single_line(
            reason,
            MAX_SUMMARY_TEXT_BYTES
        ));
    }
    if !item.tasks.is_empty() {
        value["tasks"] = json!(item.tasks.len());
    }
    if !item.children.is_empty() {
        value["children"] = json!(item.children.len());
    }
    value
}

/// A bounded summary of the ledger for `harness.context`: counts and the open (actionable or
/// blocked) items. `None` when the ledger is empty or cannot be read.
#[must_use]
pub fn context_summary(app: &dyn ManagedApplication) -> Option<Value> {
    let response = read(app).filter(|response| !response.items.is_empty())?;
    let open = response
        .items
        .iter()
        .filter(|item| item.state != bcode_session_models::outcome_ledger::OutcomeState::Delivered)
        .collect::<Vec<_>>();
    let mut summary = json!({
        "counts": response.counts,
        "open_items": open
            .iter()
            .take(MAX_SUMMARY_ITEMS)
            .map(|item| summary_item(item))
            .collect::<Vec<_>>(),
    });
    if open.len() > MAX_SUMMARY_ITEMS {
        summary["open_items_omitted"] = json!(open.len() - MAX_SUMMARY_ITEMS);
    }
    Some(summary)
}

/// The states and texts of the ledger items `references` name, for `harness.queue`. Empty when
/// nothing is referenced or the ledger cannot be read.
#[must_use]
pub fn referenced_items(app: &dyn ManagedApplication, references: &[&str]) -> Value {
    if references.is_empty() {
        return Value::Null;
    }
    let Some(response) = read(app) else {
        return Value::Null;
    };
    let items = response
        .items
        .iter()
        .filter(|item| references.contains(&item.id.as_str()))
        .take(MAX_LEDGER_ITEMS)
        .map(|item| {
            (
                item.id.clone(),
                json!({
                    "state": item.state,
                    "text": bcode_session_models::delegation::bounded_single_line(&item.text, MAX_SUMMARY_TEXT_BYTES),
                }),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    if items.is_empty() {
        Value::Null
    } else {
        Value::Object(items)
    }
}

/// Model-facing tool description and schema.
#[must_use]
pub fn definition() -> bcode_tool::ToolDefinition {
    let state =
        json!({"type":"string", "enum":["not_started","in_progress","delivered","blocked"]});
    bcode_tool::ToolDefinition {
        name: LEDGER_TOOL.into(),
        description: format!(
            "Record and track the outcomes the user asked for in this coordinating session's outcome ledger. For coordinators only: a delegated worker reports its outcome, evidence and anything unfinished through its final response (its handoff) instead of a ledger of its own. Call it with no changes to read the ledger. Changes (applied in order, all or none): add (id, text: one requested outcome in the user's terms; optional state), update (id; state, evidence to attach, or new text; blocked requires a reason), link (id; queue task IDs or keys and/or child session_ids working on it), remove (id; for items recorded by mistake). States: not_started, in_progress, delivered (attach evidence of how you verified it), blocked (with the concrete reason only the user or an external party can resolve). Queue tasks can also name items in harness.enqueue's ledger_refs. While actionable items remain and nothing is running or queued, Bcode continues your turn automatically, so keep states current. At most {MAX_LEDGER_ITEMS} items, {MAX_LEDGER_EVIDENCE} evidence entries per item (oldest dropped first)."
        ),
        input_schema: json!({"type":"object", "additionalProperties":false, "properties": {
            "changes": {"type":"array", "maxItems": MAX_LEDGER_CHANGES, "items": {
                "type":"object", "required":["action","id"], "properties": {
                    "action": {"type":"string", "enum":["add","update","link","remove"]},
                    "id": {"type":"string", "description":"Short stable item id, unique in this ledger (for example \"login-flow\")."},
                    "text": {"type":"string", "maxLength": MAX_LEDGER_ITEM_TEXT_BYTES, "description":"add/update: the requested outcome."},
                    "state": state,
                    "reason": {"type":"string", "maxLength": MAX_LEDGER_REASON_BYTES, "description":"Required with state blocked: what blocks it."},
                    "evidence": {"type":"array", "maxItems": MAX_LEDGER_EVIDENCE, "items": {"type":"string", "maxLength": MAX_LEDGER_EVIDENCE_BYTES}, "description":"update: how delivery was verified (test run, commit, file)."},
                    "tasks": {"type":"array", "maxItems": MAX_LEDGER_CHILDREN, "items": {"type":"string"}, "description":"link: queue task IDs or keys."},
                    "children": {"type":"array", "maxItems": MAX_LEDGER_CHILDREN, "items": {"type":"string"}, "description":"link: child session_ids delegated by this session."},
                },
            }},
        }}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delegation::CallFailure;
    use std::cell::RefCell;

    struct Recorder {
        calls: RefCell<Vec<(String, Value)>>,
        reply: Value,
    }

    impl ManagedApplication for Recorder {
        fn call(&self, operation: &str, payload: Value) -> Result<Value, CallFailure> {
            self.calls
                .borrow_mut()
                .push((operation.to_owned(), payload));
            Ok(self.reply.clone())
        }
    }

    fn ledger_reply() -> Value {
        json!({
            "counts": {"not_started": 1, "in_progress": 0, "delivered": 1, "blocked": 1},
            "items": [
                {"id":"login","text":"Users can log in","state":"not_started","tasks":[{"task_id": bcode_session_models::SessionId::new(), "key":"lane-a", "state":"queued"}]},
                {"id":"docs","text":"Docs","state":"delivered","evidence":["docs/login.md"]},
                {"id":"deploy","text":"Deploy","state":"blocked","reason":"no credentials"},
            ],
        })
    }

    #[test]
    fn changes_are_validated_before_the_host_and_reads_are_read_only() {
        let recorder = Recorder {
            calls: RefCell::default(),
            reply: ledger_reply(),
        };
        let input: LedgerInput = serde_json::from_value(
            json!({"changes":[{"action":"update","id":"deploy","state":"blocked"}]}),
        )
        .unwrap();
        assert!(!input.read_only());
        let outcome = ledger(&recorder, &input);
        assert_eq!(outcome.output["reason"], "invalid_request");
        assert!(recorder.calls.borrow().is_empty());
        let read = LedgerInput::default();
        assert!(read.read_only());
        let outcome = ledger(&recorder, &read);
        assert!(!outcome.is_error);
        assert_eq!(outcome.output["counts"]["blocked"], 1);
        assert_eq!(outcome.output["items"][0]["tasks"][0]["key"], "lane-a");
        let calls = recorder.calls.borrow();
        assert_eq!(calls[0].0, NATIVE_DELEGATION_LEDGER_OPERATION);
        assert_eq!(calls[0].1, json!({}));
    }

    #[test]
    fn delegated_workers_are_pointed_at_their_handoff() {
        let mut reply = ledger_reply();
        reply["delegated_worker"] = json!(true);
        let recorder = Recorder {
            calls: RefCell::default(),
            reply,
        };
        let outcome = ledger(&recorder, &LedgerInput::default());
        assert!(!outcome.is_error);
        let note = outcome.output["note"].as_str().unwrap();
        assert!(note.contains("delegated worker") && note.contains("final response"));
        // The ledger is still shown.
        assert_eq!(outcome.output["counts"]["blocked"], 1);
        let coordinator = Recorder {
            calls: RefCell::default(),
            reply: ledger_reply(),
        };
        assert!(
            ledger(&coordinator, &LedgerInput::default())
                .output
                .get("note")
                .is_none()
        );
    }

    #[test]
    fn context_summaries_list_open_items_only() {
        let recorder = Recorder {
            calls: RefCell::default(),
            reply: ledger_reply(),
        };
        let summary = context_summary(&recorder).unwrap();
        let ids: Vec<_> = summary["open_items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(ids, ["login", "deploy"]);
        assert_eq!(summary["open_items"][0]["tasks"], 1);
        assert_eq!(summary["open_items"][1]["reason"], "no credentials");
        let empty = Recorder {
            calls: RefCell::default(),
            reply: json!({"counts": {"not_started":0,"in_progress":0,"delivered":0,"blocked":0}, "items": []}),
        };
        assert!(context_summary(&empty).is_none());
    }

    #[test]
    fn queue_references_resolve_to_item_states() {
        let recorder = Recorder {
            calls: RefCell::default(),
            reply: ledger_reply(),
        };
        let items = referenced_items(&recorder, &["login", "unknown"]);
        assert_eq!(items["login"]["state"], "not_started");
        assert!(items.get("unknown").is_none());
        assert_eq!(referenced_items(&recorder, &[]), Value::Null);
    }
}

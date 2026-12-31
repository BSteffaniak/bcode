//! The outcome ledger behind `harness.ledger`, and its bounded summaries in `harness.context`
//! and `harness.queue`.
//!
//! The host keeps the ledger as durable state of the calling session. This module shapes
//! requests and presents bounded results; the host keeps a turn open while actionable (not
//! started or in progress) items remain.

use bcode_plugin_sdk::InvocationHostPort;
use bcode_session_models::delegation::MAX_DELEGATION_ID_BYTES;
use bcode_session_models::native_delegation_bpdl::native_delegation::client;
use bcode_session_models::outcome_ledger::{
    MAX_LEDGER_CHANGES, MAX_LEDGER_CHILDREN, MAX_LEDGER_EVIDENCE, MAX_LEDGER_EVIDENCE_BYTES,
    MAX_LEDGER_ITEM_TEXT_BYTES, MAX_LEDGER_ITEMS, MAX_LEDGER_REASON_BYTES, MAX_SUMMARY_ITEMS,
    MAX_SUMMARY_TEXT_BYTES, NativeLedgerChange, NativeLedgerItemView, NativeLedgerRequest,
    NativeLedgerResponse,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::delegation::Outcome;

/// Read and update the outcome ledger.
pub const LEDGER_TOOL: &str = "harness.ledger";

/// `harness.ledger` input: changes applied in order, all or none; none only reads.
///
/// Queue tasks that cannot be linked are the exception: they are reported as `skipped`, and the
/// changes still apply.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LedgerInput {
    /// Changes, at most [`MAX_LEDGER_CHANGES`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<NativeLedgerChange>,
}

impl LedgerInput {
    pub(crate) fn parse(arguments: &Value) -> Result<Self, String> {
        let mut arguments = arguments.clone();
        if let Some(changes) = arguments.get_mut("changes").and_then(Value::as_array_mut) {
            // Strict providers can leave null placeholders inside an action union.
            for change in changes.iter_mut().filter_map(Value::as_object_mut) {
                let optional: &[&str] = match change.get("action").and_then(Value::as_str) {
                    Some("update") => &["evidence"],
                    Some("link") => &["tasks", "children"],
                    _ => &[],
                };
                change.retain(|key, value| !value.is_null() || !optional.contains(&key.as_str()));
            }
        }
        Self::deserialize(&arguments).map_err(|_| {
            // Serde errors can echo arbitrary keys and values. Report only trusted rules.
            if let Some(changes) = arguments.get("changes").and_then(Value::as_array) {
                for (index, change) in changes.iter().enumerate() {
                    if NativeLedgerChange::deserialize(change).is_err() {
                        let rule = match change.get("action").and_then(Value::as_str) {
                            Some("add" | "update") if change.get("state").is_some_and(|state| !state.is_null() && bcode_session_models::outcome_ledger::OutcomeState::deserialize(state).is_err()) => "state must be not_started, in_progress, delivered or blocked",
                            Some("add") => "add requires string id and text; only state and reason are optional. Attach evidence with a separate update",
                            Some("update") => "update requires string id; use only state, reason, text (strings) or evidence (array of strings)",
                            Some("link") => "link requires string id and arrays of tasks (keys or IDs) or children (session UUIDs)",
                            Some("remove") => "remove accepts only action and a string id",
                            _ => "use an object with action add, update, link or remove",
                        };
                        return format!("invalid {LEDGER_TOOL} changes[{index}]: {rule}");
                    }
                }
            }
            format!("invalid {LEDGER_TOOL} arguments: pass only a changes array, or {{}} to read")
        })
    }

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

async fn read(host: &InvocationHostPort) -> Option<NativeLedgerResponse> {
    crate::native::call::<client::LedgerEndpoint>(host, &NativeLedgerRequest::default())
        .await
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
pub async fn ledger(host: &InvocationHostPort, input: &LedgerInput) -> Outcome {
    let request = match input.request() {
        Ok(request) => request,
        Err(message) => {
            return Outcome::error(
                json!({"status":"failed","reason":"invalid_request","hint":message}),
            );
        }
    };
    match crate::native::call::<client::LedgerEndpoint>(host, &request).await {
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
            } else if !response.verify_blockers.is_empty() {
                output["verify_blockers"] = json!(response.verify_blockers);
                output["note"] = json!(
                    "Before answering, check each reason in verify_blockers once. If you can resolve it yourself, reopen the item and do the work. Otherwise leave it blocked and tell the user exactly what you need from them or an outside party."
                );
            }
            Outcome::ok(output)
        }
        Err(failure) => crate::native::native_failure(None, "ledger", &failure),
    }
}

/// Shown when a delegated worker (a child with no active children or queue tasks of its own) uses
/// the ledger. The call still applies: refusing would break a child that records outcomes just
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
pub async fn context_summary(host: &InvocationHostPort) -> Option<Value> {
    let response = read(host)
        .await
        .filter(|response| !response.items.is_empty())?;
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

/// The states and texts of the ledger items `references` name, for `harness.queue`. `Null` when
/// no item is found or the ledger cannot be read.
#[must_use]
pub async fn referenced_items(host: &InvocationHostPort, references: &[&str]) -> Value {
    if references.is_empty() {
        return Value::Null;
    }
    let Some(response) = read(host).await else {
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
    let id = json!({"type":"string", "minLength":1, "maxLength":MAX_DELEGATION_ID_BYTES,
        "description":"Stable item id, e.g. login-flow. No surrounding whitespace or control characters."});
    let text = json!({"type":"string", "minLength":1, "maxLength":MAX_LEDGER_ITEM_TEXT_BYTES});
    let state =
        json!({"type":"string", "enum":["not_started","in_progress","delivered","blocked"]});
    let reason = json!({"type":"string", "minLength":1, "maxLength":MAX_LEDGER_REASON_BYTES,
        "description":"Required only with state blocked; omit otherwise."});
    let evidence = json!({"type":"array", "maxItems":MAX_LEDGER_EVIDENCE,
        "items":{"type":"string", "minLength":1, "maxLength":MAX_LEDGER_EVIDENCE_BYTES},
        "description":"How delivery was verified (test run, commit, file)."});
    let tasks = json!({"type":"array", "maxItems":MAX_LEDGER_CHILDREN,
        "items":{"type":"string", "minLength":1, "maxLength":MAX_DELEGATION_ID_BYTES},
        "description":"Queue task IDs or keys."});
    let children = json!({"type":"array", "maxItems":MAX_LEDGER_CHILDREN,
        "items":{"type":"string"}, "description":"Delegated child session UUIDs."});
    bcode_tool::ToolDefinition {
        name: LEDGER_TOOL.into(),
        description: format!(
            "Record and track the outcomes the user asked for in this coordinating session's outcome ledger. For coordinators only: a delegated worker reports its outcome, evidence and anything unfinished through its final response (its handoff) instead of a ledger of its own. Call it with no changes to read the ledger. Changes (applied in order, all or none): add (id, text: one requested outcome in the user's terms; optional state), update (id; state, evidence to attach, or new text; blocked requires a reason), link (id; queue task IDs or keys and/or child session_ids working on it), remove (id; for items recorded by mistake). States: not_started, in_progress, delivered (attach evidence via update, not add), blocked (with the concrete reason only the user or an external party can resolve). Queue tasks can also name items in harness.enqueue's ledger_refs. While actionable items remain and nothing is running or queued, Bcode continues your turn automatically, so keep states current. Use nonblank strings; length limits count UTF-8 bytes. At most {MAX_LEDGER_ITEMS} items, {MAX_LEDGER_EVIDENCE} evidence entries per item (oldest dropped first)."
        ),
        input_schema: json!({"type":"object", "additionalProperties":false, "properties": {
            "changes": {"type":"array", "maxItems": MAX_LEDGER_CHANGES, "items": {
                "anyOf": [
                    {"type":"object", "additionalProperties":false, "required":["action","id","text"], "properties":{
                        "action":{"type":"string","enum":["add"]}, "id":id, "text":text, "state":state, "reason":reason
                    }},
                    {"type":"object", "additionalProperties":false, "required":["action","id"], "properties":{
                        "action":{"type":"string","enum":["update"]}, "id":id, "state":state, "reason":reason, "text":text, "evidence":evidence
                    }},
                    {"type":"object", "additionalProperties":false, "required":["action","id"], "properties":{
                        "action":{"type":"string","enum":["link"]}, "id":id, "tasks":tasks, "children":children
                    }},
                    {"type":"object", "additionalProperties":false, "required":["action","id"], "properties":{
                        "action":{"type":"string","enum":["remove"]}, "id":id
                    }}
                ]
            }},
        }}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_host::{TestHost, now};

    #[test]
    fn schema_limits_fields_by_action() {
        let schema = definition().input_schema;
        let variants = schema["properties"]["changes"]["items"]["anyOf"]
            .as_array()
            .unwrap();
        assert_eq!(variants.len(), 4);
        for variant in variants {
            assert_eq!(variant["additionalProperties"], false);
            let fields = &variant["properties"];
            let action = &fields["action"]["enum"][0];
            assert_eq!(fields.get("evidence").is_some(), action == "update");
            assert_eq!(fields.get("tasks").is_some(), action == "link");
            assert_eq!(
                variant["required"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("text")),
                action == "add"
            );
        }
    }

    #[test]
    fn preparation_reports_the_bad_change_without_echoing_input() {
        use crate::delegation::SimpleInvocation;
        for (bad, hint) in [
            (
                json!({"action":"add","id":"x","text":"x","evidence":["private"]}),
                "separate update",
            ),
            (
                json!({"action":"update","id":"x","evidence":"private"}),
                "array of strings",
            ),
            (
                json!({"action":"link","id":"x","children":["private"]}),
                "UUIDs",
            ),
            (
                json!({"action":"remove","id":"x","private":true}),
                "only action",
            ),
            (
                json!({"action":"update","id":"x","state":"private"}),
                "state must be",
            ),
            (
                json!({"action":"update","id":"x","state":"blocked"}),
                "requires a reason",
            ),
        ] {
            let args = json!({"changes":[{"action":"add","id":"x","text":"x"}, bad]});
            let error = SimpleInvocation::parse(LEDGER_TOOL, &args).unwrap_err();
            assert!(
                error.contains("changes[1]") && error.contains(hint),
                "{error}"
            );
            assert!(!error.contains("private"));
        }
    }

    #[test]
    fn optional_arrays_can_be_omitted_or_null_in_action_variants() {
        let input = LedgerInput::parse(&json!({"changes":[
            {"action":"add","id":"x","text":"x"},
            {"action":"update","id":"x","state":"in_progress","evidence":null},
            {"action":"link","id":"x","tasks":["lane"],"children":null},
            {"action":"remove","id":"x"}
        ]}))
        .unwrap();
        input.validate().unwrap();
        assert_eq!(input.changes.len(), 4);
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
        let recorder = TestHost::answering(ledger_reply());
        let input: LedgerInput = serde_json::from_value(
            json!({"changes":[{"action":"update","id":"deploy","state":"blocked"}]}),
        )
        .unwrap();
        assert!(!input.read_only());
        let outcome = now(ledger(&recorder, &input));
        assert_eq!(outcome.output["reason"], "invalid_request");
        assert_eq!(recorder.calls(), []);
        let read = LedgerInput::default();
        assert!(read.read_only());
        let outcome = now(ledger(&recorder, &read));
        assert!(!outcome.is_error);
        assert_eq!(outcome.output["counts"]["blocked"], 1);
        assert_eq!(outcome.output["items"][0]["tasks"][0]["key"], "lane-a");
        let calls = recorder.calls();
        assert_eq!(
            calls[0].0,
            bcode_session_models::native_delegation_bpdl::native_delegation::OP_LEDGER.as_str()
        );
        assert_eq!(calls[0].1, json!({"request": {"changes": []}}));
    }

    #[test]
    fn new_blockers_are_checked_in_the_tool_reply() {
        let mut reply = ledger_reply();
        reply["verify_blockers"] = json!(["deploy"]);
        let recorder = TestHost::answering(reply);
        let outcome = now(ledger(&recorder, &LedgerInput::default()));
        assert_eq!(outcome.output["verify_blockers"], json!(["deploy"]));
        assert!(outcome.output["note"].as_str().unwrap().contains("reopen"));
    }

    #[test]
    fn delegated_workers_are_pointed_at_their_handoff() {
        let mut reply = ledger_reply();
        reply["delegated_worker"] = json!(true);
        let recorder = TestHost::answering(reply);
        let outcome = now(ledger(&recorder, &LedgerInput::default()));
        assert!(!outcome.is_error);
        let note = outcome.output["note"].as_str().unwrap();
        assert!(note.contains("delegated worker") && note.contains("final response"));
        // The ledger is still shown.
        assert_eq!(outcome.output["counts"]["blocked"], 1);
        let coordinator = TestHost::answering(ledger_reply());
        assert!(
            now(ledger(&coordinator, &LedgerInput::default()))
                .output
                .get("note")
                .is_none()
        );
    }

    #[test]
    fn context_summaries_list_open_items_only() {
        let recorder = TestHost::answering(ledger_reply());
        let summary = now(context_summary(&recorder)).unwrap();
        let ids: Vec<_> = summary["open_items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(ids, ["login", "deploy"]);
        assert_eq!(summary["open_items"][0]["tasks"], 1);
        assert_eq!(summary["open_items"][1]["reason"], "no credentials");
        let empty = TestHost::answering(
            json!({"counts": {"not_started":0,"in_progress":0,"delivered":0,"blocked":0}, "items": []}),
        );
        assert!(now(context_summary(&empty)).is_none());
    }

    #[test]
    fn queue_references_resolve_to_item_states() {
        let recorder = TestHost::answering(ledger_reply());
        let items = now(referenced_items(&recorder, &["login", "unknown"]));
        assert_eq!(items["login"]["state"], "not_started");
        assert!(items.get("unknown").is_none());
        assert_eq!(now(referenced_items(&recorder, &[])), Value::Null);
    }
}

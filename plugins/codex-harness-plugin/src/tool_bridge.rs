//! Ephemeral bounded managed-tool queue for Codex `dynamicTools` (`item/tool/call`).
//!
//! Native callbacks never execute Bcode tools or call back into the daemon synchronously:
//! incoming `item/tool/call` requests enqueue here, the host drains and authorizes them via
//! `harness-tool-queue/v1`, and host completions deliver the JSON-RPC reply back to
//! the live `app-server` transport.

use bcode_harness_models::{
    MANAGED_TOOL_BRIDGE_VERSION, MAX_BRIDGED_TOOL_ADVERTISEMENTS, MAX_HARNESS_ID_BYTES,
    MAX_MANAGED_TOOL_QUEUE, ManagedToolAdvertisement, ManagedToolNameMap, ManagedToolOperation,
    ManagedToolOutcome, ManagedToolQueueScope, ManagedToolRequest, ManagedToolResponse,
    managed_tools_ended,
};
use bcode_plugin_sdk::harness::{ToolQueueSignal, ToolQueueWait};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Reserved dynamic tool name owned by the parent-assistance bridge; never bridged as an
/// ordinary managed tool.
pub const RESERVED_ASSISTANCE_TOOL: &str = "bcode_parent_assistance";

/// Told to the agent when the host's answer to its call cannot be used.
const MALFORMED_ANSWER: &str = "Malformed host tool answer; do not replay";

/// Disposition of an incoming Codex `item/tool/call` routed to the managed-tool queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolCallAction {
    /// Accepted into the bounded queue; wait for host drain and completion.
    Queued,
    /// Rejected immediately; send this Codex `item/tool/call` JSON-RPC result payload.
    Reply(Value),
}

struct Pending {
    native_rpc_id: Value,
    call_id: String,
    operation: Operation,
}

enum Operation {
    Prepare { invocation_id: String },
    Invoke,
}

/// Format a Codex `item/tool/call` result payload with one `inputText` content item.
#[must_use]
pub fn tool_result(text: &str, success: bool) -> Value {
    json!({
        "contentItems": [{"type": "inputText", "text": text}],
        "success": success,
    })
}

/// Format a failed Codex `item/tool/call` result payload.
#[must_use]
pub fn tool_error(message: &str) -> Value {
    tool_result(message, false)
}

/// Build the Codex `thread/start` `dynamicTools` array.
///
/// It combines optional parent assistance with the valid non-reserved bridged tool advertisements
/// that `name_map` covers, under the wire names it assigns. At most
/// [`MAX_BRIDGED_TOOL_ADVERTISEMENTS`] are considered.
#[must_use]
pub fn dynamic_tool_declarations(
    assistance_enabled: bool,
    advertisements: &[ManagedToolAdvertisement],
    name_map: &ManagedToolNameMap,
) -> Value {
    let mut tools = Vec::new();
    if assistance_enabled {
        tools.push(json!({
            "type": "function",
            "name": RESERVED_ASSISTANCE_TOOL,
            "description": "Ask the owning Bcode session for assistance; not a tool execution permission",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "question": {"type": "string"}
                },
                "required": ["question"],
                "additionalProperties": false
            }
        }));
    }
    let mut seen_wire = BTreeSet::new();
    for ad in advertisements.iter().take(MAX_BRIDGED_TOOL_ADVERTISEMENTS) {
        if ad.validate().is_err()
            || ad.wire_name == RESERVED_ASSISTANCE_TOOL
            || ad.canonical_name == RESERVED_ASSISTANCE_TOOL
        {
            continue;
        }
        let Some(wire_name) = name_map.to_wire(&ad.canonical_name) else {
            continue;
        };
        if wire_name == RESERVED_ASSISTANCE_TOOL || !seen_wire.insert(wire_name) {
            continue;
        }
        tools.push(json!({
            "type": "function",
            "name": wire_name,
            "description": ad.description,
            "inputSchema": ad.input_schema,
        }));
    }
    Value::Array(tools)
}

/// Ephemeral, bounded per-session queue correlating Codex `item/tool/call` requests with
/// host-issued `harness-tool-queue/v1` operations.
#[derive(Default)]
pub struct Queue {
    scope: Option<ManagedToolQueueScope>,
    name_map: ManagedToolNameMap,
    pending: BTreeMap<String, Pending>,
    queued: VecDeque<ManagedToolRequest>,
    /// Wakes a held drain; notified on every queued request and when the binding or
    /// everything queued ends.
    changed: ToolQueueSignal,
    next: u64,
}

impl Queue {
    /// Populate the wire-to-canonical name map from host-supplied advertisements, skipping
    /// invalid entries and any name that would collide with [`RESERVED_ASSISTANCE_TOOL`].
    pub fn seed_advertisements(&mut self, ads: &[ManagedToolAdvertisement]) {
        let mut canonical_names: Vec<&str> = ads
            .iter()
            .take(MAX_BRIDGED_TOOL_ADVERTISEMENTS)
            .filter(|ad| {
                ad.validate().is_ok()
                    && ad.wire_name != RESERVED_ASSISTANCE_TOOL
                    && ad.canonical_name != RESERVED_ASSISTANCE_TOOL
            })
            .map(|ad| ad.canonical_name.as_str())
            .collect();
        let mut map = ManagedToolNameMap::from_canonical_names(canonical_names.iter().copied());
        if let Some(colliding) = map
            .to_canonical(RESERVED_ASSISTANCE_TOOL)
            .map(str::to_owned)
        {
            canonical_names.retain(|name| *name != colliding);
            map = ManagedToolNameMap::from_canonical_names(canonical_names);
        }
        self.name_map = map;
    }

    /// Deterministic wire-to-canonical tool name bijection seeded for this session.
    #[must_use]
    pub const fn name_map(&self) -> &ManagedToolNameMap {
        &self.name_map
    }

    /// Currently bound host queue scope, if any.
    #[must_use]
    pub const fn scope(&self) -> Option<&ManagedToolQueueScope> {
        self.scope.as_ref()
    }

    /// Whether any bridged tool calls are awaiting host completion.
    #[must_use]
    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Bind this queue to an exact host-issued scope. Idempotent for the exact same scope;
    /// rejects invalid scopes or a different scope while already bound.
    pub fn bind(&mut self, scope: ManagedToolQueueScope) -> bool {
        if scope.validate().is_err() {
            return false;
        }
        if let Some(existing) = &self.scope {
            return existing == &scope;
        }
        self.scope = Some(scope);
        true
    }

    /// Wait for a change after which a drain may answer differently. Take it before draining.
    #[must_use]
    pub fn changes(&self) -> ToolQueueWait {
        self.changed.wait()
    }

    /// Drain queued managed-tool requests for the exact bound scope.
    pub fn drain(&mut self, scope: &ManagedToolQueueScope) -> Option<Vec<ManagedToolRequest>> {
        if self.scope.as_ref() != Some(scope) {
            return None;
        }
        Some(self.queued.drain(..).collect())
    }

    /// Enqueue a Codex `item/tool/call` as a bounded `Prepare` request, or return an
    /// immediate failed Codex tool result when unbound, unknown, malformed, or at capacity.
    pub fn enqueue_tool_call(
        &mut self,
        native_rpc_id: Value,
        call_id: &str,
        wire_name: &str,
        arguments: Value,
    ) -> ToolCallAction {
        if !valid_rpc_id(&native_rpc_id) {
            return ToolCallAction::Reply(tool_error("Invalid dynamic tool request"));
        }
        if call_id.len() > MAX_HARNESS_ID_BYTES || call_id.chars().any(char::is_control) {
            return ToolCallAction::Reply(tool_error("Invalid dynamic tool call identity"));
        }
        if wire_name == RESERVED_ASSISTANCE_TOOL {
            return ToolCallAction::Reply(tool_error("Dynamic tool not registered by Bcode"));
        }
        let Some(canonical_name) = self.name_map.to_canonical(wire_name).map(str::to_owned) else {
            return ToolCallAction::Reply(tool_error("Dynamic tool not registered by Bcode"));
        };
        let Some(scope) = self.scope.as_ref() else {
            return ToolCallAction::Reply(tool_error("Host tool queue unavailable"));
        };
        if self.pending.len() >= MAX_MANAGED_TOOL_QUEUE
            || self
                .pending
                .values()
                .any(|pending| pending.native_rpc_id == native_rpc_id)
        {
            return ToolCallAction::Reply(tool_error("Host tool queue unavailable"));
        }
        let arguments = match arguments {
            Value::Null => Value::Object(serde_json::Map::new()),
            Value::Object(map) => Value::Object(map),
            _ => {
                return ToolCallAction::Reply(tool_error("Tool arguments must be a JSON object"));
            }
        };
        let bridge_id = scope.bridge_id.clone();
        let Some(invocation_seq) = self.next.checked_add(1) else {
            return ToolCallAction::Reply(tool_error("Queue exhausted"));
        };
        self.next = invocation_seq;
        let invocation_id = format!("codex:{bridge_id}:{invocation_seq}");
        let Some(request_seq) = self.next.checked_add(1) else {
            return ToolCallAction::Reply(tool_error("Queue exhausted"));
        };
        self.next = request_seq;
        let request_id = format!("queue:{request_seq}");
        let request = ManagedToolRequest {
            version: MANAGED_TOOL_BRIDGE_VERSION,
            request_id: request_id.clone(),
            operation: ManagedToolOperation::Prepare {
                invocation_id: invocation_id.clone(),
                tool_name: canonical_name,
                arguments,
            },
        };
        if request.validate().is_err() {
            return ToolCallAction::Reply(tool_error("Invalid bounded tool request"));
        }
        self.pending.insert(
            request_id,
            Pending {
                native_rpc_id,
                call_id: call_id.to_owned(),
                operation: Operation::Prepare { invocation_id },
            },
        );
        self.queued.push_back(request);
        self.changed.notify();
        ToolCallAction::Queued
    }

    /// Consume one exact correlated host response.
    ///
    /// * A correlated `Prepared` outcome queues `Invoke` and returns `Ok(None)`.
    /// * A correlated `Recorded` outcome returns `Ok(Some((native_rpc_id, result_json)))`.
    /// * A `Failed` outcome returns a failed Codex tool result carrying its message.
    /// * Any `Denied`, `Rejected`, `Uncertain`, mismatched or malformed outcome returns a failed
    ///   Codex tool result without queueing execution.
    ///
    /// # Errors
    /// Returns `Err(())` when the scope, protocol version or request identity does not match a
    /// live pending operation, which then stays pending.
    #[allow(clippy::result_unit_err)]
    pub fn complete(
        &mut self,
        scope: &ManagedToolQueueScope,
        response: ManagedToolResponse,
    ) -> Result<Option<(Value, Value)>, ()> {
        if self.scope.as_ref() != Some(scope) || response.version != MANAGED_TOOL_BRIDGE_VERSION {
            return Err(());
        }
        let pending = self.pending.remove(&response.request_id).ok_or(())?;
        match (pending.operation, response.outcome) {
            (
                Operation::Prepare { invocation_id },
                ManagedToolOutcome::Prepared {
                    invocation_id: actual,
                    preparation_sha256,
                },
            ) if invocation_id == actual => {
                let request = ManagedToolRequest {
                    version: MANAGED_TOOL_BRIDGE_VERSION,
                    request_id: response.request_id.clone(),
                    operation: ManagedToolOperation::Invoke {
                        invocation_id,
                        preparation_sha256,
                    },
                };
                if request.validate().is_err() {
                    return Ok(Some((pending.native_rpc_id, tool_error(MALFORMED_ANSWER))));
                }
                self.pending.insert(
                    response.request_id,
                    Pending {
                        native_rpc_id: pending.native_rpc_id,
                        call_id: pending.call_id,
                        operation: Operation::Invoke,
                    },
                );
                self.queued.push_back(request);
                self.changed.notify();
                Ok(None)
            }
            (Operation::Invoke, ManagedToolOutcome::Recorded { result }) => {
                let answer = match (
                    result["model_output"].as_str(),
                    result["is_error"].as_bool(),
                ) {
                    (Some(output), Some(is_error)) => tool_result(output, !is_error),
                    _ => tool_error(MALFORMED_ANSWER),
                };
                Ok(Some((pending.native_rpc_id, answer)))
            }
            // The tool refused the call itself; its explanation lets the agent correct it.
            (_, ManagedToolOutcome::Failed { message }) => {
                Ok(Some((pending.native_rpc_id, tool_result(&message, false))))
            }
            (_, outcome) => Ok(Some((
                pending.native_rpc_id,
                tool_error(outcome.without_result()),
            ))),
        }
    }

    /// Revoke the exact bound scope, clearing queued requests and returning failed Codex
    /// replies for every pending `item/tool/call`. Preserves the seeded name map so a later
    /// authorized grant can rebind on the same live thread.
    pub fn revoke(&mut self, scope: &ManagedToolQueueScope) -> Option<Vec<(Value, Value)>> {
        if self.scope.as_ref() != Some(scope) {
            return None;
        }
        self.scope = None;
        self.queued.clear();
        self.changed.notify();
        Some(
            std::mem::take(&mut self.pending)
                .into_values()
                .map(|pending| {
                    let invoked = matches!(pending.operation, Operation::Invoke);
                    (
                        pending.native_rpc_id,
                        tool_error(managed_tools_ended(invoked)),
                    )
                })
                .collect(),
        )
    }

    /// Drop any pending or queued bridged tool call matching a natively resolved server
    /// request (`serverRequest/resolved`).
    pub fn resolve_native_request(&mut self, native_rpc_id: &Value) {
        let removed: BTreeSet<String> = self
            .pending
            .iter()
            .filter(|(_, pending)| pending.native_rpc_id == *native_rpc_id)
            .map(|(request_id, _)| request_id.clone())
            .collect();
        if removed.is_empty() {
            return;
        }
        self.pending
            .retain(|request_id, _| !removed.contains(request_id));
        self.queued
            .retain(|request| !removed.contains(&request.request_id));
    }

    /// Drop all pending and queued bridged tool calls (for example on turn completion,
    /// interrupt, observation gap, or disconnect).
    pub fn clear_pending(&mut self) {
        self.pending.clear();
        self.queued.clear();
        self.changed.notify();
    }
}

fn valid_rpc_id(id: &Value) -> bool {
    matches!(id, Value::Number(value) if value.is_i64() || value.is_u64())
        || matches!(id, Value::String(value) if !value.is_empty() && value.len() <= MAX_HARNESS_ID_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope() -> ManagedToolQueueScope {
        ManagedToolQueueScope {
            session_id: "session-1".into(),
            generation: 3,
            bridge_id: "bridge-1".into(),
        }
    }

    fn ad(canonical_name: &str, wire_name: &str) -> ManagedToolAdvertisement {
        ManagedToolAdvertisement {
            canonical_name: canonical_name.into(),
            wire_name: wire_name.into(),
            description: format!("Run {canonical_name}"),
            input_schema: json!({"type": "object", "properties": {}}),
            always_load: false,
        }
    }

    #[test]
    fn seed_advertisements_skips_reserved_assistance_and_builds_declarations() {
        let mut queue = Queue::default();
        let ads = vec![
            ad("ocr.extract", "ocr_extract"),
            ad("bcode_parent_assistance", "bcode_parent_assistance"),
            ad("bcode.parent.assistance", "bcode_parent_assistance"),
            ad("harness.delegate", "harness_delegate"),
        ];
        queue.seed_advertisements(&ads);
        assert_eq!(
            queue.name_map().to_canonical("ocr_extract"),
            Some("ocr.extract")
        );
        assert_eq!(
            queue.name_map().to_canonical("harness_delegate"),
            Some("harness.delegate")
        );
        assert_eq!(
            queue.name_map().to_canonical(RESERVED_ASSISTANCE_TOOL),
            None
        );

        let declared = dynamic_tool_declarations(true, &ads, queue.name_map());
        let names: Vec<&str> = declared
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert_eq!(
            names,
            vec!["bcode_parent_assistance", "ocr_extract", "harness_delegate"]
        );
    }

    #[test]
    fn a_held_drain_answers_once_a_call_is_queued_or_the_binding_is_revoked() {
        use bcode_harness_models::ManagedToolQueueResponse;
        use bcode_plugin_sdk::harness::{ToolQueueAttempt, hold_tool_queue_drain};
        use std::task::{Context, Poll, Waker};
        let queue = std::sync::Mutex::new(Queue::default());
        queue
            .lock()
            .unwrap()
            .seed_advertisements(&[ad("ocr.extract", "ocr_extract")]);
        assert!(queue.lock().unwrap().bind(scope()));
        let cancellation = bmux_plugin_sdk::ServiceCancellation::default();
        let new_drain = || {
            Box::pin(hold_tool_queue_drain(
                || {
                    let mut queue = queue.lock().unwrap();
                    let changes = queue.changes();
                    let response = queue
                        .drain(&scope())
                        .map_or(ManagedToolQueueResponse::Rejected, |requests| {
                            ManagedToolQueueResponse::Requests { requests }
                        });
                    drop(queue);
                    let attempt = ToolQueueAttempt::new(response, 1, Some(changes));
                    std::future::ready(Ok::<_, ()>(attempt))
                },
                std::future::pending(),
                &cancellation,
            ))
        };
        let mut cx = Context::from_waker(Waker::noop());

        let mut held = new_drain();
        assert!(held.as_mut().poll(&mut cx).is_pending());
        assert_eq!(
            queue
                .lock()
                .unwrap()
                .enqueue_tool_call(json!(1), "call", "ocr_extract", json!({})),
            ToolCallAction::Queued
        );
        assert!(matches!(
            held.as_mut().poll(&mut cx),
            Poll::Ready(Ok(ManagedToolQueueResponse::Requests { requests })) if requests.len() == 1
        ));

        let mut held = new_drain();
        assert!(held.as_mut().poll(&mut cx).is_pending());
        assert!(queue.lock().unwrap().revoke(&scope()).is_some());
        assert_eq!(
            held.as_mut().poll(&mut cx),
            Poll::Ready(Ok(ManagedToolQueueResponse::Rejected))
        );
    }

    #[test]
    fn enqueue_prepare_invoke_and_recorded_result_flow() {
        let mut queue = Queue::default();
        queue.seed_advertisements(&[ad("ocr.extract", "ocr_extract")]);

        // Unbound queue refuses immediately without queueing.
        assert!(matches!(
            queue.enqueue_tool_call(json!(11), "call-1", "ocr_extract", json!({"path": "a.png"})),
            ToolCallAction::Reply(ref value) if value["success"] == false
        ));

        assert!(queue.bind(scope()));
        // Idempotent for identical scope; rejects different scope while bound.
        assert!(queue.bind(scope()));
        let mut other = scope();
        other.bridge_id = "bridge-other".into();
        assert!(!queue.bind(other));

        // Null arguments normalize to empty JSON object; non-objects are rejected.
        assert!(matches!(
            queue.enqueue_tool_call(json!(12), "call-bad", "ocr_extract", json!("bad")),
            ToolCallAction::Reply(ref value) if value["success"] == false
        ));
        assert_eq!(
            queue.enqueue_tool_call(json!(13), "call-1", "ocr_extract", Value::Null),
            ToolCallAction::Queued
        );
        // Duplicate native_rpc_id is rejected while in flight.
        assert!(matches!(
            queue.enqueue_tool_call(json!(13), "call-dup", "ocr_extract", json!({})),
            ToolCallAction::Reply(ref value) if value["success"] == false
        ));

        let drained = queue.drain(&scope()).unwrap();
        assert_eq!(drained.len(), 1);
        let prepare = drained.into_iter().next().unwrap();
        let ManagedToolOperation::Prepare {
            invocation_id,
            tool_name,
            arguments,
        } = prepare.operation
        else {
            panic!("expected Prepare operation");
        };
        assert_eq!(tool_name, "ocr.extract");
        assert_eq!(arguments, json!({}));
        assert!(invocation_id.starts_with("codex:bridge-1:"));

        // Prepared queues Invoke and does not reply to Codex yet.
        assert_eq!(
            queue.complete(
                &scope(),
                ManagedToolResponse {
                    version: MANAGED_TOOL_BRIDGE_VERSION,
                    request_id: prepare.request_id.clone(),
                    outcome: ManagedToolOutcome::Prepared {
                        invocation_id: invocation_id.clone(),
                        preparation_sha256: "a".repeat(64),
                    },
                }
            ),
            Ok(None)
        );
        let invoke = queue.drain(&scope()).unwrap().remove(0);
        assert!(matches!(
            invoke.operation,
            ManagedToolOperation::Invoke {
                invocation_id: ref actual,
                ..
            } if actual == &invocation_id
        ));

        // Recorded returns Codex contentItems + success.
        let (rpc_id, codex_reply) = queue
            .complete(
                &scope(),
                ManagedToolResponse {
                    version: MANAGED_TOOL_BRIDGE_VERSION,
                    request_id: invoke.request_id,
                    outcome: ManagedToolOutcome::Recorded {
                        result: json!({"model_output": "extracted text", "is_error": false}),
                    },
                },
            )
            .unwrap()
            .unwrap();
        assert_eq!(rpc_id, json!(13));
        assert_eq!(
            codex_reply,
            json!({
                "contentItems": [{"type": "inputText", "text": "extracted text"}],
                "success": true
            })
        );
        assert!(!queue.has_pending());
        assert_eq!(queue.drain(&scope()).unwrap(), Vec::new());
    }

    #[test]
    fn denial_mismatch_capacity_revocation_and_resolution_fail_closed() {
        let mut queue = Queue::default();
        queue.seed_advertisements(&[ad("ocr.extract", "ocr_extract")]);
        assert!(queue.bind(scope()));

        // Denial never queues Invoke.
        assert_eq!(
            queue.enqueue_tool_call(json!(20), "call-deny", "ocr_extract", json!({})),
            ToolCallAction::Queued
        );
        let req = queue.drain(&scope()).unwrap().remove(0);
        let (rpc_id, reply) = queue
            .complete(
                &scope(),
                ManagedToolResponse {
                    version: MANAGED_TOOL_BRIDGE_VERSION,
                    request_id: req.request_id,
                    outcome: ManagedToolOutcome::Denied,
                },
            )
            .unwrap()
            .unwrap();
        assert_eq!(rpc_id, json!(20));
        assert_eq!(reply["success"], false);
        assert_eq!(queue.drain(&scope()).unwrap(), Vec::new());

        // Mismatched invocation_id in Prepared fails the call without queueing Invoke.
        assert_eq!(
            queue.enqueue_tool_call(json!(21), "call-mismatch", "ocr_extract", json!({})),
            ToolCallAction::Queued
        );
        let req = queue.drain(&scope()).unwrap().remove(0);
        let (rpc_id, reply) = queue
            .complete(
                &scope(),
                ManagedToolResponse {
                    version: MANAGED_TOOL_BRIDGE_VERSION,
                    request_id: req.request_id,
                    outcome: ManagedToolOutcome::Prepared {
                        invocation_id: "wrong-id".into(),
                        preparation_sha256: "b".repeat(64),
                    },
                },
            )
            .unwrap()
            .unwrap();
        assert_eq!(rpc_id, json!(21));
        assert_eq!(reply["success"], false);
        assert_eq!(queue.drain(&scope()).unwrap(), Vec::new());

        // serverRequest/resolved drops pending and queued entries without touching scope.
        assert_eq!(
            queue.enqueue_tool_call(json!(22), "call-resolved", "ocr_extract", json!({})),
            ToolCallAction::Queued
        );
        queue.resolve_native_request(&json!(22));
        assert!(!queue.has_pending());
        assert_eq!(queue.drain(&scope()).unwrap(), Vec::new());

        // Bounded queue capacity prevents unbounded growth.
        for idx in 0..MAX_MANAGED_TOOL_QUEUE {
            assert_eq!(
                queue.enqueue_tool_call(json!(100 + idx), "call", "ocr_extract", json!({})),
                ToolCallAction::Queued
            );
        }
        assert!(matches!(
            queue.enqueue_tool_call(json!(999), "call-overflow", "ocr_extract", json!({})),
            ToolCallAction::Reply(ref value) if value["success"] == false
        ));

        // Revoke fails all pending calls and preserves name_map for rebind.
        let revoked = queue.revoke(&scope()).unwrap();
        assert_eq!(revoked.len(), MAX_MANAGED_TOOL_QUEUE);
        assert!(revoked.iter().all(|(_, value)| {
            value["success"] == false
                && value["contentItems"][0]["text"] == managed_tools_ended(false)
        }));
        assert!(queue.scope().is_none());
        assert!(!queue.has_pending());

        let mut next_scope = scope();
        next_scope.bridge_id = "bridge-2".into();
        assert!(queue.bind(next_scope.clone()));
        assert_eq!(
            queue.enqueue_tool_call(json!(30), "call-after-rebind", "ocr_extract", json!({})),
            ToolCallAction::Queued
        );
        assert_eq!(queue.drain(&next_scope).unwrap().len(), 1);
    }
}

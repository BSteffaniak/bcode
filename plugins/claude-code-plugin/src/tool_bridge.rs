//! Distinct SDK MCP queue for host-authorized ordinary Bcode tools. Never calls back into
//! the daemon synchronously: native callbacks enqueue, host drains, host completes later.
use bcode_claude_code::{CallbackRequest, CallbackResponse};
use bcode_harness_models::{
    MANAGED_TOOL_BRIDGE_VERSION, MAX_HARNESS_ID_BYTES, MAX_MANAGED_TOOL_QUEUE,
    ManagedToolAdvertisement, ManagedToolNameMap, ManagedToolOperation, ManagedToolOutcome,
    ManagedToolQueueScope, ManagedToolRequest, ManagedToolResponse, managed_tools_ended,
};
use bcode_plugin_sdk::harness::{ToolQueueSignal, ToolQueueWait};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// SDK server identity; its name alone grants no authority.
pub const SERVER: &str = "bcode-tools";

/// Told to the agent when the host's answer to its call cannot be used.
const MALFORMED_ANSWER: &str = "Malformed host tool answer; do not replay";

const SUPPORTED_MCP_PROTOCOLS: &[&str] = &["2024-11-05", "2025-03-26", "2025-11-25"];
const DEFAULT_MCP_PROTOCOL: &str = "2024-11-05";

/// A recognized callback is either queued or answered immediately.
pub enum CallbackAction {
    Queued,
    Reply(CallbackResponse),
}

struct Pending {
    callback_id: String,
    rpc_id: Value,
    operation: Operation,
}
enum Operation {
    Catalog,
    Prepare { invocation_id: String },
    Invoke,
}
#[derive(Default)]
pub struct Queue {
    scope: Option<ManagedToolQueueScope>,
    pending: BTreeMap<String, Pending>,
    queued: VecDeque<ManagedToolRequest>,
    /// Wakes a held drain; notified on every queued request and when the binding or
    /// everything queued ends.
    changed: ToolQueueSignal,
    known_canonical_tools: BTreeSet<String>,
    /// Canonical tools whose MCP tool entries declare `_meta: {"anthropic/alwaysLoad": true}` so
    /// Claude Code loads their schemas eagerly from the start instead of deferring them.
    always_load_tools: BTreeSet<String>,
    name_map: ManagedToolNameMap,
    next: u64,
}

/// Format one MCP `tools/list` entry, attaching Anthropic's eager-load hint when requested.
fn mcp_tool_entry(
    wire_name: &str,
    description: &Value,
    input_schema: &Value,
    always_load: bool,
) -> Value {
    let mut entry = json!({
        "name": wire_name,
        "description": description,
        "inputSchema": input_schema,
    });
    if always_load {
        entry["_meta"] = json!({"anthropic/alwaysLoad": true});
    }
    entry
}

/// Build non-authoritative MCP `tools/list` entries from `HarnessOpenRequest.bridged_tools` for
/// Claude Code's startup handshake. Execution still fails closed until the host binds a queue.
#[must_use]
pub fn startup_tools(advertisements: &[ManagedToolAdvertisement]) -> Vec<Value> {
    advertisements
        .iter()
        .filter(|ad| ad.validate().is_ok())
        .map(|ad| {
            mcp_tool_entry(
                &ad.wire_name,
                &json!(ad.description),
                &ad.input_schema,
                ad.always_load,
            )
        })
        .collect()
}

impl Queue {
    /// Seed deterministic wire-to-canonical name mappings from `HarnessOpenRequest.bridged_tools`.
    ///
    /// Advertisements grant zero execution authority; the queue remains inert until explicitly
    /// bound by the host and clears mappings on revocation.
    pub fn seed_advertisements(&mut self, advertisements: &[ManagedToolAdvertisement]) {
        let mut updated = false;
        for advertisement in advertisements {
            if advertisement.validate().is_ok() {
                updated |= self
                    .known_canonical_tools
                    .insert(advertisement.canonical_name.clone());
                if advertisement.always_load {
                    self.always_load_tools
                        .insert(advertisement.canonical_name.clone());
                }
            }
        }
        if updated || (self.name_map.is_empty() && !self.known_canonical_tools.is_empty()) {
            self.name_map = ManagedToolNameMap::from_canonical_names(
                self.known_canonical_tools.iter().cloned(),
            );
        }
    }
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
    pub const fn scope(&self) -> Option<&ManagedToolQueueScope> {
        self.scope.as_ref()
    }
    /// Wait for a change after which a drain may answer differently. Take it before draining.
    #[must_use]
    pub fn changes(&self) -> ToolQueueWait {
        self.changed.wait()
    }
    pub fn drain(&mut self, scope: &ManagedToolQueueScope) -> Option<Vec<ManagedToolRequest>> {
        if self.scope.as_ref() != Some(scope) {
            return None;
        }
        Some(self.queued.drain(..).collect())
    }
    pub fn revoke(
        &mut self,
        scope: &ManagedToolQueueScope,
    ) -> Option<Vec<(String, CallbackResponse)>> {
        if self.scope.as_ref() != Some(scope) {
            return None;
        }
        self.scope = None;
        self.queued.clear();
        self.changed.notify();
        self.known_canonical_tools.clear();
        self.always_load_tools.clear();
        self.name_map = ManagedToolNameMap::default();
        Some(
            std::mem::take(&mut self.pending)
                .into_values()
                .map(|pending| {
                    (
                        pending.callback_id,
                        error(
                            &pending.rpc_id,
                            managed_tools_ended(matches!(pending.operation, Operation::Invoke)),
                        ),
                    )
                })
                .collect(),
        )
    }
    /// Returns an immediate reply for unsupported input, or queues a callback without replying.
    pub fn callback(
        &mut self,
        callback_id: &str,
        request: &CallbackRequest,
    ) -> Option<CallbackAction> {
        let CallbackRequest::McpMessage {
            server_name,
            message,
        } = request
        else {
            return None;
        };
        if server_name != SERVER {
            return None;
        }
        let rpc_id = message.get("id").cloned().unwrap_or(Value::Null);
        let valid_id = matches!(&rpc_id, Value::Number(value) if value.is_i64() || value.is_u64())
            || matches!(&rpc_id, Value::String(value) if !value.is_empty() && value.len() <= 256);
        if let Some(result) = startup_result(message, self.scope.is_some(), valid_id) {
            let response_id = if rpc_id.is_null() { json!(0) } else { rpc_id };
            return Some(CallbackAction::Reply(reply(&response_id, &result)));
        }
        if !self.accepts_callback(callback_id, valid_id, message) {
            return Some(CallbackAction::Reply(error(
                &rpc_id,
                "Host tool queue unavailable",
            )));
        }
        let (operation, kind) = match message["method"].as_str() {
            Some("tools/list") => {
                let after = message["params"]["cursor"].as_str().map(str::to_owned);
                (
                    ManagedToolOperation::Catalog { after, limit: 64 },
                    Operation::Catalog,
                )
            }
            Some("tools/call") => {
                let Some(name) = message["params"]["name"].as_str() else {
                    return Some(CallbackAction::Reply(error(&rpc_id, "Tool name required")));
                };
                let Some(arguments) = message["params"]["arguments"].as_object() else {
                    return Some(CallbackAction::Reply(error(
                        &rpc_id,
                        "Tool arguments required",
                    )));
                };
                let tool_name = if self.name_map.is_empty() {
                    name.to_owned()
                } else {
                    let Some(canonical) = self.name_map.resolve_canonical(name) else {
                        return Some(CallbackAction::Reply(error(&rpc_id, "Unknown host tool")));
                    };
                    canonical.to_owned()
                };
                self.next = match self.next.checked_add(1) {
                    Some(next) => next,
                    None => return Some(CallbackAction::Reply(error(&rpc_id, "Queue exhausted"))),
                };
                let invocation_id = format!(
                    "mcp:{}:{}",
                    self.scope.as_ref().expect("bound").bridge_id,
                    self.next
                );
                (
                    ManagedToolOperation::Prepare {
                        invocation_id: invocation_id.clone(),
                        tool_name,
                        arguments: Value::Object(arguments.clone()),
                    },
                    Operation::Prepare { invocation_id },
                )
            }
            _ => {
                return Some(CallbackAction::Reply(error(
                    &rpc_id,
                    "Unsupported host tool method",
                )));
            }
        };
        self.next = match self.next.checked_add(1) {
            Some(next) => next,
            None => return Some(CallbackAction::Reply(error(&rpc_id, "Queue exhausted"))),
        };
        let request_id = format!("queue:{}", self.next);
        let request = ManagedToolRequest {
            version: MANAGED_TOOL_BRIDGE_VERSION,
            request_id: request_id.clone(),
            operation,
        };
        if request.validate().is_err() {
            return Some(CallbackAction::Reply(error(
                &rpc_id,
                "Invalid bounded tool request",
            )));
        }
        self.pending.insert(
            request_id,
            Pending {
                callback_id: callback_id.to_owned(),
                rpc_id,
                operation: kind,
            },
        );
        self.enqueue(request);
        Some(CallbackAction::Queued)
    }
    fn enqueue(&mut self, request: ManagedToolRequest) {
        self.queued.push_back(request);
        self.changed.notify();
    }
    fn accepts_callback(&self, callback_id: &str, valid_id: bool, message: &Value) -> bool {
        self.scope.is_some()
            && valid_id
            && message["jsonrpc"] == "2.0"
            && !callback_id.is_empty()
            && callback_id.len() <= MAX_HARNESS_ID_BYTES
            && self.pending.len() < MAX_MANAGED_TOOL_QUEUE
            && !self
                .pending
                .values()
                .any(|pending| pending.callback_id == callback_id)
    }

    /// Consume an exact correlated host response. A prepared response queues invoke; it never
    /// executes locally or treats an ID/hash/native argument as permission. A malformed one
    /// fails the native call, so that it never waits for an answer that cannot come.
    pub fn complete(
        &mut self,
        scope: &ManagedToolQueueScope,
        response: ManagedToolResponse,
    ) -> Result<Option<(String, CallbackResponse)>, ()> {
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
                    return Ok(Some((
                        pending.callback_id,
                        error(&pending.rpc_id, MALFORMED_ANSWER),
                    )));
                }
                self.pending.insert(
                    response.request_id,
                    Pending {
                        callback_id: pending.callback_id,
                        rpc_id: pending.rpc_id,
                        operation: Operation::Invoke,
                    },
                );
                self.enqueue(request);
                Ok(None)
            }
            (Operation::Catalog, ManagedToolOutcome::Catalog { tools, next }) => {
                let mut updated = false;
                for tool in &tools {
                    if let Some(canonical) = tool["name"].as_str() {
                        updated |= self.known_canonical_tools.insert(canonical.to_owned());
                    }
                }
                if updated || (self.name_map.is_empty() && !self.known_canonical_tools.is_empty()) {
                    self.name_map = ManagedToolNameMap::from_canonical_names(
                        self.known_canonical_tools.iter().cloned(),
                    );
                }
                let tools = tools
                    .into_iter()
                    .map(|tool| {
                        let canonical = tool["name"].as_str();
                        let wire_name = canonical
                            .and_then(|canonical| self.name_map.to_wire(canonical))
                            .or(canonical)
                            .unwrap_or_default();
                        let always_load = tool["always_load"].as_bool().unwrap_or_else(|| {
                            canonical.is_some_and(|name| self.always_load_tools.contains(name))
                        });
                        mcp_tool_entry(
                            wire_name,
                            &tool["description"],
                            &tool["input_schema"],
                            always_load,
                        )
                    })
                    .collect::<Vec<_>>();
                let mut result = json!({"tools": tools});
                if let Some(next) = next {
                    result["nextCursor"] = json!(next);
                }
                Ok(Some((pending.callback_id, reply(&pending.rpc_id, &result))))
            }
            (Operation::Invoke, ManagedToolOutcome::Recorded { result }) => {
                let answer = match (
                    result["model_output"].as_str(),
                    result["is_error"].as_bool(),
                ) {
                    (Some(output), Some(is_error)) => reply(
                        &pending.rpc_id,
                        &json!({"content":[{"type":"text","text":output}],"isError":is_error}),
                    ),
                    _ => error(&pending.rpc_id, MALFORMED_ANSWER),
                };
                Ok(Some((pending.callback_id, answer)))
            }
            // The tool refused the call itself; its explanation lets the agent correct it.
            (_, ManagedToolOutcome::Failed { message }) => Ok(Some((
                pending.callback_id,
                reply(
                    &pending.rpc_id,
                    &json!({"content":[{"type":"text","text":message}],"isError":true}),
                ),
            ))),
            (_, outcome) => Ok(Some((
                pending.callback_id,
                error(&pending.rpc_id, outcome.without_result()),
            ))),
        }
    }
}
fn reply(id: &Value, result: &Value) -> CallbackResponse {
    CallbackResponse::Mcp {
        response: json!({"jsonrpc":"2.0","id":id,"result":result}),
    }
}
fn startup_result(message: &Value, bound: bool, valid_id: bool) -> Option<Value> {
    if message["jsonrpc"] != "2.0" || (!valid_id && message.get("id").is_some()) {
        return None;
    }
    match message["method"].as_str()? {
        "initialize" => Some(json!({
            "protocolVersion": negotiated_protocol_version(message),
            "capabilities": {"tools": {"listChanged": true}},
            "serverInfo": {"name": SERVER, "version": "1.0.0"},
        })),
        "ping" | "notifications/initialized" => Some(json!({})),
        "tools/list" if !bound => Some(json!({"tools": []})),
        _ => None,
    }
}

fn negotiated_protocol_version(message: &Value) -> &'static str {
    let requested = message
        .pointer("/params/protocolVersion")
        .and_then(Value::as_str);
    requested
        .and_then(|version| {
            SUPPORTED_MCP_PROTOCOLS
                .iter()
                .copied()
                .find(|supported| *supported == version)
        })
        .unwrap_or(DEFAULT_MCP_PROTOCOL)
}

fn error(id: &Value, message: &str) -> CallbackResponse {
    CallbackResponse::Mcp {
        response: json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":message}}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn scope() -> ManagedToolQueueScope {
        ManagedToolQueueScope {
            session_id: "session".into(),
            generation: 1,
            bridge_id: "host-issued".into(),
        }
    }
    fn callback() -> CallbackRequest {
        CallbackRequest::McpMessage {
            server_name: SERVER.into(),
            message: json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"filesystem.read","arguments":{"path":"a"}}}),
        }
    }
    #[test]
    fn inert_sdk_handshake_stays_healthy_without_grant_or_tool_execution() {
        let mut queue = Queue::default();
        for (id, method) in [
            (Some(json!(0)), "initialize"),
            (None, "notifications/initialized"),
            (Some(json!(1)), "tools/list"),
        ] {
            let mut message = json!({"jsonrpc":"2.0","method":method,
                "params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"claude-code","version":"2.1.308"}}});
            if let Some(id) = id {
                message["id"] = id;
            }
            let request = CallbackRequest::McpMessage {
                server_name: SERVER.into(),
                message,
            };
            let Some(CallbackAction::Reply(CallbackResponse::Mcp { response })) =
                queue.callback("startup", &request)
            else {
                panic!("inert handshake must answer synchronously");
            };
            assert!(response.get("error").is_none());
            if method == "initialize" {
                assert_eq!(
                    response["result"]["capabilities"],
                    json!({"tools":{"listChanged":true}})
                );
            }
            if method == "tools/list" {
                assert_eq!(response["result"]["tools"], json!([]));
            }
        }
        assert!(queue.scope().is_none());
        assert!(queue.pending.is_empty());
        assert!(queue.queued.is_empty());
        assert!(matches!(
            queue.callback("unbound-call", &callback()),
            Some(CallbackAction::Reply(_))
        ));
    }

    #[test]
    fn catalog_disposition_tracks_bind_and_exact_revocation_without_replay() {
        use crate::diagnostics::CallbackDisposition;
        let mut queue = Queue::default();
        let request = CallbackRequest::McpMessage {
            server_name: SERVER.into(),
            message: json!({"jsonrpc":"2.0","id":17,"method":"tools/list"}),
        };
        let action = queue.callback("unbound", &request);
        assert!(matches!(
            CallbackDisposition::classify(queue.scope().is_some(), action.as_ref()),
            CallbackDisposition::NoScope
        ));
        assert!(queue.bind(scope()));
        let action = queue.callback("bound", &request);
        assert!(matches!(
            CallbackDisposition::classify(queue.scope().is_some(), action.as_ref()),
            CallbackDisposition::Queued
        ));
        let duplicate = queue.callback("bound", &request);
        assert!(matches!(
            CallbackDisposition::classify(true, duplicate.as_ref()),
            CallbackDisposition::Rejected
        ));
        let drained = queue.drain(&scope()).unwrap();
        assert_eq!(drained.len(), 1);
        let revoked = queue.revoke(&scope()).unwrap();
        assert_eq!(revoked.len(), 1);
        assert_eq!(revoked[0].0, "bound");
        assert!(
            queue
                .complete(
                    &scope(),
                    ManagedToolResponse {
                        version: MANAGED_TOOL_BRIDGE_VERSION,
                        request_id: drained[0].request_id.clone(),
                        outcome: ManagedToolOutcome::Catalog {
                            tools: vec![],
                            next: None
                        },
                    }
                )
                .is_err()
        );
        let action = queue.callback("after-revoke", &request);
        assert!(matches!(
            CallbackDisposition::classify(false, action.as_ref()),
            CallbackDisposition::NoScope
        ));
        assert!(queue.queued.is_empty());
        assert!(queue.pending.is_empty());
    }

    #[test]
    fn a_malformed_host_answer_fails_the_call_instead_of_leaving_it_open() {
        for bad_preparation in [true, false] {
            let mut queue = Queue::default();
            queue.seed_advertisements(&[ManagedToolAdvertisement {
                canonical_name: "fixture.strict".into(),
                wire_name: "fixture_strict".into(),
                description: "fixture".into(),
                input_schema: json!({"type": "object"}),
                always_load: false,
            }]);
            assert!(queue.bind(scope()));
            let request = CallbackRequest::McpMessage {
                server_name: SERVER.into(),
                message: json!({"jsonrpc":"2.0","id":9,"method":"tools/call",
                    "params":{"name":"fixture_strict","arguments":{}}}),
            };
            assert!(matches!(
                queue.callback("call", &request),
                Some(CallbackAction::Queued)
            ));
            let prepare = queue.drain(&scope()).unwrap().remove(0);
            let ManagedToolOperation::Prepare { invocation_id, .. } = prepare.operation else {
                panic!("Prepare required");
            };
            let mut answer = |request_id, outcome| {
                let version = MANAGED_TOOL_BRIDGE_VERSION;
                let response = ManagedToolResponse {
                    version,
                    request_id,
                    outcome,
                };
                queue.complete(&scope(), response).unwrap()
            };
            let digest = if bad_preparation {
                "short"
            } else {
                &"a".repeat(64)
            };
            let prepared = ManagedToolOutcome::Prepared {
                invocation_id,
                preparation_sha256: digest.into(),
            };
            let mut reply = answer(prepare.request_id.clone(), prepared);
            if !bad_preparation {
                assert!(reply.is_none());
                let result = json!({"model_output": "no is_error"});
                reply = answer(prepare.request_id, ManagedToolOutcome::Recorded { result });
            }
            let Some((callback_id, CallbackResponse::Mcp { response })) = reply else {
                panic!("MCP response required");
            };
            assert_eq!(callback_id, "call");
            assert_eq!(response["id"], 9);
            assert_eq!(response["error"]["message"], MALFORMED_ANSWER);
            assert!(queue.pending.is_empty());
        }
    }

    #[test]
    fn a_tool_refusal_reaches_claude_as_an_error_result_with_its_text() {
        let mut queue = Queue::default();
        queue.seed_advertisements(&[ManagedToolAdvertisement {
            canonical_name: "fixture.strict".into(),
            wire_name: "fixture_strict".into(),
            description: "fixture".into(),
            input_schema: json!({"type": "object"}),
            always_load: false,
        }]);
        assert!(queue.bind(scope()));
        let request = CallbackRequest::McpMessage {
            server_name: SERVER.into(),
            message: json!({"jsonrpc":"2.0","id":9,"method":"tools/call",
                "params":{"name":"fixture_strict","arguments":{}}}),
        };
        assert!(matches!(
            queue.callback("strict-call", &request),
            Some(CallbackAction::Queued)
        ));
        let requests = queue.drain(&scope()).unwrap();
        assert!(matches!(
            requests[0].operation,
            ManagedToolOperation::Prepare { .. }
        ));
        let (callback_id, response) = queue
            .complete(
                &scope(),
                ManagedToolResponse {
                    version: MANAGED_TOOL_BRIDGE_VERSION,
                    request_id: requests[0].request_id.clone(),
                    outcome: ManagedToolOutcome::Failed {
                        message: "path is required".into(),
                    },
                },
            )
            .unwrap()
            .unwrap();
        assert_eq!(callback_id, "strict-call");
        let CallbackResponse::Mcp { response } = response else {
            panic!("MCP response required");
        };
        assert_eq!(response["id"], 9);
        assert_eq!(response["result"]["isError"], true);
        assert_eq!(response["result"]["content"][0]["text"], "path is required");
        assert!(queue.pending.is_empty());
        assert!(queue.queued.is_empty());
    }

    #[test]
    fn first_bind_catalog_is_correlated_and_revocation_restores_empty_catalog() {
        let mut queue = Queue::default();
        assert!(queue.bind(scope()));
        let request = CallbackRequest::McpMessage {
            server_name: SERVER.into(),
            message: json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        };
        assert!(matches!(
            queue.callback("bound-catalog", &request),
            Some(CallbackAction::Queued)
        ));
        let requests = queue.drain(&scope()).unwrap();
        assert!(matches!(
            requests[0].operation,
            ManagedToolOperation::Catalog { .. }
        ));
        let (callback_id, response) = queue.complete(&scope(), ManagedToolResponse {
            version: MANAGED_TOOL_BRIDGE_VERSION,
            request_id: requests[0].request_id.clone(),
            outcome: ManagedToolOutcome::Catalog { tools: vec![json!({
                "name":"filesystem.read", "description":"Read a file",
                "input_schema":{"type":"object","required":["path"],"properties":{"path":{"type":"string"}}},
            })], next: None },
        }).unwrap().unwrap();
        assert_eq!(callback_id, "bound-catalog");
        let CallbackResponse::Mcp { response } = response else {
            panic!("MCP response required");
        };
        assert_eq!(response["id"], 2);
        assert_eq!(response["result"]["tools"][0]["name"], "filesystem_read");
        assert_eq!(
            response["result"]["tools"][0]["inputSchema"]["required"],
            json!(["path"])
        );
        assert!(queue.pending.is_empty());
        assert!(queue.queued.is_empty());
        queue.revoke(&scope()).unwrap();
        let Some(CallbackAction::Reply(CallbackResponse::Mcp { response })) =
            queue.callback("revoked-catalog", &request)
        else {
            panic!("revoked catalog stays healthy but inert");
        };
        assert_eq!(response["result"]["tools"], json!([]));
    }

    #[test]
    fn nested_call_only_queues_and_requires_correlated_preparation_then_host_result() {
        let mut queue = Queue::default();
        assert!(matches!(
            queue.callback("native", &callback()),
            Some(CallbackAction::Reply(_))
        ));
        assert!(queue.bind(scope()));
        assert!(matches!(
            queue.callback("native", &callback()),
            Some(CallbackAction::Queued)
        ));
        let prepare = queue.drain(&scope()).unwrap().remove(0);
        let ManagedToolOperation::Prepare { invocation_id, .. } = prepare.operation else {
            panic!("prepare")
        };
        assert!(
            queue
                .complete(
                    &scope(),
                    ManagedToolResponse {
                        version: 1,
                        request_id: "forged".into(),
                        outcome: ManagedToolOutcome::Denied
                    }
                )
                .is_err()
        );
        assert!(
            queue
                .complete(
                    &scope(),
                    ManagedToolResponse {
                        version: 1,
                        request_id: prepare.request_id.clone(),
                        outcome: ManagedToolOutcome::Prepared {
                            invocation_id,
                            preparation_sha256: "a".repeat(64)
                        }
                    }
                )
                .unwrap()
                .is_none()
        );
        let invoke = queue.drain(&scope()).unwrap().remove(0);
        assert!(matches!(
            invoke.operation,
            ManagedToolOperation::Invoke { .. }
        ));
        let response = ManagedToolResponse {
            version: 1,
            request_id: invoke.request_id,
            outcome: ManagedToolOutcome::Recorded {
                result: json!({"model_output":"canonical","is_error":false}),
            },
        };
        assert_eq!(
            queue
                .complete(&scope(), response.clone())
                .unwrap()
                .unwrap()
                .0,
            "native"
        );
        assert!(queue.complete(&scope(), response).is_err());
        assert_eq!(queue.drain(&scope()).unwrap(), Vec::new());
    }
    #[test]
    fn stale_generation_revocation_and_denial_never_queue_execution() {
        let mut queue = Queue::default();
        queue.bind(scope());
        let _ = queue.callback("native", &callback());
        let prepare = queue.drain(&scope()).unwrap().remove(0);
        let mut stale = scope();
        stale.generation += 1;
        assert!(queue.drain(&stale).is_none());
        assert!(
            queue
                .complete(
                    &stale,
                    ManagedToolResponse {
                        version: 1,
                        request_id: prepare.request_id.clone(),
                        outcome: ManagedToolOutcome::Denied
                    }
                )
                .is_err()
        );
        assert!(
            queue
                .complete(
                    &scope(),
                    ManagedToolResponse {
                        version: 1,
                        request_id: prepare.request_id,
                        outcome: ManagedToolOutcome::Denied
                    }
                )
                .unwrap()
                .is_some()
        );
        assert_eq!(queue.drain(&scope()).unwrap(), Vec::new());
        let _ = queue.callback("next", &callback());
        assert_eq!(queue.revoke(&scope()).unwrap().len(), 1);
        assert!(matches!(
            queue.callback("after", &callback()),
            Some(CallbackAction::Reply(_))
        ));
    }

    #[test]
    fn initialize_negotiates_supported_mcp_protocol_versions_and_falls_back() {
        let mut queue = Queue::default();
        for (requested, expected) in [
            (Some("2024-11-05"), "2024-11-05"),
            (Some("2025-03-26"), "2025-03-26"),
            (Some("2025-11-25"), "2025-11-25"),
            (Some("2099-01-01"), "2024-11-05"),
            (None, "2024-11-05"),
        ] {
            let mut params =
                json!({"capabilities":{},"clientInfo":{"name":"claude-code","version":"2.1.308"}});
            if let Some(version) = requested {
                params["protocolVersion"] = json!(version);
            }
            let request = CallbackRequest::McpMessage {
                server_name: SERVER.into(),
                message: json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":params}),
            };
            let Some(CallbackAction::Reply(CallbackResponse::Mcp { response })) =
                queue.callback("init", &request)
            else {
                panic!("initialize must answer synchronously");
            };
            assert!(response.get("error").is_none());
            assert_eq!(response["result"]["protocolVersion"], expected);
            assert_eq!(
                response["result"]["capabilities"],
                json!({"tools":{"listChanged":true}})
            );
        }
    }

    fn catalog_page(
        queue: &mut Queue,
        callback_id: &str,
        rpc_id: u64,
        cursor: Option<&str>,
        canonical_names: &[&str],
        next: Option<&str>,
    ) -> Value {
        let mut message = json!({"jsonrpc": "2.0", "id": rpc_id, "method": "tools/list"});
        if let Some(cursor) = cursor {
            message["params"] = json!({"cursor": cursor});
        }
        let request = CallbackRequest::McpMessage {
            server_name: SERVER.into(),
            message,
        };
        assert!(matches!(
            queue.callback(callback_id, &request),
            Some(CallbackAction::Queued)
        ));
        let drained = queue.drain(&scope()).unwrap();
        assert_eq!(drained.len(), 1);
        assert!(matches!(
            &drained[0].operation,
            ManagedToolOperation::Catalog { after, .. } if after.as_deref() == cursor
        ));
        let tools = canonical_names
            .iter()
            .map(|name| {
                json!({
                    "name": name,
                    "description": format!("Tool {name}"),
                    "input_schema": {"type": "object", "properties": {"input": {"type": "string"}}},
                })
            })
            .collect();
        let (done_cb, reply) = queue
            .complete(
                &scope(),
                ManagedToolResponse {
                    version: MANAGED_TOOL_BRIDGE_VERSION,
                    request_id: drained[0].request_id.clone(),
                    outcome: ManagedToolOutcome::Catalog {
                        tools,
                        next: next.map(str::to_owned),
                    },
                },
            )
            .unwrap()
            .unwrap();
        assert_eq!(done_cb, callback_id);
        let CallbackResponse::Mcp { response } = reply else {
            panic!("MCP response required");
        };
        response
    }

    fn assert_call_round_trip(queue: &mut Queue, idx: usize, wire: &str, expected_canonical: &str) {
        let call_cb = format!("call-{idx}");
        let call_req = CallbackRequest::McpMessage {
            server_name: SERVER.into(),
            message: json!({
                "jsonrpc": "2.0",
                "id": 100 + idx,
                "method": "tools/call",
                "params": {"name": wire, "arguments": {"input": "ok"}},
            }),
        };
        assert!(matches!(
            queue.callback(&call_cb, &call_req),
            Some(CallbackAction::Queued)
        ));
        let prepare = queue.drain(&scope()).unwrap().remove(0);
        let ManagedToolOperation::Prepare {
            invocation_id,
            tool_name,
            arguments,
        } = prepare.operation
        else {
            panic!("expected Prepare operation");
        };
        assert_eq!(tool_name, expected_canonical);
        assert_eq!(arguments, json!({"input": "ok"}));
        assert!(
            queue
                .complete(
                    &scope(),
                    ManagedToolResponse {
                        version: MANAGED_TOOL_BRIDGE_VERSION,
                        request_id: prepare.request_id,
                        outcome: ManagedToolOutcome::Prepared {
                            invocation_id: invocation_id.clone(),
                            preparation_sha256: "b".repeat(64),
                        },
                    },
                )
                .unwrap()
                .is_none()
        );
        let invoke = queue.drain(&scope()).unwrap().remove(0);
        assert!(matches!(
            invoke.operation,
            ManagedToolOperation::Invoke {
                invocation_id: ref actual_id,
                ..
            } if actual_id == &invocation_id
        ));
        let (done_cb, mcp_reply) = queue
            .complete(
                &scope(),
                ManagedToolResponse {
                    version: MANAGED_TOOL_BRIDGE_VERSION,
                    request_id: invoke.request_id,
                    outcome: ManagedToolOutcome::Recorded {
                        result: json!({"model_output": format!("ran:{expected_canonical}"), "is_error": false}),
                    },
                },
            )
            .unwrap()
            .unwrap();
        assert_eq!(done_cb, call_cb);
        let CallbackResponse::Mcp { response } = mcp_reply else {
            panic!("MCP response required");
        };
        assert_eq!(
            response["result"]["content"][0]["text"],
            format!("ran:{expected_canonical}")
        );
        assert_eq!(response["result"]["isError"], false);
    }

    #[test]
    fn catalog_and_call_round_trip_dotted_colliding_and_overlong_names() {
        use bcode_harness_models::MAX_WIRE_TOOL_NAME_BYTES;

        let mut queue = Queue::default();
        assert!(queue.bind(scope()));

        let overlong =
            "very_long_namespace.sub_domain.extra_long_tool_name_exceeding_sixty_four_bytes";
        assert!(overlong.len() > MAX_WIRE_TOOL_NAME_BYTES);

        let canonical_names = [
            "ocr.extract",
            "harness.delegate",
            "code_review.guide.get",
            "page_create",
            "foo.bar",
            "foo_bar",
            overlong,
        ];

        let response = catalog_page(&mut queue, "catalog-1", 10, None, &canonical_names, None);
        let emitted = response["result"]["tools"].as_array().unwrap();
        assert_eq!(emitted.len(), canonical_names.len());

        let mut emitted_wires = BTreeSet::new();
        let mut pairs = Vec::new();
        for (canonical, entry) in canonical_names.iter().zip(emitted.iter()) {
            let wire = entry["name"].as_str().unwrap().to_owned();
            assert_ne!(wire, "");
            assert!(wire.len() <= MAX_WIRE_TOOL_NAME_BYTES);
            assert!(!wire.contains('.'));
            assert!(emitted_wires.insert(wire.clone()));
            pairs.push((*canonical, wire));
        }
        assert_eq!(pairs[0].1, "ocr_extract");
        assert_eq!(pairs[1].1, "harness_delegate");
        assert_eq!(pairs[2].1, "code_review_guide_get");
        assert_eq!(pairs[3].1, "page_create");
        // Colliding pair: `foo.bar` sorts before `foo_bar`, so `foo.bar` takes `foo_bar` and
        // `foo_bar` receives a deterministic disambiguated suffix.
        assert_eq!(pairs[4].1, "foo_bar");
        assert_ne!(pairs[5].1, "foo_bar");
        assert!(pairs[5].1.starts_with("foo_bar_"));

        for (idx, (expected_canonical, wire)) in pairs.iter().enumerate() {
            assert_call_round_trip(&mut queue, idx, wire, expected_canonical);
        }

        // Unknown wire name fails closed when name map is populated.
        let unknown_call = CallbackRequest::McpMessage {
            server_name: SERVER.into(),
            message: json!({
                "jsonrpc": "2.0",
                "id": 999,
                "method": "tools/call",
                "params": {"name": "nonexistent_tool", "arguments": {}},
            }),
        };
        let Some(CallbackAction::Reply(CallbackResponse::Mcp { response })) =
            queue.callback("unknown-call", &unknown_call)
        else {
            panic!("unknown tool must fail closed synchronously");
        };
        assert!(response.get("error").is_some());
        assert_eq!(queue.drain(&scope()).unwrap(), Vec::new());
    }

    #[test]
    fn paginated_catalog_accumulates_mappings_across_pages() {
        let mut queue = Queue::default();
        assert!(queue.bind(scope()));

        let r1 = catalog_page(&mut queue, "page-1", 1, None, &["foo.bar"], Some("foo.bar"));
        assert_eq!(r1["result"]["tools"][0]["name"], "foo_bar");
        assert_eq!(r1["result"]["nextCursor"], "foo.bar");

        let r2 = catalog_page(
            &mut queue,
            "page-2",
            2,
            Some("foo.bar"),
            &["foo_bar", "ocr.extract"],
            None,
        );
        let disambiguated_foo_bar = r2["result"]["tools"][0]["name"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_ne!(disambiguated_foo_bar, "foo_bar");
        assert_eq!(r2["result"]["tools"][1]["name"], "ocr_extract");

        for (idx, (wire, expected)) in [
            ("foo_bar", "foo.bar"),
            (disambiguated_foo_bar.as_str(), "foo_bar"),
            ("ocr_extract", "ocr.extract"),
        ]
        .into_iter()
        .enumerate()
        {
            let call = CallbackRequest::McpMessage {
                server_name: SERVER.into(),
                message: json!({
                    "jsonrpc": "2.0",
                    "id": 20 + idx,
                    "method": "tools/call",
                    "params": {"name": wire, "arguments": {}},
                }),
            };
            assert!(matches!(
                queue.callback(&format!("call-{idx}"), &call),
                Some(CallbackAction::Queued)
            ));
            let prepare = queue.drain(&scope()).unwrap().remove(0);
            let ManagedToolOperation::Prepare { tool_name, .. } = prepare.operation else {
                panic!("expected Prepare");
            };
            assert_eq!(tool_name, expected);
        }
    }

    #[test]
    fn seeded_advertisements_resolve_wire_names_before_catalog_and_clear_on_revoke() {
        let ads = vec![
            ManagedToolAdvertisement {
                canonical_name: "ocr.extract".into(),
                wire_name: "ocr_extract".into(),
                description: "Extract text from an image".into(),
                input_schema: json!({"type": "object"}),
                always_load: false,
            },
            ManagedToolAdvertisement {
                canonical_name: "harness.delegate".into(),
                wire_name: "harness_delegate".into(),
                description: "Delegate to a managed harness".into(),
                input_schema: json!({"type": "object"}),
                always_load: false,
            },
        ];

        let mut queue = Queue::default();
        queue.seed_advertisements(&ads);

        // Before bind, seeded advertisements grant zero execution authority.
        let wire_call = CallbackRequest::McpMessage {
            server_name: SERVER.into(),
            message: json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {"name": "ocr_extract", "arguments": {"path": "img.png"}},
            }),
        };
        let Some(CallbackAction::Reply(CallbackResponse::Mcp { response })) =
            queue.callback("pre-bind", &wire_call)
        else {
            panic!("unbound call must fail closed");
        };
        assert!(response.get("error").is_some());

        // Immediately after bind (with NO post-bind tools/list), wire name resolves to canonical.
        assert!(queue.bind(scope()));
        assert!(matches!(
            queue.callback("seeded-call", &wire_call),
            Some(CallbackAction::Queued)
        ));
        let prepare = queue.drain(&scope()).unwrap().remove(0);
        let ManagedToolOperation::Prepare {
            tool_name,
            arguments,
            ..
        } = prepare.operation
        else {
            panic!("expected Prepare");
        };
        assert_eq!(tool_name, "ocr.extract");
        assert_eq!(arguments, json!({"path": "img.png"}));

        // Complete with CancelRequested -> fails closed and never queues Invoke.
        let (cancelled_cb, cancelled_reply) = queue
            .complete(
                &scope(),
                ManagedToolResponse {
                    version: MANAGED_TOOL_BRIDGE_VERSION,
                    request_id: prepare.request_id,
                    outcome: ManagedToolOutcome::CancelRequested,
                },
            )
            .unwrap()
            .unwrap();
        assert_eq!(cancelled_cb, "seeded-call");
        let CallbackResponse::Mcp { response } = cancelled_reply else {
            panic!("MCP response required");
        };
        assert!(response.get("error").is_some());
        assert_eq!(queue.drain(&scope()).unwrap(), Vec::new());

        // Revoke clears stale mappings and returns queue to fail-closed unbound state.
        assert_eq!(queue.revoke(&scope()).unwrap().len(), 0);
        assert!(queue.name_map.is_empty());
        assert!(queue.known_canonical_tools.is_empty());
        let Some(CallbackAction::Reply(CallbackResponse::Mcp { response })) =
            queue.callback("post-revoke", &wire_call)
        else {
            panic!("revoked call must fail closed");
        };
        assert!(response.get("error").is_some());
    }

    #[test]
    fn startup_tools_and_bound_catalog_attach_anthropic_always_load_metadata() {
        let ads = vec![
            ManagedToolAdvertisement {
                canonical_name: "feedback.report".into(),
                wire_name: "feedback_report".into(),
                description: "Report friction".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {"title": {"type": "string"}, "what_happened": {"type": "string"}},
                    "required": ["title", "what_happened"]
                }),
                always_load: true,
            },
            ManagedToolAdvertisement {
                canonical_name: "ocr.extract".into(),
                wire_name: "ocr_extract".into(),
                description: "Extract text".into(),
                input_schema: json!({"type": "object"}),
                always_load: false,
            },
        ];

        let startup = startup_tools(&ads);
        assert_eq!(startup.len(), 2);
        assert_eq!(startup[0]["name"], "feedback_report");
        assert_eq!(startup[0]["_meta"]["anthropic/alwaysLoad"], json!(true));
        assert_eq!(
            startup[0]["inputSchema"]["required"],
            json!(["title", "what_happened"])
        );
        assert_eq!(startup[1]["name"], "ocr_extract");
        assert!(startup[1].get("_meta").is_none());

        let mut queue = Queue::default();
        queue.seed_advertisements(&ads);
        assert!(queue.bind(scope()));
        let list_request = CallbackRequest::McpMessage {
            server_name: SERVER.into(),
            message: json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
        };
        assert!(matches!(
            queue.callback("list-1", &list_request),
            Some(CallbackAction::Queued)
        ));
        let catalog_req = queue.drain(&scope()).unwrap().remove(0);
        let (_, CallbackResponse::Mcp { response }) = queue
            .complete(
                &scope(),
                ManagedToolResponse {
                    version: MANAGED_TOOL_BRIDGE_VERSION,
                    request_id: catalog_req.request_id,
                    outcome: ManagedToolOutcome::Catalog {
                        tools: vec![
                            json!({
                                "name": "feedback.report",
                                "description": "Report friction",
                                "input_schema": {"type": "object", "required": ["title", "what_happened"]},
                                "always_load": true
                            }),
                            json!({
                                "name": "ocr.extract",
                                "description": "Extract text",
                                "input_schema": {"type": "object"}
                            }),
                        ],
                        next: None,
                    },
                },
            )
            .unwrap()
            .unwrap()
        else {
            panic!("MCP catalog reply expected");
        };
        let tools = response["result"]["tools"].as_array().unwrap();
        assert_eq!(tools[0]["name"], "feedback_report");
        assert_eq!(tools[0]["_meta"]["anthropic/alwaysLoad"], json!(true));
        assert_eq!(tools[1]["name"], "ocr_extract");
        assert!(tools[1].get("_meta").is_none());
    }
}

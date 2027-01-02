#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Ephemeral loopback Streamable HTTP MCP bridge for host-authorized ordinary Bcode tools.
//!
//! Never calls back into the daemon synchronously: incoming MCP `tools/list` (when bound) and
//! `tools/call` requests enqueue onto the bounded `harness-tool-queue/v1` queue, wait on a
//! per-request condvar without holding plugin or queue locks, and return once the host completes
//! the request or revokes the queue scope, or the wait times out. A question to the user has no
//! time limit: it waits until the turn ends or the client gives the call up, and the host is then
//! told to cancel it, which closes the form.
//!
//! While a native session opens (before the host's first `Submit` binds a live queue scope),
//! `tools/list` immediately serves the non-authoritative `bridged_tools` advertisements from
//! `HarnessOpenRequest` so the native agent registers every bridged Bcode tool on the session.
//! `tools/call` always fails closed whenever no live host queue scope is bound.

use bcode_harness_models::{
    MANAGED_TOOL_BRIDGE_VERSION, MAX_MANAGED_TOOL_MESSAGE_BYTES, MAX_MANAGED_TOOL_QUEUE,
    ManagedToolAdvertisement, ManagedToolNameMap, ManagedToolOperation, ManagedToolOutcome,
    ManagedToolQueueScope, ManagedToolRequest, ManagedToolResponse, managed_tools_ended,
};
use bcode_plugin_sdk::harness::{ToolQueueSignal, ToolQueueWait};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

/// MCP server identity advertised to the native agent; the name alone grants no authority.
pub const SERVER_NAME: &str = "bcode-tools";
/// Exact HTTP path served by the local loopback MCP bridge.
const MCP_PATH: &str = "/mcp";
/// Maximum total HTTP request header block size (16 KiB).
const MAX_HEADER_BYTES: usize = 16 * 1024;
/// Maximum concurrent client sockets handled by the loopback MCP bridge.
const MAX_CONCURRENT_CONNECTIONS: usize = MAX_MANAGED_TOOL_QUEUE + 4;
/// Per-socket read/write timeout so an idle or stalled client cannot hold a handler slot.
const SOCKET_IO_TIMEOUT: Duration = Duration::from_secs(10);
/// Upper bound on waiting for a bound `tools/list` catalog response from the host.
const CATALOG_WAIT_TIMEOUT: Duration = Duration::from_secs(30);
/// Upper bound on waiting for a bound `tools/call` response from the host (may include user
/// approval), except for [`QUESTION_TOOL`].
const CALL_WAIT_TIMEOUT: Duration = Duration::from_secs(300);
/// Canonical name of Bcode's tool that asks the user.
const QUESTION_TOOL: &str = "question";
/// How often a waiting question checks that its client still waits for the answer.
const CLIENT_CHECK_INTERVAL: Duration = Duration::from_millis(250);
/// Requests of the client that may wait at once. One place of the host's queue stays free, so
/// that a question can be cancelled while every other place is taken.
const MAX_PENDING_REQUESTS: usize = MAX_MANAGED_TOOL_QUEUE - 1;
/// MCP protocol versions echoed directly during `initialize`.
const SUPPORTED_PROTOCOL_VERSIONS: [&str; 3] = ["2024-11-05", "2025-03-26", "2025-11-25"];
/// Default MCP protocol version when the client requests an unrecognized version.
const DEFAULT_PROTOCOL_VERSION: &str = "2025-11-25";

/// One waiting HTTP handler's reply slot. Never locks [`Queue`] while waiting.
struct Waiter {
    response: Mutex<Option<Value>>,
    ready: Condvar,
}

impl Waiter {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            response: Mutex::new(None),
            ready: Condvar::new(),
        })
    }

    fn resolve(&self, value: Value) {
        if let Ok(mut guard) = self.response.lock()
            && guard.is_none()
        {
            *guard = Some(value);
            self.ready.notify_all();
        }
    }

    /// Wait up to `timeout`, or without one for as long as `client_waits`.
    fn wait(&self, timeout: Option<Duration>, client_waits: &dyn Fn() -> bool) -> Option<Value> {
        let deadline = timeout.map(|timeout| Instant::now() + timeout);
        let Ok(mut guard) = self.response.lock() else {
            return None;
        };
        while guard.is_none() {
            let remaining = match deadline {
                Some(deadline) => deadline.saturating_duration_since(Instant::now()),
                None if client_waits() => CLIENT_CHECK_INTERVAL,
                None => Duration::ZERO,
            };
            if remaining.is_zero() {
                return None;
            }
            match self.ready.wait_timeout(guard, remaining) {
                Ok((next, _)) => guard = next,
                Err(_) => return None,
            }
        }
        guard.take()
    }
}

enum PendingOperation {
    Catalog,
    Prepare {
        invocation_id: String,
    },
    Invoke {
        invocation_id: String,
    },
    /// Cancels an ended question. No client waits for the reply.
    Cancel,
}

struct PendingCall {
    rpc_id: Value,
    operation: PendingOperation,
    waiter: Arc<Waiter>,
    question: Question,
}

/// Whether a pending call asks the user.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Question {
    No,
    Waiting,
    /// Its client was answered without the user. It stays pending until the host replies.
    Ended,
}

enum EnqueueAction {
    Immediate(Value),
    Wait {
        request_id: String,
        waiter: Arc<Waiter>,
        /// `None` for a question.
        timeout: Option<Duration>,
    },
}

/// Time limit of a call that is not a question.
struct CallLimit(Duration);

impl Default for CallLimit {
    fn default() -> Self {
        Self(CALL_WAIT_TIMEOUT)
    }
}

/// Ephemeral bounded host/adapter managed-tool queue for one native session.
#[derive(Default)]
pub struct Queue {
    initial_advertisements: Vec<ManagedToolAdvertisement>,
    name_map: ManagedToolNameMap,
    canonical_to_wire: BTreeMap<String, String>,
    wire_to_canonical: BTreeMap<String, String>,
    scope: Option<ManagedToolQueueScope>,
    revoked: bool,
    queued: VecDeque<ManagedToolRequest>,
    /// Wakes a held drain; notified on every queued request and when the binding or
    /// everything queued ends.
    changed: ToolQueueSignal,
    pending: BTreeMap<String, PendingCall>,
    next: u64,
    call_limit: CallLimit,
}

impl Queue {
    /// Construct an unbound queue seeded with non-authoritative `HarnessOpenRequest` advertisements.
    #[must_use]
    pub fn with_advertisements(advertisements: &[ManagedToolAdvertisement]) -> Self {
        let mut queue = Self::default();
        queue.set_advertisements(advertisements);
        queue
    }

    /// Replace the non-authoritative initial advertisements and seed the wire/canonical name map.
    pub fn set_advertisements(&mut self, advertisements: &[ManagedToolAdvertisement]) {
        self.initial_advertisements = advertisements.to_vec();
        self.name_map = ManagedToolNameMap::from_canonical_names(
            advertisements.iter().map(|ad| ad.canonical_name.as_str()),
        );
        self.canonical_to_wire.clear();
        self.wire_to_canonical.clear();
        for ad in advertisements {
            self.canonical_to_wire
                .insert(ad.canonical_name.clone(), ad.wire_name.clone());
            self.wire_to_canonical
                .insert(ad.wire_name.clone(), ad.canonical_name.clone());
        }
    }

    /// Current bound host queue scope, if any.
    #[must_use]
    pub const fn scope(&self) -> Option<&ManagedToolQueueScope> {
        self.scope.as_ref()
    }

    /// Bind an exact host-issued queue scope. Idempotent for an identical scope; rejects an
    /// invalid scope, or any other while one is still bound.
    pub fn bind(&mut self, scope: ManagedToolQueueScope) -> bool {
        if scope.validate().is_err() {
            return false;
        }
        if let Some(existing) = &self.scope {
            return existing == &scope;
        }
        self.scope = Some(scope);
        self.revoked = false;
        true
    }

    /// Wait for a change after which a drain may answer differently. Take it before draining.
    #[must_use]
    pub fn changes(&self) -> ToolQueueWait {
        self.changed.wait()
    }

    /// Drain queued requests for the exact bound scope, as many as the host has places for.
    pub fn drain(&mut self, scope: &ManagedToolQueueScope) -> Option<Vec<ManagedToolRequest>> {
        if self.scope.as_ref() != Some(scope) {
            return None;
        }
        let at_host = self.pending.len().saturating_sub(self.queued.len());
        let places = MAX_MANAGED_TOOL_QUEUE.saturating_sub(at_host);
        let count = self.queued.len().min(places);
        Some(self.queued.drain(..count).collect())
    }

    /// Consume one exact correlated host response. A `Prepared` outcome enqueues the exact
    /// `Invoke` step; terminal outcomes immediately wake the waiting HTTP request. A malformed
    /// payload fails only the call it answers: an error here would end the whole queue.
    ///
    /// # Errors
    /// * Returns `Err(())` on scope mismatch, unsupported version or unknown `request_id`.
    #[allow(clippy::result_unit_err)]
    pub fn complete(
        &mut self,
        scope: &ManagedToolQueueScope,
        response: ManagedToolResponse,
    ) -> Result<(), ()> {
        if self.scope.as_ref() != Some(scope) || response.version != MANAGED_TOOL_BRIDGE_VERSION {
            return Err(());
        }
        let pending = self.pending.remove(&response.request_id).ok_or(())?;
        match (pending.operation, response.outcome) {
            (PendingOperation::Cancel, _) => {}
            // Prepared for nobody: release the preparation instead of asking the user.
            (PendingOperation::Prepare { invocation_id }, ManagedToolOutcome::Prepared { .. })
                if pending.question == Question::Ended =>
            {
                self.cancel_invocation(invocation_id);
            }
            (
                PendingOperation::Prepare { invocation_id },
                ManagedToolOutcome::Prepared {
                    invocation_id: actual,
                    preparation_sha256,
                },
            ) if invocation_id == actual => {
                let request = ManagedToolRequest {
                    version: MANAGED_TOOL_BRIDGE_VERSION,
                    request_id: response.request_id.clone(),
                    operation: ManagedToolOperation::Invoke {
                        invocation_id: invocation_id.clone(),
                        preparation_sha256,
                    },
                };
                if request.validate().is_err() {
                    pending.waiter.resolve(json_rpc_error(
                        &pending.rpc_id,
                        -32000,
                        "Invalid host tool preparation",
                    ));
                    return Ok(());
                }
                self.pending.insert(
                    response.request_id,
                    PendingCall {
                        rpc_id: pending.rpc_id,
                        operation: PendingOperation::Invoke { invocation_id },
                        waiter: pending.waiter,
                        question: pending.question,
                    },
                );
                self.queued.push_back(request);
                self.changed.notify();
            }
            (PendingOperation::Catalog, ManagedToolOutcome::Catalog { tools, next }) => {
                let mapped = self.map_catalog_tools(tools);
                let mut result = json!({ "tools": mapped });
                if let Some(next_cursor) = next {
                    result["nextCursor"] = json!(next_cursor);
                }
                pending
                    .waiter
                    .resolve(json_rpc_result(&pending.rpc_id, &result));
            }
            (PendingOperation::Invoke { .. }, ManagedToolOutcome::Recorded { result }) => {
                let (Some(output), Some(is_error)) = (
                    result["model_output"].as_str(),
                    result["is_error"].as_bool(),
                ) else {
                    pending.waiter.resolve(json_rpc_error(
                        &pending.rpc_id,
                        -32000,
                        "Malformed host tool result",
                    ));
                    return Ok(());
                };
                pending.waiter.resolve(json_rpc_result(
                    &pending.rpc_id,
                    &json!({
                        "content": [{ "type": "text", "text": output }],
                        "isError": is_error,
                    }),
                ));
            }
            // The tool refused the call itself; its explanation lets the agent correct it.
            (_, ManagedToolOutcome::Failed { message }) => {
                pending.waiter.resolve(json_rpc_result(
                    &pending.rpc_id,
                    &json!({
                        "content": [{ "type": "text", "text": message }],
                        "isError": true,
                    }),
                ));
            }
            (_, outcome) => {
                pending.waiter.resolve(json_rpc_error(
                    &pending.rpc_id,
                    -32000,
                    outcome.without_result(),
                ));
            }
        }
        Ok(())
    }

    /// Revoke the exact bound scope and immediately fail every waiting request.
    pub fn revoke(&mut self, scope: &ManagedToolQueueScope) -> bool {
        if self.scope.as_ref() != Some(scope) {
            return false;
        }
        self.clear_bound_and_wake();
        true
    }

    /// Unconditionally unbind and wake every waiting request (used on session close/teardown).
    pub fn shutdown(&mut self) {
        self.clear_bound_and_wake();
    }

    fn clear_bound_and_wake(&mut self) {
        self.scope = None;
        self.revoked = true;
        self.queued.clear();
        self.changed.notify();
        for pending in std::mem::take(&mut self.pending).into_values() {
            let invoked = matches!(pending.operation, PendingOperation::Invoke { .. });
            pending.waiter.resolve(json_rpc_error(
                &pending.rpc_id,
                -32000,
                managed_tools_ended(invoked),
            ));
        }
    }

    fn cancel_pending(&mut self, request_id: &str) {
        self.pending.remove(request_id);
        self.queued.retain(|req| req.request_id != request_id);
    }

    /// Answer the client of a waiting question with `message`, and cancel the question at the host.
    fn end_question(&mut self, request_id: &str, message: &str) {
        let Some(call) = self.pending.get_mut(request_id) else {
            return;
        };
        if call.question != Question::Waiting {
            return;
        }
        call.question = Question::Ended;
        call.waiter
            .resolve(json_rpc_error(&call.rpc_id, -32000, message));
        let invoked = match &call.operation {
            PendingOperation::Invoke { invocation_id } => Some(invocation_id.clone()),
            _ => None,
        };
        let queued = self.queued.len();
        self.queued
            .retain(|request| request.request_id != request_id);
        if self.queued.len() < queued {
            // The host never got this step, so it will not reply to it.
            self.pending.remove(request_id);
        }
        if let Some(invocation_id) = invoked {
            self.cancel_invocation(invocation_id);
        }
    }

    /// End every waiting question, because the turn that asked them is over.
    pub fn end_questions(&mut self) {
        let waiting: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, call)| call.question == Question::Waiting)
            .map(|(request_id, _)| request_id.clone())
            .collect();
        for request_id in waiting {
            self.end_question(&request_id, "The turn ended before the user answered");
        }
    }

    /// End the question that the client's request `rpc_id` asked. Several MCP clients can use the
    /// same ID, so nothing ends unless exactly one pending request has it.
    fn end_cancelled_question(&mut self, rpc_id: &Value) {
        let mut matching = self.pending.iter().filter(|(_, call)| {
            call.rpc_id == *rpc_id && !matches!(call.operation, PendingOperation::Cancel)
        });
        let (Some((request_id, _)), None) = (matching.next(), matching.next()) else {
            return;
        };
        let request_id = request_id.clone();
        self.end_question(&request_id, "The call was cancelled");
    }

    fn cancel_invocation(&mut self, invocation_id: String) {
        let Some(next) = self.next.checked_add(1) else {
            return;
        };
        self.next = next;
        let request_id = format!("queue:{next}");
        self.pending.insert(
            request_id.clone(),
            PendingCall {
                rpc_id: Value::Null,
                operation: PendingOperation::Cancel,
                waiter: Waiter::new(),
                question: Question::No,
            },
        );
        self.queued.push_back(ManagedToolRequest {
            version: MANAGED_TOOL_BRIDGE_VERSION,
            request_id,
            operation: ManagedToolOperation::Cancel { invocation_id },
        });
        self.changed.notify();
    }

    fn resolve_canonical<'a>(&'a self, wire_or_canonical: &'a str) -> &'a str {
        if let Some(canonical) = self.wire_to_canonical.get(wire_or_canonical) {
            return canonical.as_str();
        }
        self.name_map
            .resolve_canonical(wire_or_canonical)
            .unwrap_or(wire_or_canonical)
    }

    fn map_catalog_tools(&mut self, tools: Vec<Value>) -> Vec<Value> {
        let missing_canonical = tools.iter().any(|tool| {
            tool.get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| !self.canonical_to_wire.contains_key(name))
        });
        if missing_canonical {
            let mut all_canonical: BTreeSet<String> = self
                .initial_advertisements
                .iter()
                .map(|ad| ad.canonical_name.clone())
                .collect();
            for name in self.canonical_to_wire.keys() {
                all_canonical.insert(name.clone());
            }
            for tool in &tools {
                if let Some(name) = tool.get("name").and_then(Value::as_str) {
                    all_canonical.insert(name.to_owned());
                }
            }
            self.name_map = ManagedToolNameMap::from_canonical_names(all_canonical);
            for (canonical, wire) in self.name_map.entries() {
                if !self.canonical_to_wire.contains_key(canonical)
                    && !self.wire_to_canonical.contains_key(wire)
                {
                    self.canonical_to_wire
                        .insert(canonical.to_owned(), wire.to_owned());
                    self.wire_to_canonical
                        .insert(wire.to_owned(), canonical.to_owned());
                }
            }
        }
        tools
            .into_iter()
            .filter_map(|tool| {
                let canonical = tool.get("name")?.as_str()?;
                let wire = self
                    .canonical_to_wire
                    .get(canonical)
                    .map(String::as_str)
                    .or_else(|| self.name_map.to_wire(canonical))
                    .unwrap_or(canonical);
                let description = tool
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let input_schema = tool
                    .get("input_schema")
                    .cloned()
                    .filter(Value::is_object)
                    .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
                let always_load = tool
                    .get("always_load")
                    .and_then(Value::as_bool)
                    .unwrap_or_else(|| {
                        self.initial_advertisements
                            .iter()
                            .any(|ad| ad.canonical_name == canonical && ad.always_load)
                    });
                let mut entry = json!({
                    "name": wire,
                    "description": description,
                    "inputSchema": input_schema,
                });
                if always_load {
                    entry["_meta"] = json!({ "anthropic/alwaysLoad": true });
                }
                Some(entry)
            })
            .collect()
    }

    fn unbound_tools_list_result(&self) -> Value {
        let tools: Vec<Value> = self
            .initial_advertisements
            .iter()
            .map(|ad| {
                let mut entry = json!({
                    "name": ad.wire_name,
                    "description": ad.description,
                    "inputSchema": ad.input_schema,
                });
                if ad.always_load {
                    entry["_meta"] = json!({ "anthropic/alwaysLoad": true });
                }
                entry
            })
            .collect();
        json!({ "tools": tools })
    }

    fn enqueue_tools_list(&mut self, rpc_id: Value, params: &Value) -> EnqueueAction {
        if self.scope.is_none() {
            return EnqueueAction::Immediate(json_rpc_result(
                &rpc_id,
                &self.unbound_tools_list_result(),
            ));
        }
        if self.pending.len() >= MAX_PENDING_REQUESTS {
            return EnqueueAction::Immediate(json_rpc_error(
                &rpc_id,
                -32000,
                "Host tool queue full",
            ));
        }
        let after = params
            .get("cursor")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let Some(next) = self.next.checked_add(1) else {
            return EnqueueAction::Immediate(json_rpc_error(&rpc_id, -32000, "Queue exhausted"));
        };
        self.next = next;
        let request_id = format!("queue:{next}");
        let request = ManagedToolRequest {
            version: MANAGED_TOOL_BRIDGE_VERSION,
            request_id: request_id.clone(),
            operation: ManagedToolOperation::Catalog { after, limit: 64 },
        };
        if request.validate().is_err() {
            return EnqueueAction::Immediate(json_rpc_error(
                &rpc_id,
                -32602,
                "Invalid bounded tool request",
            ));
        }
        let waiter = Waiter::new();
        self.pending.insert(
            request_id.clone(),
            PendingCall {
                rpc_id,
                operation: PendingOperation::Catalog,
                waiter: Arc::clone(&waiter),
                question: Question::No,
            },
        );
        self.queued.push_back(request);
        self.changed.notify();
        EnqueueAction::Wait {
            request_id,
            waiter,
            timeout: Some(CATALOG_WAIT_TIMEOUT),
        }
    }

    fn enqueue_tools_call(&mut self, rpc_id: Value, params: &Value) -> EnqueueAction {
        let Some(scope) = self.scope.as_ref() else {
            let message = if self.revoked {
                managed_tools_ended(false)
            } else {
                "Host tool queue unavailable"
            };
            return EnqueueAction::Immediate(json_rpc_error(&rpc_id, -32000, message));
        };
        let Some(wire_name) = params
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
        else {
            return EnqueueAction::Immediate(json_rpc_error(&rpc_id, -32602, "Tool name required"));
        };
        let arguments = match params.get("arguments") {
            None | Some(Value::Null) => json!({}),
            Some(Value::Object(map)) => Value::Object(map.clone()),
            Some(_) => {
                return EnqueueAction::Immediate(json_rpc_error(
                    &rpc_id,
                    -32602,
                    "Tool arguments must be a JSON object",
                ));
            }
        };
        if self.pending.len() >= MAX_PENDING_REQUESTS {
            return EnqueueAction::Immediate(json_rpc_error(
                &rpc_id,
                -32000,
                "Host tool queue full",
            ));
        }
        let Some(inv_seq) = self.next.checked_add(1) else {
            return EnqueueAction::Immediate(json_rpc_error(&rpc_id, -32000, "Queue exhausted"));
        };
        let Some(req_seq) = inv_seq.checked_add(1) else {
            return EnqueueAction::Immediate(json_rpc_error(&rpc_id, -32000, "Queue exhausted"));
        };
        let invocation_id = format!("mcp:{}:{inv_seq}", scope.bridge_id);
        let request_id = format!("queue:{req_seq}");
        let canonical_name = self.resolve_canonical(wire_name).to_owned();
        let is_question = canonical_name == QUESTION_TOOL;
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
            return EnqueueAction::Immediate(json_rpc_error(
                &rpc_id,
                -32602,
                "Invalid bounded tool request",
            ));
        }
        self.next = req_seq;
        let waiter = Waiter::new();
        self.pending.insert(
            request_id.clone(),
            PendingCall {
                rpc_id,
                operation: PendingOperation::Prepare { invocation_id },
                waiter: Arc::clone(&waiter),
                question: if is_question {
                    Question::Waiting
                } else {
                    Question::No
                },
            },
        );
        self.queued.push_back(request);
        self.changed.notify();
        EnqueueAction::Wait {
            request_id,
            waiter,
            timeout: (!is_question).then_some(self.call_limit.0),
        }
    }
}

/// Ephemeral loopback Streamable HTTP MCP server bound to one native session's [`Queue`].
/// Dropping it shuts down the queue and stops listening.
pub struct McpBridgeServer {
    addr: SocketAddr,
    token: Arc<Zeroizing<String>>,
    queue: Arc<Mutex<Queue>>,
    shutdown: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
}

impl McpBridgeServer {
    /// Start listening on an ephemeral `127.0.0.1:0` loopback port with a fresh random Bearer token.
    ///
    /// # Errors
    /// * Returns an I/O error if binding the loopback socket or spawning the accept loop fails.
    pub fn start(queue: Arc<Mutex<Queue>>) -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let token = Arc::new(generate_bearer_token());
        let shutdown = Arc::new(AtomicBool::new(false));
        let active_connections = Arc::new(AtomicUsize::new(0));

        let accept_queue = Arc::clone(&queue);
        let accept_token = Arc::clone(&token);
        let accept_shutdown = Arc::clone(&shutdown);
        let accept_thread = thread::Builder::new()
            .name(format!("bcode-mcp-{}", addr.port()))
            .spawn(move || {
                accept_loop(
                    &listener,
                    &accept_queue,
                    &accept_token,
                    &accept_shutdown,
                    &active_connections,
                );
            })?;

        Ok(Self {
            addr,
            token,
            queue,
            shutdown,
            accept_thread: Some(accept_thread),
        })
    }

    /// End every question that still waits for the user (see [`Queue::end_questions`]).
    pub fn end_questions(&self) {
        if let Ok(mut queue) = self.queue.lock() {
            queue.end_questions();
        }
    }

    /// Loopback socket address of this server.
    #[must_use]
    pub const fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Streamable HTTP MCP endpoint URL (`http://127.0.0.1:<port>/mcp`).
    #[must_use]
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}{MCP_PATH}", self.addr.port())
    }

    /// Value of the `Authorization` header that every request of the client must carry.
    #[must_use]
    pub fn authorization(&self) -> String {
        format!("Bearer {}", self.token.as_str())
    }
}

impl Drop for McpBridgeServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Ok(mut queue) = self.queue.lock() {
            queue.shutdown();
        }
        // Wake the blocking `TcpListener::accept` immediately.
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(100));
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
    }
}

struct ConnectionPermit {
    active: Arc<AtomicUsize>,
}

impl ConnectionPermit {
    fn try_acquire(active: &Arc<AtomicUsize>) -> Option<Self> {
        let mut current = active.load(Ordering::Acquire);
        loop {
            if current >= MAX_CONCURRENT_CONNECTIONS {
                return None;
            }
            match active.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Some(Self {
                        active: Arc::clone(active),
                    });
                }
                Err(observed) => current = observed,
            }
        }
    }
}

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

fn accept_loop(
    listener: &TcpListener,
    queue: &Arc<Mutex<Queue>>,
    token: &Arc<Zeroizing<String>>,
    shutdown: &Arc<AtomicBool>,
    active_connections: &Arc<AtomicUsize>,
) {
    for incoming in listener.incoming() {
        if shutdown.load(Ordering::SeqCst) {
            break;
        }
        let Ok(mut stream) = incoming else {
            if shutdown.load(Ordering::SeqCst) {
                break;
            }
            continue;
        };
        let Some(permit) = ConnectionPermit::try_acquire(active_connections) else {
            let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
            let _ = write_http_response(
                &mut stream,
                503,
                "Service Unavailable",
                &[],
                b"Too many concurrent connections",
            );
            continue;
        };
        let handler_queue = Arc::clone(queue);
        let handler_token = Arc::clone(token);
        let handler_shutdown = Arc::clone(shutdown);
        let _ = thread::Builder::new()
            .name("bcode-mcp-conn".to_owned())
            .spawn(move || {
                let _permit = permit;
                handle_connection(stream, &handler_queue, &handler_token, &handler_shutdown);
            });
    }
}

enum HttpParseError {
    BadRequest(&'static str),
    PayloadTooLarge,
    HeadersTooLarge,
    Unauthorized,
    NotFound,
    MethodNotAllowed,
    Io,
}

struct ParsedRequest {
    body: Vec<u8>,
}

fn handle_connection(
    mut stream: TcpStream,
    queue: &Arc<Mutex<Queue>>,
    token: &Zeroizing<String>,
    shutdown: &AtomicBool,
) {
    let _ = stream.set_read_timeout(Some(SOCKET_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(SOCKET_IO_TIMEOUT));

    let parsed = match read_http_request(&mut stream, token) {
        Ok(request) => request,
        Err(HttpParseError::Unauthorized) => {
            let _ = write_http_response(&mut stream, 401, "Unauthorized", &[], b"Unauthorized");
            close_after_rejection(&mut stream);
            return;
        }
        Err(HttpParseError::NotFound) => {
            let _ = write_http_response(&mut stream, 404, "Not Found", &[], b"Not Found");
            close_after_rejection(&mut stream);
            return;
        }
        Err(HttpParseError::MethodNotAllowed) => {
            let _ = write_http_response(
                &mut stream,
                405,
                "Method Not Allowed",
                &[("Allow", "POST")],
                b"Method Not Allowed",
            );
            close_after_rejection(&mut stream);
            return;
        }
        Err(HttpParseError::PayloadTooLarge) => {
            let _ = write_http_response(
                &mut stream,
                413,
                "Payload Too Large",
                &[],
                b"Payload Too Large",
            );
            close_after_rejection(&mut stream);
            return;
        }
        Err(HttpParseError::HeadersTooLarge) => {
            let _ = write_http_response(
                &mut stream,
                431,
                "Request Header Fields Too Large",
                &[],
                b"Request Header Fields Too Large",
            );
            close_after_rejection(&mut stream);
            return;
        }
        Err(HttpParseError::BadRequest(msg)) => {
            let _ = write_http_response(&mut stream, 400, "Bad Request", &[], msg.as_bytes());
            close_after_rejection(&mut stream);
            return;
        }
        Err(HttpParseError::Io) => return,
    };

    let Ok(message) = serde_json::from_slice::<Value>(&parsed.body) else {
        let _ = write_http_response(&mut stream, 400, "Bad Request", &[], b"Malformed JSON");
        close_after_rejection(&mut stream);
        return;
    };
    if !message.is_object() {
        let _ = write_http_response(
            &mut stream,
            400,
            "Bad Request",
            &[],
            b"Expected JSON object",
        );
        close_after_rejection(&mut stream);
        return;
    }

    let reply = dispatch_mcp_message(&message, queue, shutdown, &|| client_waits(&stream));
    match reply {
        McpHttpReply::Accepted => {
            let _ = write_http_response(&mut stream, 202, "Accepted", &[], b"");
        }
        McpHttpReply::Json(payload) => {
            if let Ok(bytes) = serde_json::to_vec(&payload) {
                let _ = write_http_response(
                    &mut stream,
                    200,
                    "OK",
                    &[("Content-Type", "application/json")],
                    &bytes,
                );
            }
        }
    }
}

/// Whether the client still holds the connection open to receive a response.
fn client_waits(stream: &TcpStream) -> bool {
    if stream.set_nonblocking(true).is_err() {
        return false;
    }
    let waits = match stream.peek(&mut [0]) {
        Ok(read) => read > 0,
        Err(error) => error.kind() == io::ErrorKind::WouldBlock,
    };
    stream.set_nonblocking(false).is_ok() && waits
}

/// Close a connection whose request was answered before all of it was read. Closing a socket
/// with unread input makes the kernel reset the connection, which can discard the response
/// before the client reads it. So stop writing (the client sees the response end), then
/// discard what the client still sends, bounded, until it closes its side.
fn close_after_rejection(stream: &mut TcpStream) {
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let limit =
        u64::try_from(MAX_MANAGED_TOOL_MESSAGE_BYTES + MAX_HEADER_BYTES).unwrap_or(u64::MAX);
    let _ = io::copy(&mut Read::by_ref(stream).take(limit), &mut io::sink());
}

enum McpHttpReply {
    Accepted,
    Json(Value),
}

/// Act on a notification of the client. Only a cancelled request matters here.
fn accept_notification(method: &str, message: &Value, queue: &Mutex<Queue>) {
    if method == "notifications/cancelled"
        && let Some(cancelled) = message.pointer("/params/requestId")
        && let Ok(mut queue) = queue.lock()
    {
        queue.end_cancelled_question(cancelled);
    }
}

fn dispatch_mcp_message(
    message: &Value,
    queue: &Arc<Mutex<Queue>>,
    shutdown: &AtomicBool,
    client_waits: &dyn Fn() -> bool,
) -> McpHttpReply {
    if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        let id = message.get("id").cloned().unwrap_or(Value::Null);
        return McpHttpReply::Json(json_rpc_error(&id, -32600, "Invalid Request"));
    }
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        let id = message.get("id").cloned().unwrap_or(Value::Null);
        return McpHttpReply::Json(json_rpc_error(&id, -32600, "Method required"));
    };

    // Notifications carry no `id` field and are acknowledged with HTTP 202 Accepted.
    if message.get("id").is_none() {
        accept_notification(method, message, queue);
        return McpHttpReply::Accepted;
    }

    let rpc_id = message.get("id").cloned().unwrap_or(Value::Null);
    if !is_valid_rpc_id(&rpc_id) {
        return McpHttpReply::Json(json_rpc_error(&Value::Null, -32600, "Invalid JSON-RPC id"));
    }

    let params = message.get("params").unwrap_or(&Value::Null);
    match method {
        "server/discover" | "ping" | "notifications/initialized" => {
            McpHttpReply::Json(json_rpc_result(&rpc_id, &json!({})))
        }
        "initialize" => {
            let requested = params.get("protocolVersion").and_then(Value::as_str);
            let negotiated = requested
                .filter(|version| SUPPORTED_PROTOCOL_VERSIONS.contains(version))
                .unwrap_or(DEFAULT_PROTOCOL_VERSION);
            McpHttpReply::Json(json_rpc_result(
                &rpc_id,
                &json!({
                    "protocolVersion": negotiated,
                    // A client asks for the tools once: nothing tells it of a change.
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": SERVER_NAME,
                        "version": "1.0"
                    }
                }),
            ))
        }
        "tools/list" => {
            if shutdown.load(Ordering::SeqCst) {
                return McpHttpReply::Json(json_rpc_error(
                    &rpc_id,
                    -32000,
                    "Host tool queue unavailable",
                ));
            }
            let action = {
                let Ok(mut guard) = queue.lock() else {
                    return McpHttpReply::Json(json_rpc_error(
                        &rpc_id,
                        -32000,
                        "Host tool queue unavailable",
                    ));
                };
                guard.enqueue_tools_list(rpc_id.clone(), params)
            };
            await_action(
                action,
                queue,
                &rpc_id,
                "Host tool catalog timed out",
                client_waits,
            )
        }
        "tools/call" => {
            if shutdown.load(Ordering::SeqCst) {
                return McpHttpReply::Json(json_rpc_error(
                    &rpc_id,
                    -32000,
                    managed_tools_ended(false),
                ));
            }
            let action = {
                let Ok(mut guard) = queue.lock() else {
                    return McpHttpReply::Json(json_rpc_error(
                        &rpc_id,
                        -32000,
                        "Host tool queue unavailable",
                    ));
                };
                guard.enqueue_tools_call(rpc_id.clone(), params)
            };
            await_action(
                action,
                queue,
                &rpc_id,
                "Host tool invocation timed out",
                client_waits,
            )
        }
        _ => McpHttpReply::Json(json_rpc_error(
            &rpc_id,
            -32601,
            "Unsupported host tool method",
        )),
    }
}

fn await_action(
    action: EnqueueAction,
    queue: &Arc<Mutex<Queue>>,
    rpc_id: &Value,
    timeout_message: &str,
    client_waits: &dyn Fn() -> bool,
) -> McpHttpReply {
    match action {
        EnqueueAction::Immediate(response) => McpHttpReply::Json(response),
        EnqueueAction::Wait {
            request_id,
            waiter,
            timeout,
        } => waiter.wait(timeout, client_waits).map_or_else(
            || {
                if let Ok(mut guard) = queue.lock() {
                    if timeout.is_none() {
                        guard.end_question(&request_id, "The client left");
                    } else {
                        guard.cancel_pending(&request_id);
                    }
                }
                McpHttpReply::Json(json_rpc_error(rpc_id, -32000, timeout_message))
            },
            McpHttpReply::Json,
        ),
    }
}

fn parse_request_line(line: &[u8]) -> Result<(String, String), HttpParseError> {
    let Ok(request_line) = std::str::from_utf8(line) else {
        return Err(HttpParseError::BadRequest("Invalid request line"));
    };
    let mut parts = request_line.split_whitespace();
    let Some(method) = parts.next() else {
        return Err(HttpParseError::BadRequest("Missing HTTP method"));
    };
    let Some(path) = parts.next() else {
        return Err(HttpParseError::BadRequest("Missing HTTP path"));
    };
    let Some(version) = parts.next() else {
        return Err(HttpParseError::BadRequest("Missing HTTP version"));
    };
    if parts.next().is_some() || !matches!(version, "HTTP/1.1" | "HTTP/1.0") {
        return Err(HttpParseError::BadRequest("Unsupported HTTP version"));
    }
    Ok((method.to_owned(), path.to_owned()))
}

fn read_http_request(
    stream: &mut TcpStream,
    expected_token: &Zeroizing<String>,
) -> Result<ParsedRequest, HttpParseError> {
    let mut reader = BufReader::new(stream);
    let mut header_bytes = 0_usize;
    let mut line = Vec::new();
    let mut request_line: Option<(String, String)> = None;
    let mut authorization: Option<String> = None;
    let mut content_length: Option<usize> = None;
    let mut chunked = false;

    loop {
        line.clear();
        let read = read_bounded_line(&mut reader, &mut line, MAX_HEADER_BYTES - header_bytes)?;
        if read == 0 {
            return Err(HttpParseError::Io);
        }
        header_bytes = header_bytes.saturating_add(read);
        if header_bytes > MAX_HEADER_BYTES {
            return Err(HttpParseError::HeadersTooLarge);
        }
        let trimmed = trim_crlf(&line);
        if request_line.is_none() {
            request_line = Some(parse_request_line(trimmed)?);
            continue;
        }
        if trimmed.is_empty() {
            break;
        }
        let Ok(header_line) = std::str::from_utf8(trimmed) else {
            return Err(HttpParseError::BadRequest("Non-UTF8 header"));
        };
        let Some((name, value)) = header_line.split_once(':') else {
            return Err(HttpParseError::BadRequest("Malformed header"));
        };
        let name = name.trim();
        let value = value.trim();
        if name.eq_ignore_ascii_case("authorization") {
            authorization = Some(value.to_owned());
        } else if name.eq_ignore_ascii_case("content-length") {
            let parsed = value
                .parse::<usize>()
                .map_err(|_| HttpParseError::BadRequest("Invalid Content-Length"))?;
            if let Some(existing) = content_length
                && existing != parsed
            {
                return Err(HttpParseError::BadRequest("Conflicting Content-Length"));
            }
            content_length = Some(parsed);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            if value.eq_ignore_ascii_case("chunked") {
                chunked = true;
            } else {
                return Err(HttpParseError::BadRequest("Unsupported Transfer-Encoding"));
            }
        }
    }

    let (method, path) = request_line.ok_or(HttpParseError::BadRequest("Missing request line"))?;
    // Authenticate before exposing route or method details.
    if !verify_bearer_auth(authorization.as_deref(), expected_token) {
        return Err(HttpParseError::Unauthorized);
    }
    if path != MCP_PATH {
        return Err(HttpParseError::NotFound);
    }
    if method != "POST" {
        return Err(HttpParseError::MethodNotAllowed);
    }
    if chunked && content_length.is_some() {
        return Err(HttpParseError::BadRequest(
            "Both Transfer-Encoding and Content-Length present",
        ));
    }

    let body = if chunked {
        read_chunked_body(&mut reader, MAX_MANAGED_TOOL_MESSAGE_BYTES)?
    } else {
        let len = content_length.unwrap_or(0);
        if len > MAX_MANAGED_TOOL_MESSAGE_BYTES {
            return Err(HttpParseError::PayloadTooLarge);
        }
        let mut buf = vec![0_u8; len];
        reader
            .read_exact(&mut buf)
            .map_err(|_| HttpParseError::BadRequest("Incomplete request body"))?;
        buf
    };

    Ok(ParsedRequest { body })
}

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<usize, HttpParseError> {
    let mut total = 0_usize;
    loop {
        let available = reader.fill_buf().map_err(|_| HttpParseError::Io)?;
        if available.is_empty() {
            return Ok(total);
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if total.saturating_add(take) > max_bytes {
                return Err(HttpParseError::HeadersTooLarge);
            }
            out.extend_from_slice(&available[..take]);
            reader.consume(take);
            return Ok(total + take);
        }
        let len = available.len();
        if total.saturating_add(len) > max_bytes {
            return Err(HttpParseError::HeadersTooLarge);
        }
        out.extend_from_slice(available);
        reader.consume(len);
        total += len;
    }
}

fn read_chunked_body<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Vec<u8>, HttpParseError> {
    let mut body = Vec::new();
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = read_bounded_line(reader, &mut line, 1024)?;
        if read == 0 {
            return Err(HttpParseError::BadRequest("Truncated chunk header"));
        }
        let trimmed = trim_crlf(&line);
        let Ok(size_str) = std::str::from_utf8(trimmed) else {
            return Err(HttpParseError::BadRequest("Invalid chunk size"));
        };
        let size_hex = size_str.split(';').next().unwrap_or("").trim();
        let chunk_size = usize::from_str_radix(size_hex, 16)
            .map_err(|_| HttpParseError::BadRequest("Malformed chunk size"))?;
        if chunk_size == 0 {
            // Drain optional trailing headers until blank line.
            loop {
                line.clear();
                let trailer = read_bounded_line(reader, &mut line, 1024)?;
                if trailer == 0 || trim_crlf(&line).is_empty() {
                    break;
                }
            }
            return Ok(body);
        }
        if body.len().saturating_add(chunk_size) > max_bytes {
            return Err(HttpParseError::PayloadTooLarge);
        }
        let start = body.len();
        body.resize(start + chunk_size, 0);
        reader
            .read_exact(&mut body[start..])
            .map_err(|_| HttpParseError::BadRequest("Truncated chunk payload"))?;
        let mut crlf = [0_u8; 2];
        reader
            .read_exact(&mut crlf)
            .map_err(|_| HttpParseError::BadRequest("Missing chunk terminator"))?;
        if crlf != *b"\r\n" {
            return Err(HttpParseError::BadRequest("Invalid chunk terminator"));
        }
    }
}

fn trim_crlf(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line)
}

fn verify_bearer_auth(header: Option<&str>, expected_token: &Zeroizing<String>) -> bool {
    let Some(header) = header else {
        return false;
    };
    let Some(provided) = header.strip_prefix("Bearer ") else {
        return false;
    };
    constant_time_eq(provided.as_bytes(), expected_token.as_bytes())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn generate_bearer_token() -> Zeroizing<String> {
    let first = uuid::Uuid::new_v4();
    let second = uuid::Uuid::new_v4();
    Zeroizing::new(format!("{}{}", first.simple(), second.simple()))
}

fn write_http_response(
    stream: &mut TcpStream,
    status_code: u16,
    reason: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> io::Result<()> {
    let mut header = format!(
        "HTTP/1.1 {status_code} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in extra_headers {
        header.push_str(name);
        header.push_str(": ");
        header.push_str(value);
        header.push_str("\r\n");
    }
    header.push_str("\r\n");
    stream.write_all(header.as_bytes())?;
    if !body.is_empty() {
        stream.write_all(body)?;
    }
    stream.flush()
}

fn is_valid_rpc_id(id: &Value) -> bool {
    matches!(id, Value::Number(value) if value.is_i64() || value.is_u64())
        || matches!(id, Value::String(value) if !value.is_empty() && value.len() <= 256)
}

fn json_rpc_result(id: &Value, result: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn json_rpc_error(id: &Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope() -> ManagedToolQueueScope {
        ManagedToolQueueScope {
            session_id: "session-1".into(),
            generation: 1,
            bridge_id: "bridge-1".into(),
        }
    }

    fn ocr_ad() -> ManagedToolAdvertisement {
        ManagedToolAdvertisement {
            canonical_name: "ocr.extract".into(),
            wire_name: "ocr_extract".into(),
            description: "Extract text from an image".into(),
            input_schema: json!({
                "type": "object",
                "required": ["path"],
                "properties": {
                    "path": { "type": "string" }
                }
            }),
            always_load: false,
        }
    }

    fn raw_http_request(
        addr: SocketAddr,
        method: &str,
        path: &str,
        auth_header: Option<&str>,
        body: &[u8],
    ) -> (u16, Vec<u8>) {
        let mut stream = TcpStream::connect(addr).expect("connect loopback");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        let mut req = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\n",
            body.len()
        );
        if let Some(auth) = auth_header {
            req.push_str("Authorization: ");
            req.push_str(auth);
            req.push_str("\r\n");
        }
        req.push_str("\r\n");
        stream.write_all(req.as_bytes()).expect("write headers");
        stream.write_all(body).expect("write body");
        stream.flush().expect("flush");

        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).expect("read response");
        let split = raw
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .expect("header terminator");
        let header_str = std::str::from_utf8(&raw[..split]).expect("utf8 headers");
        let status = header_str
            .lines()
            .next()
            .expect("status line")
            .split_whitespace()
            .nth(1)
            .expect("status code")
            .parse::<u16>()
            .expect("u16 status");
        (status, raw[split + 4..].to_vec())
    }

    #[test]
    fn http_auth_path_method_and_json_validation_fail_closed() {
        let queue = Arc::new(Mutex::new(Queue::with_advertisements(&[ocr_ad()])));
        let server = McpBridgeServer::start(queue).expect("start server");
        let auth = server.authorization();
        let addr = server.addr();

        // Missing / wrong token -> 401
        let (status, _) = raw_http_request(addr, "POST", "/mcp", None, b"{}");
        assert_eq!(status, 401);
        let (status, _) = raw_http_request(addr, "POST", "/mcp", Some("Bearer wrong-token"), b"{}");
        assert_eq!(status, 401);

        // Wrong path -> 404
        let (status, _) = raw_http_request(addr, "POST", "/other", Some(&auth), b"{}");
        assert_eq!(status, 404);

        // Non-POST -> 405
        let (status, _) = raw_http_request(addr, "GET", "/mcp", Some(&auth), b"");
        assert_eq!(status, 405);

        // Malformed JSON -> 400
        let (status, _) = raw_http_request(addr, "POST", "/mcp", Some(&auth), b"{not-json");
        assert_eq!(status, 400);

        // Oversized Content-Length -> 413
        let mut stream = TcpStream::connect(addr).expect("connect loopback");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        let oversized = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: {auth}\r\nContent-Length: {}\r\n\r\n",
            MAX_MANAGED_TOOL_MESSAGE_BYTES + 1
        );
        stream.write_all(oversized.as_bytes()).expect("write");
        stream.flush().expect("flush");
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).expect("read");
        assert!(
            std::str::from_utf8(&raw)
                .expect("utf8")
                .starts_with("HTTP/1.1 413 ")
        );

        // Chunked Transfer-Encoding works for valid payloads.
        let payload = br#"{"jsonrpc":"2.0","id":7,"method":"ping","params":{}}"#;
        let mut stream = TcpStream::connect(addr).expect("connect loopback");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        let chunked = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: {auth}\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
            payload.len(),
            std::str::from_utf8(payload).expect("utf8"),
        );
        stream.write_all(chunked.as_bytes()).expect("write chunked");
        stream.flush().expect("flush");
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).expect("read chunked");
        let split = raw
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .expect("header terminator");
        let resp: Value = serde_json::from_slice(&raw[split + 4..]).expect("json");
        assert_eq!(resp, json!({"jsonrpc": "2.0", "id": 7, "result": {}}));
    }

    #[test]
    fn unbound_handshake_serves_advertisements_and_fails_calls_closed() {
        let queue = Arc::new(Mutex::new(Queue::with_advertisements(&[ocr_ad()])));
        let server = McpBridgeServer::start(Arc::clone(&queue)).expect("start server");
        let auth = server.authorization();
        let addr = server.addr();

        // 1. server/discover
        let (status, body) = raw_http_request(
            addr,
            "POST",
            "/mcp",
            Some(&auth),
            br#"{"jsonrpc":"2.0","id":1,"method":"server/discover","params":{}}"#,
        );
        assert_eq!(status, 200);
        let resp: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(resp, json!({"jsonrpc": "2.0", "id": 1, "result": {}}));

        // 2. initialize echoes requested protocol version
        let (status, body) = raw_http_request(
            addr,
            "POST",
            "/mcp",
            Some(&auth),
            br#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#,
        );
        assert_eq!(status, 200);
        let resp: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(resp["result"]["protocolVersion"], "2025-11-25");
        assert_eq!(resp["result"]["serverInfo"]["name"], SERVER_NAME);

        // 3. notifications/initialized -> 202 Accepted
        let (status, body) = raw_http_request(
            addr,
            "POST",
            "/mcp",
            Some(&auth),
            br#"{"jsonrpc":"2.0","method":"notifications/initialized","params":{}}"#,
        );
        assert_eq!(status, 202);
        assert_eq!(body, Vec::<u8>::new());

        // 4. unbound tools/list serves bridged_tools advertisements immediately
        let (status, body) = raw_http_request(
            addr,
            "POST",
            "/mcp",
            Some(&auth),
            br#"{"jsonrpc":"2.0","id":3,"method":"tools/list","params":{}}"#,
        );
        assert_eq!(status, 200);
        let resp: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(resp["result"]["tools"][0]["name"], "ocr_extract");
        assert_eq!(
            resp["result"]["tools"][0]["description"],
            "Extract text from an image"
        );
        assert_eq!(
            resp["result"]["tools"][0]["inputSchema"]["required"],
            json!(["path"])
        );

        // 5. unbound tools/call fails closed immediately
        let (status, body) = raw_http_request(
            addr,
            "POST",
            "/mcp",
            Some(&auth),
            br#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"ocr_extract","arguments":{"path":"a.png"}}}"#,
        );
        assert_eq!(status, 200);
        let resp: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(resp["error"]["message"], "Host tool queue unavailable");
    }

    #[test]
    fn bound_tool_call_completes_two_phase_prepare_invoke_and_maps_dot_names() {
        let queue = Arc::new(Mutex::new(Queue::with_advertisements(&[ocr_ad()])));
        let server = McpBridgeServer::start(Arc::clone(&queue)).expect("start server");
        let auth = server.authorization();
        let addr = server.addr();

        assert!(queue.lock().expect("lock").bind(scope()));

        let client_thread = thread::spawn(move || {
            raw_http_request(
                addr,
                "POST",
                "/mcp",
                Some(&auth),
                br#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"ocr_extract","arguments":{"path":"receipt.png"}}}"#,
            )
        });

        // Wait for Prepare to arrive in the host queue.
        let prepare = loop {
            let drained = queue.lock().expect("lock").drain(&scope()).expect("bound");
            if let Some(req) = drained.into_iter().next() {
                break req;
            }
            thread::sleep(Duration::from_millis(5));
        };
        let ManagedToolOperation::Prepare {
            invocation_id,
            tool_name,
            arguments,
        } = prepare.operation
        else {
            panic!("expected Prepare");
        };
        assert_eq!(tool_name, "ocr.extract");
        assert_eq!(arguments, json!({ "path": "receipt.png" }));

        // Complete Prepare -> queues Invoke.
        queue
            .lock()
            .expect("lock")
            .complete(
                &scope(),
                ManagedToolResponse {
                    version: MANAGED_TOOL_BRIDGE_VERSION,
                    request_id: prepare.request_id.clone(),
                    outcome: ManagedToolOutcome::Prepared {
                        invocation_id: invocation_id.clone(),
                        preparation_sha256: "a".repeat(64),
                    },
                },
            )
            .expect("complete prepare");

        let invoke = queue
            .lock()
            .expect("lock")
            .drain(&scope())
            .expect("bound")
            .remove(0);
        assert_eq!(
            invoke.operation,
            ManagedToolOperation::Invoke {
                invocation_id,
                preparation_sha256: "a".repeat(64),
            }
        );

        // Complete Invoke -> wakes waiting HTTP handler.
        queue
            .lock()
            .expect("lock")
            .complete(
                &scope(),
                ManagedToolResponse {
                    version: MANAGED_TOOL_BRIDGE_VERSION,
                    request_id: invoke.request_id,
                    outcome: ManagedToolOutcome::Recorded {
                        result: json!({
                            "model_output": "TOTAL $12.34",
                            "is_error": false,
                        }),
                    },
                },
            )
            .expect("complete invoke");

        let (status, body) = client_thread.join().expect("join client");
        assert_eq!(status, 200);
        let resp: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(resp["id"], 10);
        assert_eq!(resp["result"]["isError"], false);
        assert_eq!(resp["result"]["content"][0]["text"], "TOTAL $12.34");
    }

    #[test]
    fn revoke_unblocks_pending_http_call_and_drop_closes_listener() {
        let queue = Arc::new(Mutex::new(Queue::with_advertisements(&[ocr_ad()])));
        let server = McpBridgeServer::start(Arc::clone(&queue)).expect("start server");
        let auth = server.authorization();
        let addr = server.addr();

        assert!(queue.lock().expect("lock").bind(scope()));

        let client_thread = thread::spawn(move || {
            raw_http_request(
                addr,
                "POST",
                "/mcp",
                Some(&auth),
                br#"{"jsonrpc":"2.0","id":20,"method":"tools/call","params":{"name":"ocr_extract","arguments":{"path":"receipt.png"}}}"#,
            )
        });

        // Wait until request is queued, then revoke.
        loop {
            let drained = queue.lock().expect("lock").drain(&scope()).expect("bound");
            if !drained.is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(queue.lock().expect("lock").revoke(&scope()));

        let (status, body) = client_thread.join().expect("join client");
        assert_eq!(status, 200);
        let resp: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(resp["error"]["message"], managed_tools_ended(false));

        // Dropping the server closes the loopback listener cleanly.
        drop(server);
        assert!(TcpStream::connect_timeout(&addr, Duration::from_millis(100)).is_err());
    }

    #[test]
    fn bound_tools_list_queries_live_catalog_and_maps_new_dot_names() {
        let queue = Arc::new(Mutex::new(Queue::with_advertisements(&[ocr_ad()])));
        let server = McpBridgeServer::start(Arc::clone(&queue)).expect("start server");
        let auth = server.authorization();
        let addr = server.addr();

        assert!(queue.lock().expect("lock").bind(scope()));

        let auth_clone = auth.clone();
        let client_thread = thread::spawn(move || {
            raw_http_request(
                addr,
                "POST",
                "/mcp",
                Some(&auth_clone),
                br#"{"jsonrpc":"2.0","id":30,"method":"tools/list","params":{}}"#,
            )
        });

        let catalog_req = loop {
            let drained = queue.lock().expect("lock").drain(&scope()).expect("bound");
            if let Some(req) = drained.into_iter().next() {
                break req;
            }
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(
            catalog_req.operation,
            ManagedToolOperation::Catalog {
                after: None,
                limit: 64
            }
        );

        queue
            .lock()
            .expect("lock")
            .complete(
                &scope(),
                ManagedToolResponse {
                    version: MANAGED_TOOL_BRIDGE_VERSION,
                    request_id: catalog_req.request_id,
                    outcome: ManagedToolOutcome::Catalog {
                        tools: vec![
                            json!({
                                "name": "ocr.extract",
                                "description": "Extract text",
                                "input_schema": {"type": "object", "properties": {}}
                            }),
                            json!({
                                "name": "docs.search",
                                "description": "Search docs",
                                "input_schema": {"type": "object", "properties": {}}
                            }),
                        ],
                        next: None,
                    },
                },
            )
            .expect("complete catalog");

        let (status, body) = client_thread.join().expect("join");
        assert_eq!(status, 200);
        let resp: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(resp["result"]["tools"][0]["name"], "ocr_extract");
        assert_eq!(resp["result"]["tools"][1]["name"], "docs_search");

        // Newly mapped wire name resolves back to canonical `docs.search` on tools/call.
        let client_call = thread::spawn(move || {
            raw_http_request(
                addr,
                "POST",
                "/mcp",
                Some(&auth),
                br#"{"jsonrpc":"2.0","id":31,"method":"tools/call","params":{"name":"docs_search"}}"#,
            )
        });
        let prepare = loop {
            let drained = queue.lock().expect("lock").drain(&scope()).expect("bound");
            if let Some(req) = drained.into_iter().next() {
                break req;
            }
            thread::sleep(Duration::from_millis(5));
        };
        assert!(matches!(
            prepare.operation,
            ManagedToolOperation::Prepare {
                ref tool_name,
                ref arguments,
                ..
            } if tool_name == "docs.search" && arguments == &json!({})
        ));
        assert!(queue.lock().expect("lock").revoke(&scope()));
        let _ = client_call.join().expect("join call");
    }

    #[test]
    fn a_tool_refusal_reaches_the_agent_as_an_error_result_with_its_text() {
        let queue = Arc::new(Mutex::new(Queue::with_advertisements(&[ocr_ad()])));
        let server = McpBridgeServer::start(Arc::clone(&queue)).expect("start server");
        let auth = server.authorization();
        let addr = server.addr();
        assert!(queue.lock().expect("lock").bind(scope()));
        let client_thread = thread::spawn(move || {
            raw_http_request(
                addr,
                "POST",
                "/mcp",
                Some(&auth),
                br#"{"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"name":"ocr_extract","arguments":{}}}"#,
            )
        });
        let prepare = loop {
            let drained = queue.lock().expect("lock").drain(&scope()).expect("bound");
            if let Some(req) = drained.into_iter().next() {
                break req;
            }
            thread::sleep(Duration::from_millis(5));
        };
        queue
            .lock()
            .expect("lock")
            .complete(
                &scope(),
                ManagedToolResponse {
                    version: MANAGED_TOOL_BRIDGE_VERSION,
                    request_id: prepare.request_id,
                    outcome: ManagedToolOutcome::Failed {
                        message: "path is required".into(),
                    },
                },
            )
            .expect("complete refusal");
        // Nothing further is queued: the refusal ends the call.
        let queued = queue.lock().expect("lock").drain(&scope()).expect("bound");
        assert_eq!(queued.len(), 0);
        let (status, body) = client_thread.join().expect("join client");
        assert_eq!(status, 200);
        let resp: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(resp["id"], 12);
        assert_eq!(resp["result"]["isError"], true);
        assert_eq!(resp["result"]["content"][0]["text"], "path is required");
    }

    const QUESTION_CALL: &[u8] = br#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"question","arguments":{"questions":[{"question":"Which?"}]}}}"#;

    fn question_ad() -> ManagedToolAdvertisement {
        ManagedToolAdvertisement {
            canonical_name: "question".into(),
            wire_name: "question".into(),
            description: "Ask the user".into(),
            input_schema: json!({ "type": "object" }),
            always_load: false,
        }
    }

    /// The next request the host gets.
    fn next_request(queue: &Mutex<Queue>) -> ManagedToolRequest {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let mut drained = queue.lock().expect("lock").drain(&scope()).expect("bound");
            if !drained.is_empty() {
                assert_eq!(drained.len(), 1);
                return drained.remove(0);
            }
            assert!(Instant::now() < deadline, "no request arrived");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn reply(queue: &Mutex<Queue>, request_id: &str, outcome: ManagedToolOutcome) {
        let response = ManagedToolResponse {
            version: MANAGED_TOOL_BRIDGE_VERSION,
            request_id: request_id.into(),
            outcome,
        };
        let mut queue = queue.lock().expect("lock");
        queue.complete(&scope(), response).expect("complete");
    }

    /// Reply to the preparation of the next call. Returns its invocation ID.
    fn prepare_next(queue: &Mutex<Queue>) -> String {
        let request = next_request(queue);
        let ManagedToolOperation::Prepare { invocation_id, .. } = request.operation else {
            panic!("expected Prepare");
        };
        reply(
            queue,
            &request.request_id,
            ManagedToolOutcome::Prepared {
                invocation_id: invocation_id.clone(),
                preparation_sha256: "a".repeat(64),
            },
        );
        invocation_id
    }

    fn assert_cancels(queue: &Mutex<Queue>, invocation_id: &str) {
        let cancel = next_request(queue);
        assert_eq!(
            cancel.operation,
            ManagedToolOperation::Cancel {
                invocation_id: invocation_id.into()
            }
        );
        reply(
            queue,
            &cancel.request_id,
            ManagedToolOutcome::CancelRequested,
        );
    }

    /// Send a request and leave the connection open without reading a response.
    fn send_only(addr: SocketAddr, auth: &str, body: &[u8]) -> TcpStream {
        let mut stream = TcpStream::connect(addr).expect("connect loopback");
        let head = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: {auth}\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes()).expect("write headers");
        stream.write_all(body).expect("write body");
        stream
    }

    #[test]
    fn a_question_answered_after_the_time_limit_of_calls_still_reaches_the_agent() {
        let limit = Duration::from_millis(100);
        let mut queue = Queue::with_advertisements(&[ocr_ad(), question_ad()]);
        queue.call_limit = CallLimit(limit);
        assert!(queue.bind(scope()));
        let queue = Arc::new(Mutex::new(queue));
        let server = McpBridgeServer::start(Arc::clone(&queue)).expect("start server");
        let auth = server.authorization();
        let addr = server.addr();

        let client = thread::spawn({
            let auth = auth.clone();
            move || raw_http_request(addr, "POST", "/mcp", Some(&auth), QUESTION_CALL)
        });
        prepare_next(&queue);
        let invoke = next_request(&queue);

        // Another call, made after the question, runs out of time while the question waits.
        let (_, body) = raw_http_request(
            addr,
            "POST",
            "/mcp",
            Some(&auth),
            br#"{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"ocr_extract","arguments":{}}}"#,
        );
        let response: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(
            response["error"]["message"],
            "Host tool invocation timed out"
        );
        thread::sleep(CLIENT_CHECK_INTERVAL * 2);
        assert!(!client.is_finished());

        reply(
            &queue,
            &invoke.request_id,
            ManagedToolOutcome::Recorded {
                result: json!({ "model_output": "Blue", "is_error": false }),
            },
        );
        let (_, body) = client.join().expect("join client");
        let response: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(response["result"]["content"][0]["text"], "Blue");
    }

    #[test]
    fn a_question_is_cancelled_at_the_host_when_its_call_ends() {
        let queue = Arc::new(Mutex::new(Queue::with_advertisements(&[question_ad()])));
        let server = McpBridgeServer::start(Arc::clone(&queue)).expect("start server");
        let auth = server.authorization();
        assert!(queue.lock().expect("lock").bind(scope()));
        let ask = || send_only(server.addr(), &auth, QUESTION_CALL);

        // The client leaves while the user sees the form.
        let client = ask();
        let invocation_id = prepare_next(&queue);
        let invoke = next_request(&queue);
        drop(client);
        assert_cancels(&queue, &invocation_id);
        reply(&queue, &invoke.request_id, ManagedToolOutcome::Rejected);

        // The client cancels the request, but keeps the connection.
        let mut client = ask();
        let invocation_id = prepare_next(&queue);
        let invoke = next_request(&queue);
        let (status, _) = raw_http_request(
            server.addr(),
            "POST",
            "/mcp",
            Some(&auth),
            br#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":10}}"#,
        );
        assert_eq!(status, 202);
        assert_cancels(&queue, &invocation_id);
        reply(&queue, &invoke.request_id, ManagedToolOutcome::Rejected);
        let mut response = String::new();
        client.read_to_string(&mut response).expect("response");
        assert!(response.contains("The call was cancelled"), "{response}");

        // The turn ends before the host has prepared the question: the user never sees it.
        let mut client = ask();
        let prepare = next_request(&queue);
        server.end_questions();
        let mut response = String::new();
        client.read_to_string(&mut response).expect("response");
        assert!(response.contains("The turn ended"), "{response}");
        let ManagedToolOperation::Prepare { invocation_id, .. } = prepare.operation else {
            panic!("expected Prepare");
        };
        reply(
            &queue,
            &prepare.request_id,
            ManagedToolOutcome::Prepared {
                invocation_id: invocation_id.clone(),
                preparation_sha256: "a".repeat(64),
            },
        );
        assert_cancels(&queue, &invocation_id);
        assert_eq!(queue.lock().expect("lock").pending.len(), 0);
    }

    #[test]
    fn questions_can_be_cancelled_when_the_queue_is_full() {
        let mut queue = Queue::with_advertisements(&[question_ad()]);
        assert!(queue.bind(scope()));
        let params = json!({ "name": "question", "arguments": {} });
        for id in 0..MAX_PENDING_REQUESTS {
            let action = queue.enqueue_tools_call(json!(id), &params);
            assert!(matches!(action, EnqueueAction::Wait { timeout: None, .. }));
        }
        assert!(matches!(
            queue.enqueue_tools_call(json!("one more"), &params),
            EnqueueAction::Immediate(_)
        ));
        let queue = Mutex::new(queue);
        let drain = || queue.lock().expect("lock").drain(&scope()).expect("bound");
        for request in drain() {
            let ManagedToolOperation::Prepare { invocation_id, .. } = request.operation else {
                panic!("expected Prepare");
            };
            reply(
                &queue,
                &request.request_id,
                ManagedToolOutcome::Prepared {
                    invocation_id,
                    preparation_sha256: "a".repeat(64),
                },
            );
        }
        let invoked = drain();
        assert_eq!(invoked.len(), MAX_PENDING_REQUESTS);
        queue.lock().expect("lock").end_questions();
        // The host never gets more than it has places for.
        for _ in &invoked {
            let cancels = drain();
            assert_eq!(cancels.len(), 1);
            assert_eq!(drain(), []);
            reply(
                &queue,
                &cancels[0].request_id,
                ManagedToolOutcome::CancelRequested,
            );
        }
        for request in &invoked {
            reply(&queue, &request.request_id, ManagedToolOutcome::Rejected);
        }
        assert_eq!(queue.lock().expect("lock").pending.len(), 0);
    }

    #[test]
    fn a_malformed_host_answer_fails_its_own_call_and_no_other() {
        let mut queue = Queue::with_advertisements(&[ocr_ad()]);
        assert!(queue.bind(scope()));
        let params = json!({ "name": "ocr_extract", "arguments": { "path": "a.png" } });
        let waiters: Vec<_> = (0..3)
            .map(|id| match queue.enqueue_tools_call(json!(id), &params) {
                EnqueueAction::Wait { waiter, .. } => waiter,
                EnqueueAction::Immediate(answer) => panic!("not queued: {answer}"),
            })
            .collect();
        let answers = || -> Vec<_> {
            let answer = |waiter: &Arc<Waiter>| waiter.response.lock().unwrap().clone();
            waiters.iter().map(answer).collect()
        };
        let queue = Mutex::new(queue);
        let drain = || queue.lock().unwrap().drain(&scope()).expect("still bound");

        // The first preparation is malformed.
        for (request, digest) in
            drain()
                .into_iter()
                .zip(["short", &"a".repeat(64), &"b".repeat(64)])
        {
            let ManagedToolOperation::Prepare { invocation_id, .. } = request.operation else {
                panic!("expected Prepare");
            };
            let preparation_sha256 = digest.into();
            let prepared = ManagedToolOutcome::Prepared {
                invocation_id,
                preparation_sha256,
            };
            reply(&queue, &request.request_id, prepared);
        }
        let [failed, None, None] = &answers()[..] else {
            panic!("only the first call is answered: {:?}", answers());
        };
        let message = |answer: &Option<Value>| answer.as_ref().unwrap()["error"]["message"].clone();
        assert_eq!(message(failed), "Invalid host tool preparation");

        // So is the result of the second.
        let invokes = drain();
        assert_eq!(invokes.len(), 2);
        let results = [
            json!({ "model_output": "text" }),
            json!({ "model_output": "text", "is_error": false }),
        ];
        for (request, result) in invokes.iter().zip(results) {
            let recorded = ManagedToolOutcome::Recorded { result };
            reply(&queue, &request.request_id, recorded);
        }
        let answers = answers();
        assert_eq!(message(&answers[1]), "Malformed host tool result");
        let third = answers[2].as_ref().unwrap();
        assert_eq!(third["id"], 2);
        assert_eq!(third["result"]["content"][0]["text"], "text");
        assert!(queue.lock().unwrap().pending.is_empty());
    }

    #[test]
    fn denial_and_stale_scope_never_queue_invoke() {
        let queue = Arc::new(Mutex::new(Queue::with_advertisements(&[ocr_ad()])));
        let server = McpBridgeServer::start(Arc::clone(&queue)).expect("start server");
        let auth = server.authorization();
        let addr = server.addr();

        assert!(queue.lock().expect("lock").bind(scope()));
        let client_thread = thread::spawn(move || {
            raw_http_request(
                addr,
                "POST",
                "/mcp",
                Some(&auth),
                br#"{"jsonrpc":"2.0","id":40,"method":"tools/call","params":{"name":"ocr_extract","arguments":{"path":"secret.png"}}}"#,
            )
        });
        let prepare = loop {
            let drained = queue.lock().expect("lock").drain(&scope()).expect("bound");
            if let Some(req) = drained.into_iter().next() {
                break req;
            }
            thread::sleep(Duration::from_millis(5));
        };

        // Stale scope and forged request_id are rejected without resolving the waiter.
        let mut stale = scope();
        stale.generation += 1;
        assert!(queue.lock().expect("lock").drain(&stale).is_none());
        assert!(
            queue
                .lock()
                .expect("lock")
                .complete(
                    &stale,
                    ManagedToolResponse {
                        version: MANAGED_TOOL_BRIDGE_VERSION,
                        request_id: prepare.request_id.clone(),
                        outcome: ManagedToolOutcome::Denied,
                    }
                )
                .is_err()
        );
        assert!(
            queue
                .lock()
                .expect("lock")
                .complete(
                    &scope(),
                    ManagedToolResponse {
                        version: MANAGED_TOOL_BRIDGE_VERSION,
                        request_id: "forged".into(),
                        outcome: ManagedToolOutcome::Denied,
                    }
                )
                .is_err()
        );

        // Exact denial resolves the waiter with an error and queues no Invoke.
        queue
            .lock()
            .expect("lock")
            .complete(
                &scope(),
                ManagedToolResponse {
                    version: MANAGED_TOOL_BRIDGE_VERSION,
                    request_id: prepare.request_id,
                    outcome: ManagedToolOutcome::Denied,
                },
            )
            .expect("complete denied");
        assert_eq!(
            queue.lock().expect("lock").drain(&scope()).expect("bound"),
            Vec::new()
        );

        let (status, body) = client_thread.join().expect("join");
        assert_eq!(status, 200);
        let resp: Value = serde_json::from_slice(&body).expect("json");
        assert!(
            resp["error"]["message"]
                .as_str()
                .expect("error message")
                .contains("Nothing was started")
        );
    }

    #[test]
    fn always_load_hint_is_emitted_in_unbound_and_bound_tools_list() {
        let mut feedback = ocr_ad();
        feedback.canonical_name = "feedback.report".into();
        feedback.wire_name = "feedback_report".into();
        feedback.always_load = true;
        let queue = Arc::new(Mutex::new(Queue::with_advertisements(&[
            feedback,
            ocr_ad(),
        ])));
        let server = McpBridgeServer::start(Arc::clone(&queue)).expect("start server");
        let auth = server.authorization();
        let addr = server.addr();

        // Pre-bind tools/list includes _meta: {"anthropic/alwaysLoad": true} only on always_load tools.
        let (status, body) = raw_http_request(
            addr,
            "POST",
            "/mcp",
            Some(&auth),
            br#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
        );
        assert_eq!(status, 200);
        let unbound: Value = serde_json::from_slice(&body).expect("json");
        let tools = unbound["result"]["tools"].as_array().unwrap();
        assert_eq!(tools[0]["name"], "feedback_report");
        assert_eq!(tools[0]["_meta"]["anthropic/alwaysLoad"], json!(true));
        assert_eq!(tools[1]["name"], "ocr_extract");
        assert!(tools[1].get("_meta").is_none());

        // Bound Catalog tools/list preserves _meta: {"anthropic/alwaysLoad": true}.
        assert!(queue.lock().expect("lock").bind(scope()));
        let auth_clone = auth;
        let client_thread = thread::spawn(move || {
            raw_http_request(
                addr,
                "POST",
                "/mcp",
                Some(&auth_clone),
                br#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
            )
        });
        let req = next_request(&queue);
        queue
            .lock()
            .expect("lock")
            .complete(
                &scope(),
                ManagedToolResponse {
                    version: MANAGED_TOOL_BRIDGE_VERSION,
                    request_id: req.request_id,
                    outcome: ManagedToolOutcome::Catalog {
                        tools: vec![
                            json!({
                                "name": "feedback.report",
                                "description": "Report friction",
                                "input_schema": {"type": "object"},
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
            .unwrap();
        let (status, body) = client_thread.join().expect("join");
        assert_eq!(status, 200);
        let bound: Value = serde_json::from_slice(&body).expect("json");
        let tools = bound["result"]["tools"].as_array().unwrap();
        assert_eq!(tools[0]["name"], "feedback_report");
        assert_eq!(tools[0]["_meta"]["anthropic/alwaysLoad"], json!(true));
        assert_eq!(tools[1]["name"], "ocr_extract");
        assert!(tools[1].get("_meta").is_none());
    }
}

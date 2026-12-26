//! An in-memory [`InboxSource`] that records every decision routed to it.

use std::collections::BTreeMap;
use std::sync::Mutex;

use async_trait::async_trait;
use bcode_session_models::{
    ExecutionInteractionRoute, PendingToolExchangeSummary, PermissionSummary, SessionId,
    ToolExchangeRequest, ToolExchangeResponsePolicy,
};
use bcode_workflow_plugin_models::ui::{RunSnapshot, RunSummary, SignalTarget};
use bcode_workflow_plugin_models::workflow::{RunId, SignalDelivery};
use serde_json::{Value, json};

use crate::source::{InboxSource, SessionInfo};

/// A decision the fake received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    Permission {
        permission_id: String,
        approved: bool,
        remember: bool,
    },
    Signal {
        target: SignalTarget,
        value: Value,
    },
}

#[derive(Default)]
pub struct FakeSource {
    pub permissions: Vec<PermissionSummary>,
    pub questions: Vec<PendingToolExchangeSummary>,
    pub runs: Option<Vec<RunSnapshot>>,
    pub sessions: BTreeMap<SessionId, SessionInfo>,
    pub unreachable: bool,
    pub permission_resolves: bool,
    pub delivery: Option<SignalDelivery>,
    pub calls: Mutex<Vec<Call>>,
}

impl FakeSource {
    pub fn new() -> Self {
        Self {
            runs: Some(Vec::new()),
            permission_resolves: true,
            ..Self::default()
        }
    }

    pub fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    pub fn add_session(&mut self, id: SessionId, parent: Option<SessionId>, title: &str) {
        self.sessions.insert(
            id,
            SessionInfo {
                parent_id: parent,
                title: Some(title.to_owned()),
            },
        );
    }
}

#[async_trait]
impl InboxSource for FakeSource {
    async fn permissions(&self) -> Result<Vec<PermissionSummary>, String> {
        if self.unreachable {
            return Err("connection refused".into());
        }
        Ok(self.permissions.clone())
    }

    async fn questions(&self) -> Result<Vec<PendingToolExchangeSummary>, String> {
        Ok(self.questions.clone())
    }

    async fn active_runs(&self) -> Result<Vec<RunSummary>, String> {
        self.runs
            .as_ref()
            .map(|runs| runs.iter().map(|run| run.summary.clone()).collect())
            .ok_or_else(|| "unknown plugin bcode.workflow".to_owned())
    }

    async fn inspect_run(&self, run: &RunId) -> Result<RunSnapshot, String> {
        self.runs
            .iter()
            .flatten()
            .find(|snapshot| &snapshot.summary.run_id == run)
            .cloned()
            .ok_or_else(|| "not_found".to_owned())
    }

    async fn session(&self, session_id: SessionId) -> Result<SessionInfo, String> {
        self.sessions
            .get(&session_id)
            .cloned()
            .ok_or_else(|| "no such session".to_owned())
    }

    async fn resolve_permission(
        &self,
        permission_id: &str,
        approved: bool,
        remember: bool,
    ) -> Result<bool, String> {
        self.calls.lock().unwrap().push(Call::Permission {
            permission_id: permission_id.to_owned(),
            approved,
            remember,
        });
        Ok(self.permission_resolves)
    }

    async fn signal(&self, target: SignalTarget, value: Value) -> Result<SignalDelivery, String> {
        self.calls
            .lock()
            .unwrap()
            .push(Call::Signal { target, value });
        Ok(self.delivery.unwrap_or(SignalDelivery::Delivered))
    }
}

pub fn permission(
    id: &str,
    session: SessionId,
    tool: &str,
    arguments: &Value,
) -> PermissionSummary {
    PermissionSummary {
        native_request: None,
        permission_id: id.to_owned(),
        interaction_route: None,
        session_id: session,
        tool_call_id: format!("call-{id}"),
        tool_name: tool.to_owned(),
        arguments_json: arguments.to_string(),
        batch: None,
        agent_id: "build".to_owned(),
        policy_source: None,
        policy_reason: None,
        can_remember_policy: true,
        resources: Vec::new(),
        remember_options: Vec::new(),
        owner: None,
    }
}

pub fn routed(mut permission: PermissionSummary, destination: SessionId) -> PermissionSummary {
    permission.interaction_route = Some(ExecutionInteractionRoute {
        version: 1,
        destination_session_id: destination,
    });
    permission
}

pub fn question(id: &str, session: SessionId, payload: Value) -> PendingToolExchangeSummary {
    PendingToolExchangeSummary {
        native_request: None,
        interaction_route: None,
        session_id: session,
        request: ToolExchangeRequest {
            invocation_id: format!("invocation-{id}"),
            exchange_id: id.to_owned(),
            producer_id: "bcode.question".to_owned(),
            schema: "bcode.question.ask".to_owned(),
            schema_version: 1,
            payload,
            response_policy: ToolExchangeResponsePolicy::Required,
        },
        background: false,
    }
}

/// A gate fixture: `(task, signal, key, kind, prompt, schema)`.
pub type GateFixture<'a> = (
    u64,
    &'a str,
    &'a str,
    &'a str,
    Option<&'a str>,
    Option<Value>,
);

/// An active run started by `session`, created at `created_at`, whose agent step `build` runs in
/// `step_session`, with `gates` as `(task, signal, key, kind, prompt, schema)`.
pub fn run(
    id: &str,
    session: Option<SessionId>,
    created_at: u64,
    step_session: Option<SessionId>,
    gates: &[GateFixture<'_>],
) -> RunSnapshot {
    let tasks = [json!({
        "record": {
            "run_id": id,
            "id": 2,
            "kind": "agent",
            "version": 1,
            "step_key": "build",
            "input": null,
            "state": { "status": "running", "checkpoint": null },
            "created_at": created_at,
            "revision": 1,
        },
        "child_session": step_session.map(|session| session.to_string()),
    })];
    let gates: Vec<Value> = gates
        .iter()
        .map(|(task, signal, key, kind, prompt, schema)| {
            json!({
                "task": task,
                "step_key": "review",
                "key": { "signal": signal, "key": key },
                "kind": kind,
                "prompt": prompt,
                "schema": schema,
            })
        })
        .collect();
    serde_json::from_value(json!({
        "summary": {
            "run_id": id,
            "definition": { "name": "deploy", "hash": "abc" },
            "status": "active",
            "created_at": created_at,
            "open_gates": gates.len(),
            "session": session.map(|session| session.to_string()),
        },
        "graph": { "run_id": id, "seq": 1, "nodes": [], "edges": [], "clusters": [] },
        "tree": { "run_id": id, "seq": 1 },
        "tasks": tasks,
        "gates": gates,
    }))
    .expect("run snapshot fixture")
}

//! Aggregation: build the inbox from the daemon's pending permissions, pending tool exchanges
//! and open workflow gates, relate items to the viewing session, and order them.
//!
//! Reads are bounded: at most [`MAX_INSPECTED_RUNS`] workflow runs are inspected and at most
//! [`MAX_SESSION_LOOKUPS`] session summaries are read per collection. Anything left out is
//! reported as a diagnostic; no pending item is ever hidden, it only loses context.

use std::collections::BTreeMap;

use bcode_inbox_plugin_models::{
    AttentionAction, AttentionGroup, AttentionItem, AttentionKind, AttentionRelation,
    AttentionSource, GateKind, INBOX_CONTRACT_VERSION, InboxSnapshot, WorkflowContext,
    gate_item_id, permission_item_id, question_item_id,
};
use bcode_session_models::{
    PendingToolExchangeSummary, PermissionOwner, PermissionSummary, SessionId,
};
use bcode_workflow_plugin_models::ui::{
    Gate, GateKind as WorkflowGateKind, RunSnapshot, RunSummary,
};
use serde_json::Value;

use crate::error::InboxError;
use crate::source::{InboxSource, SessionInfo};

/// Most workflow runs one collection inspects.
pub const MAX_INSPECTED_RUNS: usize = 32;

/// Most session summaries one collection reads.
pub const MAX_SESSION_LOOKUPS: usize = 64;

/// Most parents walked when deciding whether a session descends from the viewer.
pub const MAX_ANCESTOR_DEPTH: usize = 8;

/// Longest one-line summary, in characters. A content preview limit; renderers clip to cells.
pub const MAX_SUMMARY_CHARS: usize = 160;

/// Argument fields that best describe a tool call, in preference order.
const SALIENT_ARGUMENTS: [&str; 9] = [
    "command",
    "cmd",
    "path",
    "file_path",
    "url",
    "pattern",
    "query",
    "name",
    "description",
];

/// Question payload fields that carry the question text, in preference order.
const QUESTION_TEXT_FIELDS: [&str; 6] =
    ["question", "title", "prompt", "message", "header", "text"];

/// Where a session appears in a workflow run.
#[derive(Debug, Clone)]
struct RunLink {
    run: usize,
    task_id: u64,
    step_key: Option<String>,
}

/// Bounded, cached session lookups.
struct Sessions<'a> {
    source: &'a dyn InboxSource,
    cache: BTreeMap<SessionId, Option<SessionInfo>>,
    exhausted: bool,
}

impl<'a> Sessions<'a> {
    fn new(source: &'a dyn InboxSource) -> Self {
        Self {
            source,
            cache: BTreeMap::new(),
            exhausted: false,
        }
    }

    async fn info(&mut self, session_id: SessionId) -> Option<SessionInfo> {
        if let Some(known) = self.cache.get(&session_id) {
            return known.clone();
        }
        if self.cache.len() >= MAX_SESSION_LOOKUPS {
            self.exhausted = true;
            return None;
        }
        let info = self.source.session(session_id).await.ok();
        self.cache.insert(session_id, info.clone());
        info
    }

    /// Whether `session` is a strict descendant of `ancestor`, within the depth bound.
    async fn descends_from(&mut self, session: SessionId, ancestor: SessionId) -> bool {
        let mut current = session;
        for _ in 0..MAX_ANCESTOR_DEPTH {
            let Some(parent) = self.info(current).await.and_then(|info| info.parent_id) else {
                return false;
            };
            if parent == ancestor {
                return true;
            }
            current = parent;
        }
        false
    }

    /// Whether `session` is `viewer` or descends from it.
    async fn is_or_descends(&mut self, session: SessionId, viewer: SessionId) -> bool {
        session == viewer || self.descends_from(session, viewer).await
    }
}

/// Read everything pending in the daemon and build the inbox, relating items to `viewer`.
///
/// # Errors
///
/// * [`InboxError`] when pending permissions or tool exchanges cannot be read (the daemon is
///   unreachable). Workflow failures are diagnostics: gates are then missing, never invented.
pub async fn collect(
    source: &dyn InboxSource,
    viewer: Option<SessionId>,
) -> Result<InboxSnapshot, InboxError> {
    let permissions = source
        .permissions()
        .await
        .map_err(InboxError::unavailable)?;
    let questions = source.questions().await.map_err(InboxError::unavailable)?;
    let mut diagnostics = Vec::new();
    let runs = inspect_runs(
        source,
        !(permissions.is_empty() && questions.is_empty()),
        &mut diagnostics,
    )
    .await;
    let links = run_links(&runs);
    let mut sessions = Sessions::new(source);
    let mut items = Vec::with_capacity(permissions.len() + questions.len());
    for permission in &permissions {
        let link = links.get(&permission.session_id);
        let route = permission
            .interaction_route
            .as_ref()
            .filter(|route| route.version == 1)
            .map(|route| route.destination_session_id);
        let workflow = link.map(|link| workflow_context(&runs[link.run], Some(link)));
        let run = link.map(|link| &runs[link.run].summary);
        let relation = relate(
            &mut sessions,
            viewer,
            Some(permission.session_id),
            route,
            run,
        )
        .await;
        items.push(permission_item(permission, workflow, relation));
    }
    for question in &questions {
        let link = links.get(&question.session_id);
        let route = question
            .interaction_route
            .as_ref()
            .filter(|route| route.version == 1)
            .map(|route| route.destination_session_id);
        let workflow = link.map(|link| workflow_context(&runs[link.run], Some(link)));
        let run = link.map(|link| &runs[link.run].summary);
        let relation = relate(&mut sessions, viewer, Some(question.session_id), route, run).await;
        items.push(question_item(question, workflow, relation));
    }
    for snapshot in &runs {
        let run_session = run_session(&snapshot.summary);
        for gate in &snapshot.gates {
            let relation = relate(&mut sessions, viewer, None, None, Some(&snapshot.summary)).await;
            items.push(gate_item(snapshot, gate, run_session, relation));
        }
    }
    for item in &mut items {
        if let Some(session_id) = item.session_id {
            item.session_name = sessions.info(session_id).await.and_then(|info| info.title);
        }
    }
    if sessions.exhausted {
        diagnostics.push(format!(
            "more than {MAX_SESSION_LOOKUPS} sessions are involved; some session names and \
             relations are missing"
        ));
    }
    order(&mut items);
    Ok(InboxSnapshot {
        version: INBOX_CONTRACT_VERSION,
        viewer_session_id: viewer,
        items,
        diagnostics,
    })
}

/// Sort into inbox order: related items first; within a group, items whose source records a
/// time oldest first, then items without one in the order their source listed them.
fn order(items: &mut [AttentionItem]) {
    items.sort_by_key(|item| (item.group, item.since_ms.is_none(), item.since_ms));
}

/// Inspect active runs: those with open gates first, then (only when permissions or questions
/// are pending and may belong to an agent step) the rest, up to [`MAX_INSPECTED_RUNS`].
async fn inspect_runs(
    source: &dyn InboxSource,
    want_all: bool,
    diagnostics: &mut Vec<String>,
) -> Vec<RunSnapshot> {
    let mut runs = match source.active_runs().await {
        Ok(runs) => runs,
        Err(error) => {
            diagnostics.push(format!(
                "workflow gates could not be read ({error}); workflow items may be missing"
            ));
            return Vec::new();
        }
    };
    if !want_all {
        runs.retain(|run| run.open_gates > 0);
    }
    // Stable: runs with open gates first, each part keeping the service's order.
    runs.sort_by_key(|run| run.open_gates == 0);
    if runs.len() > MAX_INSPECTED_RUNS {
        let skipped_gates: u32 = runs[MAX_INSPECTED_RUNS..]
            .iter()
            .map(|run| run.open_gates)
            .sum();
        diagnostics.push(format!(
            "{} active workflow runs; only {MAX_INSPECTED_RUNS} were inspected{}",
            runs.len(),
            if skipped_gates > 0 {
                format!(" ({skipped_gates} open gates not listed; see `bcode workflows`)")
            } else {
                String::new()
            }
        ));
        runs.truncate(MAX_INSPECTED_RUNS);
    }
    let mut snapshots = Vec::with_capacity(runs.len());
    for run in runs {
        match source.inspect_run(&run.run_id).await {
            Ok(snapshot) => snapshots.push(snapshot),
            Err(error) => diagnostics.push(format!(
                "workflow run {} could not be read ({error}); its gates may be missing",
                run.run_id
            )),
        }
    }
    snapshots
}

/// Agent-step sessions of the inspected runs.
fn run_links(runs: &[RunSnapshot]) -> BTreeMap<SessionId, RunLink> {
    let mut links = BTreeMap::new();
    for (index, snapshot) in runs.iter().enumerate() {
        for task in &snapshot.tasks {
            let Some(session) = task
                .child_session
                .as_deref()
                .and_then(|session| session.parse::<SessionId>().ok())
            else {
                continue;
            };
            links.entry(session).or_insert_with(|| RunLink {
                run: index,
                task_id: task.record.id.get(),
                step_key: task.record.step_key.as_ref().map(ToString::to_string),
            });
        }
    }
    links
}

fn run_session(run: &RunSummary) -> Option<SessionId> {
    run.session
        .as_deref()
        .and_then(|session| session.parse().ok())
}

fn workflow_context(snapshot: &RunSnapshot, link: Option<&RunLink>) -> WorkflowContext {
    WorkflowContext {
        run_id: snapshot.summary.run_id.to_string(),
        definition: Some(snapshot.summary.definition.name.clone()),
        task_id: link.map(|link| link.task_id),
        step_key: link.and_then(|link| link.step_key.clone()),
        run_session_id: run_session(&snapshot.summary),
    }
}

async fn relate(
    sessions: &mut Sessions<'_>,
    viewer: Option<SessionId>,
    session: Option<SessionId>,
    route: Option<SessionId>,
    run: Option<&RunSummary>,
) -> Option<AttentionRelation> {
    let viewer = viewer?;
    if session == Some(viewer) {
        return Some(AttentionRelation::CurrentSession);
    }
    if route == Some(viewer) {
        return Some(AttentionRelation::RoutedToCurrentSession);
    }
    if let Some(session) = session
        && sessions.descends_from(session, viewer).await
    {
        return Some(AttentionRelation::ChildSession);
    }
    if let Some(run_session) = run.and_then(run_session)
        && sessions.is_or_descends(run_session, viewer).await
    {
        return Some(AttentionRelation::CurrentSessionWorkflow);
    }
    None
}

const fn group(relation: Option<AttentionRelation>) -> AttentionGroup {
    if relation.is_some() {
        AttentionGroup::Mine
    } else {
        AttentionGroup::Other
    }
}

fn permission_item(
    permission: &PermissionSummary,
    workflow: Option<WorkflowContext>,
    relation: Option<AttentionRelation>,
) -> AttentionItem {
    let arguments = serde_json::from_str::<Value>(&permission.arguments_json).ok();
    let brief = match &permission.owner {
        Some(PermissionOwner::Page { .. }) => {
            let hosts = bcode_session_models::url_hosts(&permission.resources);
            if hosts.is_empty() {
                "page resources".to_owned()
            } else {
                format!("page resources from {}", hosts.join(", "))
            }
        }
        None => arguments
            .as_ref()
            .map_or_else(|| one_line(&permission.arguments_json), argument_brief),
    };
    let summary = clip(&if brief.is_empty() {
        permission.tool_name.clone()
    } else {
        format!("{}: {brief}", permission.tool_name)
    });
    let mut detail = vec![
        format!("Tool: {}", permission.tool_name),
        format!("Agent: {}", permission.agent_id),
    ];
    if let Some(source) = &permission.policy_source {
        detail.push(format!("Policy: {source}"));
    }
    if let Some(reason) = &permission.policy_reason {
        detail.push(format!("Reason: {reason}"));
    }
    if !permission.resources.is_empty() {
        detail.push(format!("Resources: {}", permission.resources.join(", ")));
    }
    if let Some(batch) = &permission.batch {
        detail.push(format!(
            "Batch: call {} of {} ({})",
            batch.call_index + 1,
            batch.call_count,
            batch.batch_id
        ));
    }
    detail.push(format!(
        "Remember: {}",
        if permission.can_remember_policy {
            "available"
        } else {
            "not offered by this request's policy"
        }
    ));
    detail.push("Arguments:".to_owned());
    detail.push(arguments.as_ref().map_or_else(
        || permission.arguments_json.clone(),
        |value| serde_json::to_string_pretty(value).unwrap_or_default(),
    ));
    let mut actions = vec![AttentionAction::Approve];
    if permission.can_remember_policy {
        actions.push(AttentionAction::ApproveAndRemember);
    }
    actions.extend([AttentionAction::Deny, AttentionAction::OpenSession]);
    if workflow.is_some() {
        actions.push(AttentionAction::OpenRun);
    }
    AttentionItem {
        id: permission_item_id(&permission.permission_id),
        kind: AttentionKind::Permission,
        group: group(relation),
        relation,
        session_id: Some(permission.session_id),
        session_name: None,
        workflow,
        summary,
        detail: detail.join("\n"),
        since_ms: None,
        actions,
        source: AttentionSource::Permission {
            permission_id: permission.permission_id.clone(),
            tool_call_id: permission.tool_call_id.clone(),
            tool_name: permission.tool_name.clone(),
            agent_id: permission.agent_id.clone(),
            can_remember: permission.can_remember_policy,
        },
    }
}

fn question_item(
    question: &PendingToolExchangeSummary,
    workflow: Option<WorkflowContext>,
    relation: Option<AttentionRelation>,
) -> AttentionItem {
    let request = &question.request;
    let summary = question_text(&request.payload).map_or_else(
        || {
            clip(&format!(
                "{} asks ({})",
                request.producer_id, request.schema
            ))
        },
        |text| clip(&text),
    );
    let detail = [
        format!("From: {}", request.producer_id),
        format!("Schema: {} v{}", request.schema, request.schema_version),
        format!(
            "Respond: open the session, or `bcode interaction respond {} --payload <file>`",
            request.exchange_id
        ),
        "Request:".to_owned(),
        serde_json::to_string_pretty(&request.payload).unwrap_or_default(),
    ]
    .join("\n");
    let mut actions = vec![
        AttentionAction::RespondInSession,
        AttentionAction::OpenSession,
    ];
    if workflow.is_some() {
        actions.push(AttentionAction::OpenRun);
    }
    AttentionItem {
        id: question_item_id(&request.exchange_id),
        kind: AttentionKind::Question,
        group: group(relation),
        relation,
        session_id: Some(question.session_id),
        session_name: None,
        workflow,
        summary,
        detail,
        since_ms: None,
        actions,
        source: AttentionSource::Question {
            exchange_id: request.exchange_id.clone(),
            producer_id: request.producer_id.clone(),
            schema: request.schema.clone(),
            schema_version: request.schema_version,
        },
    }
}

fn gate_item(
    snapshot: &RunSnapshot,
    gate: &Gate,
    run_session: Option<SessionId>,
    relation: Option<AttentionRelation>,
) -> AttentionItem {
    let run_id = snapshot.summary.run_id.to_string();
    let task = snapshot.task(gate.task);
    let step_key = gate
        .step_key
        .as_ref()
        .or_else(|| task.and_then(|task| task.record.step_key.as_ref()))
        .map(ToString::to_string);
    let kind = match gate.kind {
        WorkflowGateKind::Approval => GateKind::Approval,
        WorkflowGateKind::Input => GateKind::Input,
    };
    let asks = gate.prompt.as_deref().map_or_else(
        || match kind {
            GateKind::Approval => format!("approve {}", gate.key),
            GateKind::Input => format!("input for {}", gate.key),
        },
        one_line,
    );
    let name = &snapshot.summary.definition.name;
    let summary = clip(&step_key.as_ref().map_or_else(
        || format!("{name}: {asks}"),
        |step| format!("{name} › {step}: {asks}"),
    ));
    let mut detail = vec![
        format!("Workflow: {}", snapshot.summary.definition.name),
        format!("Run: {run_id}"),
        format!(
            "Gate: {} ({})",
            gate.key,
            match kind {
                GateKind::Approval => "approval",
                GateKind::Input => "input",
            }
        ),
    ];
    if let Some(step) = &step_key {
        detail.push(format!("Step: {step}"));
    }
    if let Some(prompt) = &gate.prompt {
        detail.push(format!("Prompt: {prompt}"));
    }
    if let Some(schema) = &gate.schema {
        detail.push("Answer schema:".to_owned());
        detail.push(serde_json::to_string_pretty(&schema.0).unwrap_or_default());
    }
    let mut actions = match kind {
        GateKind::Approval => vec![AttentionAction::Approve, AttentionAction::Deny],
        GateKind::Input => vec![AttentionAction::Answer],
    };
    actions.push(AttentionAction::OpenRun);
    if run_session.is_some() {
        actions.push(AttentionAction::OpenSession);
    }
    AttentionItem {
        id: gate_item_id(&run_id, gate.task.get(), &gate.key.signal, &gate.key.key),
        kind: AttentionKind::WorkflowGate,
        group: group(relation),
        relation,
        session_id: run_session,
        session_name: None,
        workflow: Some(WorkflowContext {
            run_id: run_id.clone(),
            definition: Some(snapshot.summary.definition.name.clone()),
            task_id: Some(gate.task.get()),
            step_key,
            run_session_id: run_session,
        }),
        summary,
        detail: detail.join("\n"),
        since_ms: Some(snapshot.summary.created_at.millis()),
        actions,
        source: AttentionSource::WorkflowGate {
            run_id,
            task_id: gate.task.get(),
            signal: gate.key.signal.clone(),
            key: gate.key.key.clone(),
            gate: kind,
            schema: gate.schema.as_ref().map(|schema| schema.0.clone()),
        },
    }
}

/// A short description of tool arguments: the most telling string field, else compact JSON.
fn argument_brief(arguments: &Value) -> String {
    if let Value::Object(fields) = arguments {
        for name in SALIENT_ARGUMENTS {
            if let Some(Value::String(text)) = fields.get(name)
                && !text.trim().is_empty()
            {
                return one_line(text);
            }
        }
        if fields.is_empty() {
            return String::new();
        }
    }
    one_line(&arguments.to_string())
}

/// The question text of an exchange payload, when it carries one in a common field.
fn question_text(payload: &Value) -> Option<String> {
    let text_of = |object: &serde_json::Map<String, Value>| {
        QUESTION_TEXT_FIELDS
            .iter()
            .find_map(|name| match object.get(*name) {
                Some(Value::String(text)) if !text.trim().is_empty() => Some(one_line(text)),
                _ => None,
            })
    };
    let Value::Object(object) = payload else {
        return None;
    };
    text_of(object).or_else(|| {
        let questions = object.get("questions")?.as_array()?;
        let first = text_of(questions.first()?.as_object()?)?;
        Some(if questions.len() > 1 {
            format!("{first} (+{} more)", questions.len() - 1)
        } else {
            first
        })
    })
}

/// `text` on one line: whitespace runs (including newlines) become single spaces.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `text` limited to [`MAX_SUMMARY_CHARS`] characters, marked with an ellipsis when cut.
fn clip(text: &str) -> String {
    let mut chars = text.char_indices();
    match chars.nth(MAX_SUMMARY_CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

#[cfg(test)]
#[path = "collect_tests.rs"]
mod tests;

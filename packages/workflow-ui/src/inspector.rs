//! The inspector's tabs and rows: what is selected, and what can be done to it.
//!
//! Rows are built from state each frame. A row may carry a [`RowAction`] with its exact
//! target (the run, task, gate or step it acts on); activating the row runs that action.

use bcode_workflow_models::{RunId, RunStatus, Schema, StepKey, TaskOutcome, TaskState, Timestamp};
use bcode_workflow_ui_models::{
    AbortTarget, GateKind, PersonRequestKind, RetryTarget, RunSnapshot, SessionRole, SignalTarget,
    TaskDetail, TaskTarget,
};
use bmux_tui::style::{Modifier, Style};
use bmux_tui::text::{Line, Span};
use serde_json::Value;

use crate::graph::Selection;
use crate::state::{Area, Author, Catalog, Glance, Requests, Runs, is_editable};
use crate::styles::{Styles, readiness_glyph, run_glyph, status_glyph};

/// Rows of a JSON value shown at most, so a huge value cannot stall a frame.
const MAX_JSON_ROWS: usize = 400;

/// What activating a row does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowAction {
    /// Approve a gate.
    Approve(SignalTarget),
    /// Deny a gate.
    Deny(SignalTarget),
    /// Answer a gate with a value (opens a form).
    Answer(SignalTarget, Option<Schema>),
    /// Abort a run or task.
    Abort(AbortTarget),
    /// Retry a run or task.
    Retry(RetryTarget),
    /// Detach a run from its session.
    Detach(RunId),
    /// Open a child session.
    OpenSession(String),
    /// Decide a blocked step's pending permission through its owner.
    Decide {
        /// The permission.
        permission_id: String,
        /// What it asks, for the message.
        summary: String,
        /// Approve (or deny).
        approved: bool,
        /// Ask the owner to remember the approval.
        remember: bool,
    },
    /// Open the inbox.
    OpenInbox,
    /// Copy text.
    Copy(String),
    /// Open the launch form for the selected catalog entry.
    Launch,
    /// Edit the selected catalog entry's definition.
    EditDefinition,
    /// Open the step form.
    EditStep(String),
    /// Remove a step.
    RemoveStep(String),
    /// Let the layout place a step again.
    Unpin(StepKey),
    /// Save the edited definition.
    Save,
}

/// One inspector row.
#[derive(Debug, Clone)]
pub struct Row {
    /// What it shows.
    pub line: Line,
    /// What activating it does.
    pub action: Option<RowAction>,
}

/// The inspector tabs of an area.
#[must_use]
pub const fn tabs(area: Area) -> &'static [&'static str] {
    match area {
        Area::Discover => &["Overview", "Diagnostics", "Input"],
        Area::Runs => &[
            "Overview", "I/O", "Attempts", "Signals", "Session", "Lineage",
        ],
        Area::Author => &["Step", "Definition"],
    }
}

/// Index of the Signals tab in [`tabs`] of [`Area::Runs`].
pub const SIGNALS_TAB: usize = 3;

/// Index of the Session tab in [`tabs`] of [`Area::Runs`].
pub const SESSION_TAB: usize = 4;

/// Everything rows are built from.
pub struct InspectorContext<'a> {
    /// The area.
    pub area: Area,
    /// The selected tab.
    pub tab: usize,
    /// Styles.
    pub styles: &'a Styles,
    /// Discover's state.
    pub catalog: &'a Catalog,
    /// The runs.
    pub runs: &'a Runs,
    /// The editor.
    pub author: &'a Author,
    /// Now, for ages.
    pub now: Timestamp,
}

struct Builder<'a> {
    styles: &'a Styles,
    rows: Vec<Row>,
}

impl Builder<'_> {
    fn line(&mut self, line: Line) {
        self.rows.push(Row { line, action: None });
    }

    fn text(&mut self, text: impl Into<String>) {
        self.line(Line::from_spans(vec![Span::styled(
            text.into(),
            self.styles.text(),
        )]));
    }

    fn muted(&mut self, text: impl Into<String>) {
        self.line(Line::from_spans(vec![Span::styled(
            text.into(),
            self.styles.muted(),
        )]));
    }

    fn heading(&mut self, text: impl Into<String>) {
        self.line(Line::from_spans(vec![Span::styled(
            text.into(),
            self.styles.title(),
        )]));
    }

    fn field(&mut self, label: &str, value: impl Into<String>) {
        self.line(Line::from_spans(vec![
            Span::styled(format!("{label}: "), self.styles.muted()),
            Span::styled(value.into(), self.styles.text()),
        ]));
    }

    fn action(&mut self, label: impl Into<String>, action: RowAction) {
        self.rows.push(Row {
            line: Line::from_spans(vec![Span::styled(
                format!("▸ {}", label.into()),
                self.styles.accent().add_modifier(Modifier::BOLD),
            )]),
            action: Some(action),
        });
    }

    fn json(&mut self, value: &Value) {
        let text = serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
        let mut lines = text.lines();
        for line in lines.by_ref().take(MAX_JSON_ROWS) {
            self.text(format!("  {line}"));
        }
        if lines.next().is_some() {
            self.muted("  … (truncated)");
        }
    }

    fn blank(&mut self) {
        self.line(Line::from_spans(vec![Span::raw("")]));
    }
}

/// A duration in milliseconds, briefly (`42s`, `3m`, `5h`, `2d`).
#[must_use]
pub fn age(millis: u64) -> String {
    let seconds = millis / 1000;
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m", seconds / 60),
        3600..86_400 => format!("{}h", seconds / 3600),
        _ => format!("{}d", seconds / 86_400),
    }
}

/// The inspector rows for `context`.
#[must_use]
pub fn rows(context: &InspectorContext<'_>) -> Vec<Row> {
    let mut builder = Builder {
        styles: context.styles,
        rows: Vec::new(),
    };
    match context.area {
        Area::Discover => discover(context, &mut builder),
        Area::Runs => runs(context, &mut builder),
        Area::Author => author(context, &mut builder),
    }
    if builder.rows.is_empty() {
        builder.muted("Nothing to show.");
    }
    builder.rows
}

fn discover(context: &InspectorContext<'_>, b: &mut Builder<'_>) {
    let Some(entry) = context.catalog.selected() else {
        b.muted("Select a workflow.");
        return;
    };
    match context.tab {
        0 => {
            b.heading(entry.name.clone());
            if let Some(description) = entry.description() {
                b.text(description.to_owned());
            }
            let readiness = entry.readiness;
            b.line(Line::from_spans(vec![
                Span::styled("readiness: ", b.styles.muted()),
                Span::styled(
                    format!("{} {}", readiness_glyph(readiness), readiness.as_str()),
                    b.styles.readiness(readiness),
                ),
            ]));
            b.field("source", context.catalog.source_of(entry));
            if let Some(path) = &entry.path {
                b.field("file", path.clone());
            }
            if let Some(definition) = &entry.workflow() {
                b.field("steps", definition.steps.len().to_string());
                if let Some(version) = &definition.version {
                    b.field("version", version.clone());
                }
            }
            b.blank();
            if readiness.is_runnable() {
                b.action("Start a run…", RowAction::Launch);
            }
            if entry.definition.is_some() {
                let label = if is_editable(entry) {
                    "Edit the definition"
                } else {
                    "View the definition"
                };
                b.action(label, RowAction::EditDefinition);
            }
            b.action("Copy name", RowAction::Copy(entry.name.clone()));
        }
        1 => {
            if entry.diagnostics.is_empty() {
                b.muted("No problems found.");
            }
            for diagnostic in &entry.diagnostics {
                let mut spans = vec![Span::styled(
                    format!("{} ", diagnostic.severity.as_str()),
                    b.styles.severity(diagnostic.severity),
                )];
                spans.push(Span::styled(
                    format!("[{}] ", diagnostic.code),
                    b.styles.muted(),
                ));
                if let Some(place) = diagnostic.place() {
                    spans.push(Span::styled(format!("{place}: "), b.styles.muted()));
                }
                spans.push(Span::styled(diagnostic.message.clone(), b.styles.text()));
                b.line(Line::from_spans(spans));
            }
        }
        _ => match entry.input_schema() {
            Some(schema) => {
                b.heading("Input schema");
                b.json(schema);
            }
            None => b.muted("This workflow declares no input schema."),
        },
    }
}

fn task_status_line(b: &mut Builder<'_>, detail: &TaskDetail) {
    let status = bcode_workflow_models::NodeStatus::from_state(&detail.record.state);
    b.line(Line::from_spans(vec![
        Span::styled("status: ", b.styles.muted()),
        Span::styled(
            format!("{} {}", status_glyph(status), status.as_str()),
            Style::new().fg(b.styles.status_ink(status)),
        ),
    ]));
}

fn outcome_rows(b: &mut Builder<'_>, state: &TaskState) {
    match state.outcome() {
        Some(TaskOutcome::Completed { result }) => {
            b.heading("Output");
            b.json(result);
        }
        Some(TaskOutcome::Failed { error } | TaskOutcome::Faulted { error }) => {
            b.heading("Error");
            b.line(Line::from_spans(vec![Span::styled(
                format!("{}: {}", error.code, error.message),
                b.styles.error(),
            )]));
            if let Some(detail) = &error.detail {
                b.json(detail);
            }
        }
        Some(TaskOutcome::Aborted { reason }) => {
            b.field(
                "aborted",
                reason.clone().unwrap_or_else(|| "no reason".into()),
            );
        }
        Some(TaskOutcome::Orphaned { reason }) => b.field("orphaned", reason.clone()),
        None => b.muted("No output yet."),
    }
}

fn runs(context: &InspectorContext<'_>, b: &mut Builder<'_>) {
    let Some(open) = context.runs.open.as_ref() else {
        b.muted("Select a run.");
        return;
    };
    let Some(snapshot) = open.live.snapshot() else {
        b.muted("Loading the run…");
        return;
    };
    let selection = open.graph.selection().cloned();
    let node = match &selection {
        Some(Selection::Node(key)) => open.graph.model().node(key),
        _ => None,
    };
    let task = node
        .and_then(|node| node.task)
        .and_then(|task| snapshot.task(task));
    let run = &snapshot.summary.run_id;
    match context.tab {
        0 => match (&selection, task) {
            (Some(Selection::Cluster(key)), _) => cluster_overview(open, key, b),
            (Some(Selection::Node(key)), _) => node_overview(context, snapshot, key, task, b),
            (None, _) => run_overview(context, snapshot, b),
        },
        1 => match task {
            Some(task) => {
                b.heading("Input");
                b.json(&task.record.input);
                b.blank();
                outcome_rows(b, &task.record.state);
            }
            None if node.is_some() => b.muted("The step has not started."),
            None => {
                b.heading("Run input");
                b.json(&snapshot.input);
                if let Some(output) = &snapshot.output {
                    b.blank();
                    b.heading("Run output");
                    b.json(output);
                }
                if let Some(error) = &snapshot.error {
                    b.blank();
                    b.line(Line::from_spans(vec![Span::styled(
                        format!("{}: {}", error.code, error.message),
                        b.styles.error(),
                    )]));
                }
            }
        },
        2 => match task {
            Some(task) => attempts(run, task, b),
            None => b.muted("Select a step that has run."),
        },
        3 => signals(snapshot, selection.as_ref().map(Selection::key), b),
        SESSION_TAB => match task.and_then(|task| task.child_session.clone()) {
            Some(session) => {
                if let Some(task) = task {
                    person_rows(&context.runs.requests, task, &session, b);
                }
                b.field("session", session.clone());
                b.action("Open the session", RowAction::OpenSession(session.clone()));
                b.action("Copy the session id", RowAction::Copy(session.clone()));
                b.blank();
                glance_rows(&context.runs.glance, &session, b);
            }
            None => b.muted("This step runs no session."),
        },
        _ => lineage(open, snapshot, node.map(|n| &n.step_key), b),
    }
}

/// What a blocked agent step waits on a person for and how to act on it: its pending
/// permissions (approve, approve and remember, deny), its questions (answered in the session)
/// and the inbox. Nothing when the step is not blocked.
fn person_rows(requests: &Requests, task: &TaskDetail, session: &str, b: &mut Builder<'_>) {
    let Some(wait) = task.waiting_on.filter(|_| task.record.is_live()) else {
        return;
    };
    b.line(Line::from_spans(vec![Span::styled(
        format!("⚠ {} · blocked on a person", wait.needs()),
        b.styles.warning().add_modifier(Modifier::BOLD),
    )]));
    let latest = requests
        .latest
        .as_ref()
        .filter(|_| requests.session.as_deref() == Some(session));
    match latest {
        None => b.muted("Reading what it waits for…"),
        Some(Err(error)) => b.muted(format!(
            "Its requests cannot be read here ({error}); open its session or the inbox."
        )),
        Some(Ok(list)) if list.is_empty() => {
            b.muted("Nothing is pending any more; the step continues at its next poll.");
        }
        Some(Ok(list)) => {
            for request in list {
                b.line(Line::from_spans(vec![
                    Span::styled(format!("{} ", request.id), b.styles.muted()),
                    Span::styled(request.summary.clone(), b.styles.text()),
                ]));
                match request.kind {
                    PersonRequestKind::Permission => {
                        let decide = |approved, remember| RowAction::Decide {
                            permission_id: request.source_id.clone(),
                            summary: request.summary.clone(),
                            approved,
                            remember,
                        };
                        b.action("Approve", decide(true, false));
                        if request.can_remember {
                            b.action("Approve and remember", decide(true, true));
                        }
                        b.action("Deny", decide(false, false));
                    }
                    PersonRequestKind::Question => b.action(
                        "Answer in its session",
                        RowAction::OpenSession(request.session_id.clone()),
                    ),
                }
            }
        }
    }
    b.action("Open the inbox", RowAction::OpenInbox);
    b.blank();
}

/// The latest glance at `session`: its activity and latest messages, oldest first.
fn glance_rows(glance: &Glance, session: &str, b: &mut Builder<'_>) {
    let latest = glance
        .latest
        .as_ref()
        .filter(|_| glance.session.as_deref() == Some(session));
    match latest {
        None => b.muted("Reading the session…"),
        Some(Err(error)) => b.line(Line::from_spans(vec![Span::styled(
            format!("The session cannot be read: {error}"),
            b.styles.error(),
        )])),
        Some(Ok(glance)) => {
            b.field("now", glance.activity.label());
            if glance.messages.is_empty() {
                b.muted("No messages yet.");
                return;
            }
            b.blank();
            b.heading("Latest messages");
            for message in &glance.messages {
                let who = match message.role {
                    SessionRole::User => "prompt",
                    SessionRole::Assistant => "agent",
                    SessionRole::Tool => "tool",
                };
                let mut lines = message.text.lines();
                let first = lines.next().unwrap_or_default();
                let mut spans = vec![
                    Span::styled(format!("{who} › "), b.styles.muted()),
                    Span::styled(first.to_owned(), b.styles.text()),
                ];
                if message.streaming {
                    spans.push(Span::styled(" …", b.styles.accent()));
                }
                b.line(Line::from_spans(spans));
                for line in lines {
                    b.text(format!("  {line}"));
                }
            }
        }
    }
}

fn attempts(run: &RunId, task: &TaskDetail, b: &mut Builder<'_>) {
    b.field("attempt", (task.record.attempt + 1).to_string());
    b.field("restarts", task.record.restarts.to_string());
    if let Some(retry) = &task.record.retry {
        b.field("retries allowed", retry.max_attempts.to_string());
    }
    if task.failures.is_empty() {
        b.muted("No failed attempts.");
    }
    for failure in &task.failures {
        b.line(Line::from_spans(vec![
            Span::styled(
                format!("attempt {} ", failure.attempt + 1),
                b.styles.muted(),
            ),
            Span::styled(
                format!("{}: {}", failure.error.code, failure.error.message),
                b.styles.error(),
            ),
        ]));
    }
    if matches!(
        task.record.terminal_outcome(),
        Some(TaskOutcome::Failed { .. } | TaskOutcome::Faulted { .. })
    ) {
        b.blank();
        b.action(
            "Retry this task",
            RowAction::Retry(RetryTarget::Task {
                run: run.clone(),
                task: task.record.id,
            }),
        );
    }
}

fn run_overview(context: &InspectorContext<'_>, snapshot: &RunSnapshot, b: &mut Builder<'_>) {
    let summary = &snapshot.summary;
    let run = &summary.run_id;
    b.heading(format!("Run {run}"));
    b.field("definition", summary.definition.to_string());
    b.line(Line::from_spans(vec![
        Span::styled("status: ", b.styles.muted()),
        Span::styled(
            format!("{} {}", run_glyph(summary.status), summary.status.as_str()),
            b.styles.run_status(summary.status),
        ),
    ]));
    b.field(
        "started",
        format!("{} ago", age(context.now.since(summary.created_at))),
    );
    if let Some(ended) = summary.ended_at {
        b.field("took", age(ended.since(summary.created_at)));
    }
    if let Some(session) = &summary.session {
        b.field("session", session.clone());
    }
    if !summary.pre_approved_tools.is_empty() {
        b.field("pre-approved", summary.pre_approved_tools.join(", "));
    }
    b.field("open gates", summary.open_gates.to_string());
    if summary.blocked_on_person > 0 {
        b.line(Line::from_spans(vec![
            Span::styled("blocked on a person: ", b.styles.muted()),
            Span::styled(
                format!("⚠ {}", summary.blocked_on_person),
                b.styles.warning(),
            ),
        ]));
        for (task, wait) in snapshot.blocked_tasks() {
            let step = task.record.step_key.as_ref().map_or_else(
                || crate::models::task_label(task.record.id),
                ToString::to_string,
            );
            b.line(Line::from_spans(vec![
                Span::styled(format!("  {step} "), b.styles.text()),
                Span::styled(wait.needs(), b.styles.warning()),
            ]));
        }
        b.action("Open the inbox", RowAction::OpenInbox);
    }
    b.blank();
    if summary.status == RunStatus::Active {
        b.action(
            "Abort the run",
            RowAction::Abort(AbortTarget::Run { run: run.clone() }),
        );
    }
    if matches!(
        summary.status,
        RunStatus::Failed | RunStatus::Aborted | RunStatus::Faulted | RunStatus::Orphaned
    ) {
        b.action(
            "Retry the run",
            RowAction::Retry(RetryTarget::Run { run: run.clone() }),
        );
    }
    if summary.session.is_some() {
        b.action("Detach from the session", RowAction::Detach(run.clone()));
    }
    b.action("Copy the run id", RowAction::Copy(run.to_string()));
}

fn node_overview(
    context: &InspectorContext<'_>,
    snapshot: &RunSnapshot,
    key: &StepKey,
    task: Option<&TaskDetail>,
    b: &mut Builder<'_>,
) {
    let Some(open) = context.runs.open.as_ref() else {
        return;
    };
    let Some(node) = open.graph.model().node(key) else {
        b.muted("The step is gone.");
        return;
    };
    b.heading(node.step_key.clone());
    b.field("kind", node.kind.clone());
    b.line(Line::from_spans(vec![
        Span::styled("status: ", b.styles.muted()),
        Span::styled(
            format!("{} {}", status_glyph(node.status), node.status.as_str()),
            Style::new().fg(b.styles.status_ink(node.status)),
        ),
    ]));
    if let Some(task) = task {
        b.field("task", crate::models::task_label(task.record.id));
        task_status_line(b, task);
        if let Some(started) = task.record.started_at {
            b.field("running for", age(context.now.since(started)));
        }
    }
    let gates = snapshot.gates_of_step(key).count();
    if gates > 0 {
        b.field("open gates", gates.to_string());
    }
    b.blank();
    if let Some((task, session)) =
        task.and_then(|task| Some((task, task.child_session.as_deref()?)))
    {
        person_rows(&context.runs.requests, task, session, b);
    }
    if let Some(task) = task.filter(|task| task.record.is_live()) {
        b.action(
            "Abort this task",
            RowAction::Abort(AbortTarget::Task {
                run: snapshot.summary.run_id.clone(),
                task: task.record.id,
            }),
        );
    }
    if let Some(session) = task.and_then(|task| task.child_session.clone()) {
        b.action("Open its session", RowAction::OpenSession(session));
    }
    b.action("Copy the step key", RowAction::Copy(key.to_string()));
}

fn cluster_overview(open: &crate::state::RunView, key: &StepKey, b: &mut Builder<'_>) {
    let model = open.graph.model();
    let Some(cluster) = model.cluster(key) else {
        return;
    };
    b.heading(format!(
        "{} ×{}",
        model.node(key).map_or(key.as_str(), |n| n.label.as_str()),
        cluster.members.len()
    ));
    for (status, count) in cluster.counts() {
        b.line(Line::from_spans(vec![
            Span::styled(
                format!("{} {:<10}", status_glyph(status), status.as_str()),
                Style::new().fg(b.styles.status_ink(status)),
            ),
            Span::styled(count.to_string(), b.styles.text()),
        ]));
    }
}

fn signals(snapshot: &RunSnapshot, key: Option<&StepKey>, b: &mut Builder<'_>) {
    let gates: Vec<_> = key.map_or_else(
        || snapshot.gates.iter().collect(),
        |key| snapshot.gates_of_step(key).collect(),
    );
    if gates.is_empty() {
        b.muted(if key.is_some() {
            "No gate is waiting on this step."
        } else {
            "No gate is waiting."
        });
        return;
    }
    for gate in gates {
        let target = SignalTarget {
            run: snapshot.summary.run_id.clone(),
            task: TaskTarget::Task(gate.task),
            key: gate.key.clone(),
        };
        b.heading(format!(
            "{} · {}",
            gate.step_key
                .as_ref()
                .map_or_else(|| crate::models::task_label(gate.task), ToString::to_string),
            gate.key
        ));
        if let Some(prompt) = &gate.prompt {
            b.text(prompt.clone());
        }
        match gate.kind {
            GateKind::Approval => {
                b.action("Approve", RowAction::Approve(target.clone()));
                b.action("Deny", RowAction::Deny(target.clone()));
            }
            GateKind::Input => {}
        }
        b.action(
            "Provide input…",
            RowAction::Answer(target, gate.schema.clone()),
        );
        b.blank();
    }
}

fn lineage(
    open: &crate::state::RunView,
    snapshot: &RunSnapshot,
    key: Option<&StepKey>,
    b: &mut Builder<'_>,
) {
    let Some(key) = key else {
        b.muted("Select a step.");
        return;
    };
    let graph = &open.graph;
    let name_of = |item| {
        graph
            .plane()
            .and_then(|plane| plane.placement(item))
            .map(|placed| placed.id.to_string())
    };
    let lineage = graph.lineage();
    let upstream: Vec<String> = lineage
        .upstream
        .iter()
        .filter_map(|i| name_of(*i))
        .collect();
    let downstream: Vec<String> = lineage
        .downstream
        .iter()
        .filter_map(|i| name_of(*i))
        .collect();
    b.field(
        "upstream",
        if upstream.is_empty() {
            "none".to_owned()
        } else {
            upstream.join(", ")
        },
    );
    b.field(
        "downstream",
        if downstream.is_empty() {
            "none".to_owned()
        } else {
            downstream.join(", ")
        },
    );
    let outputs: Vec<_> = snapshot
        .outputs
        .iter()
        .filter(|output| &output.step_key == key)
        .collect();
    b.blank();
    b.heading("Output records");
    if outputs.is_empty() {
        b.muted("None yet.");
    }
    for output in outputs {
        b.field("content", output.content_hash.clone());
        for upstream in &output.upstream {
            b.muted(format!(
                "  ← {}/{} {}",
                upstream.definition, upstream.step_key, upstream.content_hash
            ));
        }
    }
    if let Some(step) = snapshot
        .workflow()
        .as_ref()
        .and_then(|d| d.steps.iter().find(|s| s.key == key.as_str()))
        && let Ok(value) = serde_json::to_value(step)
    {
        b.blank();
        b.heading("Definition");
        b.json(&value);
    }
}

fn author(context: &InspectorContext<'_>, b: &mut Builder<'_>) {
    let author = context.author;
    let Some(workflow) = author.workflow.as_ref() else {
        b.muted("Open a definition from Discover to edit it.");
        return;
    };
    if context.tab == 0 {
        match author.selected_step() {
            Some(key) => {
                let Some(step) = workflow.steps.iter().find(|s| s.key == key) else {
                    return;
                };
                b.heading(step.key.clone());
                for field in crate::author::model::step_fields(step) {
                    let value = if field.value.is_empty() {
                        "—".to_owned()
                    } else {
                        field.value
                    };
                    b.field(field.label, value);
                }
                b.blank();
                if !author.read_only {
                    b.action("Edit fields…", RowAction::EditStep(key.clone()));
                    b.action("Remove the step", RowAction::RemoveStep(key.clone()));
                }
                if author
                    .graph
                    .pins()
                    .contains_key(&StepKey::from(key.clone()))
                {
                    b.action(
                        "Let the layout place it",
                        RowAction::Unpin(StepKey::from(key)),
                    );
                }
            }
            None if author.read_only => b.muted("Select a step."),
            None => b.muted("Select a step, or add one."),
        }
    } else {
        b.heading(workflow.name.clone());
        b.field(
            "file",
            author
                .path
                .as_ref()
                .map_or_else(|| "not saved yet".to_owned(), |p| p.display().to_string()),
        );
        b.field("steps", workflow.steps.len().to_string());
        if author.read_only {
            b.muted("Read-only: a script is edited in its own file.");
        } else {
            b.field("unsaved changes", if author.dirty { "yes" } else { "no" });
            b.blank();
            b.action("Save", RowAction::Save);
        }
        if let Ok(value) = serde_json::to_value(workflow) {
            b.blank();
            b.json(&value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages_are_brief() {
        assert_eq!(age(4_000), "4s");
        assert_eq!(age(125_000), "2m");
        assert_eq!(age(7_200_000), "2h");
        assert_eq!(age(3 * 86_400_000), "3d");
    }
}

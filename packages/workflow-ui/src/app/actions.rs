//! Actions: host calls with exact targets, their completions, forms and editor edits.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Instant;

use bcode_workflow_models::{RunId, RunStatus, SignalDelivery, StepKey, outline};
use bcode_workflow_ui_models::{
    AbortTarget, GateKind, PersonRequest, PersonRequestKind, RetryTarget, SessionGlance,
    SignalTarget, StartRun, TaskDetail, TaskTarget, approval_value,
};

use super::WorkflowUi;
use crate::author::model;
use crate::form::{Field, FieldKind, FormModel, Shape};
use crate::graph::Selection;
use crate::host::{HostError, HostFuture};
use crate::inspector::{self, InspectorContext, Row, RowAction};
use crate::state::{Area, Document, Leaving, Modal, Pane};

/// How long the Session tab waits between glances at a session.
const GLANCE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// A finished host action.
#[derive(Debug)]
pub enum Completion {
    /// A run started (or was rejected).
    Started {
        /// The catalog entry.
        definition: String,
        /// The run.
        result: Result<RunId, HostError>,
    },
    /// A signal was delivered (or not).
    Signalled(Result<SignalDelivery, HostError>),
    /// An abort, detach, session opening or inbox opening finished.
    Done {
        /// What was done.
        what: &'static str,
        /// How it went.
        result: Result<(), HostError>,
    },
    /// A retry started a run.
    Retried(Result<RunId, HostError>),
    /// The edited definition was saved.
    Saved {
        /// How many edits it included ([`Author::edits`](crate::state::Author::edits)).
        edits: u64,
        /// Where it was saved.
        result: Result<PathBuf, HostError>,
    },
    /// A blocked step's requests arrived.
    Requested {
        /// The session.
        session: String,
        /// Its requests.
        result: Result<Vec<PersonRequest>, HostError>,
    },
    /// A permission was decided (or not).
    Decided {
        /// The permission.
        permission_id: String,
        /// What was decided, for the message.
        what: String,
        /// Whether this decision resolved it.
        result: Result<bool, HostError>,
    },
    /// A glance at a session arrived.
    Glanced {
        /// The session.
        session: String,
        /// The glance.
        result: Result<SessionGlance, HostError>,
    },
}

impl WorkflowUi {
    fn spawn<T: Send + 'static>(
        &self,
        future: HostFuture<T>,
        finish: impl FnOnce(Result<T, HostError>) -> Completion + Send + 'static,
    ) {
        let sender = self.completions.0.clone();
        let host = self.host.clone();
        self.host.spawn(Box::pin(async move {
            let result = future.await;
            let _ = sender.send(finish(result));
            host.request_redraw();
        }));
    }

    pub(super) fn complete(&mut self, completion: Completion, now: Instant) {
        match completion {
            Completion::Glanced { session, result } => {
                let glance = &mut self.runs.glance;
                glance.in_flight = false;
                if glance.session.as_deref() == Some(session.as_str()) {
                    glance.latest = Some(result.map_err(|error| error.message));
                }
            }
            Completion::Requested { session, result } => {
                let requests = &mut self.runs.requests;
                requests.in_flight = false;
                if requests.session.as_deref() == Some(session.as_str()) {
                    requests.latest = Some(result.map_err(|error| error.message));
                }
            }
            Completion::Decided {
                permission_id,
                what,
                result,
            } => {
                // A decided (or already gone) request leaves the list now; the next read
                // confirms what is still pending.
                if result.is_ok()
                    && let Some(Ok(list)) = self.runs.requests.latest.as_mut()
                {
                    list.retain(|request| request.source_id != permission_id);
                }
                match result {
                    Ok(true) => self.say(what, false),
                    Ok(false) => self.say(
                        "That request is no longer waiting: it was decided elsewhere",
                        true,
                    ),
                    Err(error) => self.say(format!("{what}: {error}"), true),
                }
            }
            Completion::Started { definition, result } => match result {
                Ok(run) => {
                    if matches!(self.modal, Some(Modal::Launch { .. })) {
                        self.modal = None;
                    }
                    self.say(format!("Started {definition} as run {run}"), false);
                    self.set_area(Area::Runs, now);
                    self.open_run(run);
                    self.focus = Pane::Plane;
                }
                Err(error) => self.reject_form(error),
            },
            Completion::Signalled(result) => match result {
                Ok(delivery) => {
                    if matches!(self.modal, Some(Modal::Signal { .. })) {
                        self.modal = None;
                    }
                    let text = match delivery {
                        SignalDelivery::Delivered => "Signal delivered",
                        SignalDelivery::Duplicate => "That signal was delivered already",
                        SignalDelivery::Closed => "The gate has closed",
                        SignalDelivery::NotFound => "No such gate",
                        SignalDelivery::Invalid => "The value does not match the gate",
                    };
                    self.say(text, delivery != SignalDelivery::Delivered);
                }
                Err(error) => self.reject_form(error),
            },
            Completion::Done { what, result } => match result {
                Ok(()) => self.say(format!("{what}: done"), false),
                Err(error) => self.say(format!("{what}: {error}"), true),
            },
            Completion::Retried(result) => match result {
                Ok(run) => {
                    self.say(format!("Retrying as run {run}"), false);
                    self.open_run(run);
                }
                Err(error) => self.say(format!("Retry: {error}"), true),
            },
            Completion::Saved { edits, result } => {
                self.author.saving = false;
                match result {
                    Ok(path) => {
                        self.say(format!("Saved {}", path.display()), false);
                        // An open question stays: its answer may be on its way, and must not
                        // reach the area below as another key.
                        self.author.saved(edits, path);
                    }
                    Err(error) => self.say(format!("Save: {error}"), true),
                }
            }
        }
    }

    /// A rejected submission keeps the form open with every value as typed.
    fn reject_form(&mut self, error: HostError) {
        match self.modal.as_mut() {
            Some(modal) => {
                let form = modal.form_mut();
                form.submitting = false;
                form.error = Some(error.message);
            }
            None => self.say(error.message, true),
        }
    }

    pub(super) fn submit_form(&mut self, now: Instant) {
        let Some(modal) = self.modal.as_mut() else {
            return;
        };
        if modal.form().submitting {
            return;
        }
        match modal {
            Modal::Launch { definition, form } => {
                let Some(input) = form.value() else {
                    return;
                };
                form.submitting = true;
                form.error = None;
                let definition = definition.clone();
                // The launch form offers no pre-approval yet; its runs ask as usual.
                let request = StartRun {
                    definition: definition.clone(),
                    input,
                    pre_approved_tools: Vec::new(),
                };
                let future = self.host.start_run(request);
                self.spawn(future, move |result| Completion::Started {
                    definition,
                    result,
                });
            }
            Modal::Signal { target, form } => {
                let Some(value) = form.value() else {
                    return;
                };
                form.submitting = true;
                form.error = None;
                let future = self.host.signal(target.clone(), value);
                self.spawn(future, Completion::Signalled);
            }
            Modal::EditStep { key, form } => {
                let texts = form.texts();
                let values: BTreeMap<&str, String> = texts
                    .iter()
                    .map(|(id, text)| (id.as_str(), text.clone()))
                    .collect();
                let key = key.clone();
                let Some(workflow) = self.author.workflow.as_mut() else {
                    return;
                };
                match model::apply_fields(workflow, key.as_str(), &values) {
                    Ok(new_key) => {
                        self.modal = None;
                        self.author.edited();
                        if new_key != key.as_str()
                            && let Some((x, y)) = self.author.graph.pins().get(&key).copied()
                        {
                            self.author.graph.unpin(&key, now);
                            self.author
                                .graph
                                .pin(StepKey::from(new_key.clone()), x, y, now);
                        }
                        self.refresh_author(now);
                        self.author
                            .graph
                            .select(Some(Selection::Node(StepKey::from(new_key))));
                        self.plane_selection_changed();
                    }
                    Err(error) => {
                        if let Some(modal) = self.modal.as_mut() {
                            modal.form_mut().error = Some(error.to_string());
                        }
                    }
                }
            }
        }
    }

    /// The session the Session tab shows: the selected agent step's, while that tab is open.
    pub(super) fn shown_session(&self) -> Option<String> {
        if self.area != Area::Runs
            || self.inspector.tabs[self.area.index()] != inspector::SESSION_TAB
        {
            return None;
        }
        let open = self.runs.open.as_ref()?;
        let snapshot = open.live.snapshot()?;
        let Some(Selection::Node(key)) = open.graph.selection() else {
            return None;
        };
        let task = open.graph.model().node(key)?.task?;
        snapshot.task(task)?.child_session.clone()
    }

    /// Keep the Session tab's glance fresh: ask at once for a newly shown session, then again
    /// [`GLANCE_INTERVAL`] after each answer while the tab shows it. One request at a time.
    pub(super) fn refresh_glance(&mut self) {
        let Some(session) = self.shown_session() else {
            return;
        };
        let glance = &mut self.runs.glance;
        if glance.in_flight {
            return;
        }
        let fresh = glance.session.as_deref() != Some(session.as_str());
        if fresh {
            glance.session = Some(session.clone());
            glance.latest = None;
        }
        glance.in_flight = true;
        let host = self.host.clone();
        let asked = session.clone();
        let future: HostFuture<SessionGlance> = Box::pin(async move {
            if !fresh {
                tokio::time::sleep(GLANCE_INTERVAL).await;
            }
            host.session_glance(asked).await
        });
        self.spawn(future, move |result| Completion::Glanced {
            session,
            result,
        });
    }

    /// The selected step's task while it is blocked on a person, with its session.
    pub(super) fn blocked_selection(&self) -> Option<(&TaskDetail, String)> {
        if self.area != Area::Runs {
            return None;
        }
        let open = self.runs.open.as_ref()?;
        let snapshot = open.live.snapshot()?;
        let Some(Selection::Node(key)) = open.graph.selection() else {
            return None;
        };
        let task = open.graph.model().node(key)?.task?;
        let task = snapshot.task(task)?;
        task.waiting_on?;
        if !task.record.is_live() {
            return None;
        }
        let session = task.child_session.clone()?;
        Some((task, session))
    }

    /// Keep the selected blocked step's requests fresh: ask at once for a newly selected
    /// step, then again [`GLANCE_INTERVAL`] after each answer while it stays selected and
    /// blocked. One request at a time.
    pub(super) fn refresh_requests(&mut self) {
        let Some((_, session)) = self.blocked_selection() else {
            return;
        };
        let requests = &mut self.runs.requests;
        if requests.in_flight {
            return;
        }
        let fresh = requests.session.as_deref() != Some(session.as_str());
        if fresh {
            requests.session = Some(session.clone());
            requests.latest = None;
        }
        requests.in_flight = true;
        let host = self.host.clone();
        let asked = session.clone();
        let future: HostFuture<Vec<PersonRequest>> = Box::pin(async move {
            if !fresh {
                tokio::time::sleep(GLANCE_INTERVAL).await;
            }
            host.person_requests(asked).await
        });
        self.spawn(future, move |result| Completion::Requested {
            session,
            result,
        });
    }

    /// The selected blocked step's first pending permission, as last read.
    fn first_permission(&self) -> Option<&PersonRequest> {
        let (_, session) = self.blocked_selection()?;
        let requests = &self.runs.requests;
        if requests.session.as_deref() != Some(session.as_str()) {
            return None;
        }
        requests
            .latest
            .as_ref()?
            .as_ref()
            .ok()?
            .iter()
            .find(|request| request.kind == PersonRequestKind::Permission)
    }

    /// The inspector rows as shown.
    pub(super) fn inspector_rows(&self) -> Vec<Row> {
        inspector::rows(&InspectorContext {
            area: self.area,
            tab: self.inspector.tabs[self.area.index()],
            styles: &self.styles,
            catalog: &self.catalog,
            runs: &self.runs,
            author: &self.author,
            now: self.host.now(),
        })
    }

    pub(super) fn activate_row(&mut self, now: Instant) {
        let rows = self.inspector_rows();
        let action = self
            .inspector
            .cursor
            .selected()
            .and_then(|index| rows.get(index))
            .and_then(|row| row.action.clone());
        if let Some(action) = action {
            self.run_action(action, now);
        }
    }

    /// Run a row action.
    pub(crate) fn run_action(&mut self, action: RowAction, now: Instant) {
        match action {
            RowAction::Approve(target) => self.signal(target, approval_value(true)),
            RowAction::Deny(target) => self.signal(target, approval_value(false)),
            RowAction::Answer(target, schema) => {
                let title = format!("Answer {}", target.key);
                self.modal = Some(Modal::Signal {
                    target,
                    form: FormModel::from_schema(title, schema.as_ref().map(|schema| &schema.0)),
                });
                self.focus = Pane::Inspector;
            }
            RowAction::Abort(target) => {
                let what = match target {
                    AbortTarget::Run { .. } => "Abort run",
                    AbortTarget::Task { .. } => "Abort task",
                };
                self.spawn(self.host.abort(target, None), move |result| {
                    Completion::Done { what, result }
                });
            }
            RowAction::Retry(target) => {
                self.spawn(self.host.retry(target), Completion::Retried);
            }
            RowAction::Detach(run) => {
                self.spawn(self.host.detach(run), |result| Completion::Done {
                    what: "Detach",
                    result,
                });
            }
            RowAction::OpenSession(session) => {
                self.spawn(self.host.open_session(session), |result| Completion::Done {
                    what: "Open session",
                    result,
                });
            }
            RowAction::Decide {
                permission_id,
                summary,
                approved,
                remember,
            } => {
                let what = match (approved, remember) {
                    (true, false) => format!("Approved {summary}"),
                    (true, true) => format!("Approved {summary} (remembered)"),
                    (false, _) => format!("Denied {summary}"),
                };
                self.spawn(
                    self.host
                        .resolve_permission(permission_id.clone(), approved, remember),
                    move |result| Completion::Decided {
                        permission_id,
                        what,
                        result,
                    },
                );
            }
            RowAction::OpenInbox => {
                self.spawn(self.host.open_inbox(), |result| Completion::Done {
                    what: "Open the inbox",
                    result,
                });
            }
            RowAction::Copy(text) => match self.host.copy_to_clipboard(&text) {
                Ok(()) => self.say(format!("Copied {text}"), false),
                Err(error) => self.say(format!("Copy: {error}"), true),
            },
            RowAction::Launch => self.open_launch(),
            RowAction::EditDefinition => self.edit_selected_entry(now),
            RowAction::EditStep(key) => self.open_step_form(&key),
            RowAction::RemoveStep(key) => self.remove_step(&key, now),
            RowAction::Unpin(key) => {
                self.author.graph.unpin(&key, now);
            }
            RowAction::Save => self.save(),
        }
    }

    fn signal(&self, target: SignalTarget, value: serde_json::Value) {
        self.spawn(self.host.signal(target, value), Completion::Signalled);
    }

    pub(super) fn copy_selection(&mut self) {
        let text = match self.area {
            Area::Discover => self.catalog.selected().map(|e| e.name.clone()),
            Area::Runs => self.runs.open.as_ref().map(|open| {
                open.graph.selection().map_or_else(
                    || open.run_id.to_string(),
                    |selection| selection.key().to_string(),
                )
            }),
            Area::Author => self.author.selected_step(),
        };
        if let Some(text) = text {
            self.run_action(RowAction::Copy(text), Instant::now());
        }
    }

    pub(super) fn open_launch(&mut self) {
        let Some(entry) = self.catalog.selected() else {
            return;
        };
        if !entry.readiness.is_runnable() {
            self.say(
                format!(
                    "{} cannot start: it is {}",
                    entry.name,
                    entry.readiness.as_str()
                ),
                true,
            );
            return;
        }
        let form = FormModel::from_schema(format!("Run {}", entry.name), entry.input_schema());
        self.modal = Some(Modal::Launch {
            definition: entry.name.clone(),
            form,
        });
        self.focus = Pane::Inspector;
    }

    pub(super) fn edit_selected_entry(&mut self, now: Instant) {
        let Some(entry) = self.catalog.selected() else {
            return;
        };
        let Some(document) = Document::of(entry) else {
            self.say(format!("{} has no editable definition", entry.name), true);
            return;
        };
        if self.author.dirty {
            self.leaving = Some(Leaving::Open(Box::new(document)));
            return;
        }
        self.open_document(document, now);
    }

    /// Show `document` in the editor, in place of the one there.
    pub(super) fn open_document(&mut self, document: Document, now: Instant) {
        self.author.open(document);
        self.refresh_author(now);
        self.set_area(Area::Author, now);
        self.focus = Pane::Plane;
    }

    /// Whether the definition may be edited; says why when it may not.
    fn may_edit(&mut self) -> bool {
        if self.author.read_only {
            let source = self
                .author
                .path
                .as_ref()
                .map_or_else(|| "a script".to_owned(), |path| path.display().to_string());
            self.say(
                format!("Read-only: this workflow is written in {source}; edit it there"),
                true,
            );
        }
        !self.author.read_only
    }

    pub(crate) fn refresh_author(&mut self, now: Instant) {
        if let Some(workflow) = &self.author.workflow {
            self.author.graph.set_graph(outline(workflow), now);
        }
        let len = self.author.step_keys().len();
        let selected = self.author.cursor.selected();
        self.author.cursor.select(selected.or(Some(0)), len);
    }

    pub(super) fn add_step(&mut self, now: Instant) {
        if !self.may_edit() {
            return;
        }
        let Some(workflow) = self.author.workflow.as_mut() else {
            self.say("Edit a workflow from Discover first", true);
            return;
        };
        let key = model::add_step(workflow);
        self.author.edited();
        self.refresh_author(now);
        self.author
            .graph
            .select(Some(Selection::Node(StepKey::from(key))));
        self.plane_selection_changed();
    }

    pub(crate) fn remove_step(&mut self, key: &str, now: Instant) {
        if !self.may_edit() {
            return;
        }
        let Some(workflow) = self.author.workflow.as_mut() else {
            return;
        };
        match model::remove_step(workflow, key) {
            Ok(_) => {
                self.author.edited();
                self.author.graph.unpin(&StepKey::from(key), now);
                self.author.graph.select(None);
                self.refresh_author(now);
            }
            Err(error) => self.say(error.to_string(), true),
        }
    }

    /// Make `to` need `from` in the edited definition.
    pub(crate) fn connect_steps(&mut self, from: &StepKey, to: &StepKey, now: Instant) {
        let Some(workflow) = self.author.workflow.as_mut() else {
            return;
        };
        match model::connect(workflow, from.as_str(), to.as_str()) {
            Ok(true) => {
                self.author.edited();
                self.refresh_author(now);
                self.say(format!("{to} now needs {from}"), false);
            }
            Ok(false) => self.say(format!("{to} already needs {from}"), false),
            Err(error) => self.say(error.to_string(), true),
        }
    }

    pub(super) fn open_step_form(&mut self, key: &str) {
        if !self.may_edit() {
            return;
        }
        let Some(step) = self
            .author
            .workflow
            .as_ref()
            .and_then(|w| w.steps.iter().find(|s| s.key == key))
        else {
            return;
        };
        let fields = model::step_fields(step)
            .into_iter()
            .map(|field| {
                let mut input = Field::new(field.id, field.label, FieldKind::Text, &field.value);
                field.help.clone_into(&mut input.help);
                input.required = field.id == "key";
                input
            })
            .collect();
        self.modal = Some(Modal::EditStep {
            key: StepKey::from(key),
            form: FormModel::new(format!("Edit {key}"), fields, Shape::Object),
        });
        self.focus = Pane::Inspector;
    }

    pub(super) fn save(&mut self) {
        if !self.may_edit() {
            return;
        }
        let Some(workflow) = self.author.workflow.clone() else {
            return;
        };
        if self.author.saving {
            self.say("The last save is still running", true);
            return;
        }
        self.author.saving = true;
        let edits = self.author.edits;
        self.spawn(
            self.host
                .save_definition(self.author.path.clone(), workflow),
            move |result| Completion::Saved { edits, result },
        );
    }

    /// The gate a run key acts on: the selected step's first, or the run's first when no step
    /// is selected.
    fn gate_target(
        &self,
    ) -> Option<(
        SignalTarget,
        GateKind,
        Option<bcode_workflow_models::Schema>,
    )> {
        let open = self.runs.open.as_ref()?;
        let snapshot = open.live.snapshot()?;
        let gate = match open.graph.selection() {
            Some(Selection::Node(key)) => snapshot.gates_of_step(key).next(),
            _ => snapshot.gates.first(),
        }?;
        Some((
            SignalTarget {
                run: snapshot.summary.run_id.clone(),
                task: TaskTarget::Task(gate.task),
                key: gate.key.clone(),
            },
            gate.kind,
            gate.schema.clone(),
        ))
    }

    pub(super) fn run_key(&mut self, action: crate::keymap::Action) {
        use crate::keymap::Action;
        let now = Instant::now();
        let Some(open) = self.runs.open.as_ref() else {
            return;
        };
        let Some(snapshot) = open.live.snapshot() else {
            return;
        };
        let run = snapshot.summary.run_id.clone();
        let task = match open.graph.selection() {
            Some(Selection::Node(key)) => open
                .graph
                .model()
                .node(key)
                .and_then(|node| node.task)
                .and_then(|task| snapshot.task(task)),
            _ => None,
        };
        let permission = self.first_permission().cloned();
        let row = match action {
            Action::Approve | Action::Deny | Action::ApproveRemember
                if self.gate_target().is_none() && permission.is_some() =>
            {
                permission.map(|request| RowAction::Decide {
                    permission_id: request.source_id,
                    summary: request.summary,
                    approved: action != Action::Deny,
                    remember: action == Action::ApproveRemember,
                })
            }
            Action::ApproveRemember => {
                self.say("No permission is waiting on the selected step", true);
                None
            }
            Action::OpenInbox => Some(RowAction::OpenInbox),
            Action::Approve | Action::Deny | Action::ProvideInput => {
                match (self.gate_target(), action) {
                    (Some((target, GateKind::Approval, _)), Action::Approve) => {
                        Some(RowAction::Approve(target))
                    }
                    (Some((target, GateKind::Approval, _)), Action::Deny) => {
                        Some(RowAction::Deny(target))
                    }
                    (Some((target, _, schema)), _) => Some(RowAction::Answer(target, schema)),
                    (None, _) if self.blocked_selection().is_some() => {
                        self.say(
                            "The step waits on a question: open its session (o) or the inbox",
                            true,
                        );
                        None
                    }
                    (None, _) => {
                        self.say("No gate is waiting here", true);
                        None
                    }
                }
            }
            Action::AbortTask => task.filter(|task| task.record.is_live()).map(|task| {
                RowAction::Abort(AbortTarget::Task {
                    run: run.clone(),
                    task: task.record.id,
                })
            }),
            Action::AbortRun => (snapshot.summary.status == RunStatus::Active)
                .then(|| RowAction::Abort(AbortTarget::Run { run: run.clone() })),
            Action::Retry => match task {
                Some(task)
                    if task
                        .record
                        .terminal_outcome()
                        .is_some_and(|o| !o.is_completed()) =>
                {
                    Some(RowAction::Retry(RetryTarget::Task {
                        run,
                        task: task.record.id,
                    }))
                }
                _ => snapshot
                    .summary
                    .status
                    .is_terminal()
                    .then(|| RowAction::Retry(RetryTarget::Run { run: run.clone() })),
            },
            Action::Detach => Some(RowAction::Detach(run)),
            Action::OpenSession => task
                .and_then(|task| task.child_session.clone())
                .map(RowAction::OpenSession),
            _ => None,
        };
        if let Some(row) = row {
            self.run_action(row, now);
        }
    }
}

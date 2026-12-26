//! The context one script execution's `wf.*` calls go through.
//!
//! The context is built from a snapshot of the script task's committed state: its children and
//! their outcomes, its memos and the run's documents. Calls are answered from that snapshot and
//! recorded; the task commits the recording once the execution ends. Nothing a call does is
//! durable until that commit, so an execution cut off by a crash leaves no trace and simply runs
//! again.
//!
//! Durable choices an execution makes are recorded as memos so every rerun repeats them: the
//! task each key names, the values `wf.now()` returned, and which child won a `wf.any` or failed
//! a `wf.all` first.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::rc::Rc;

use bcode_workflow_models::{JoinPolicy, StepKind, TaskError, TaskId, TaskOutcome};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

mod join;
mod record;

use self::join::{Resolution, resolve};
pub use self::record::{
    DocumentSet, DocumentView, Execution, NewChild, PendingAwait, Snapshot, Target,
};
use super::ScriptLimits;
use super::call::SpawnRequest;
use crate::hash::content_hash;
use crate::representation;

/// Memo name prefix recording which task (or scope) a key names, and the request's fingerprint.
pub const CLAIM_MEMO: &str = "script.child:";
/// Memo name prefix recording a `wf.now()` value by call position.
const NOW_MEMO: &str = "script.now:";
/// Memo name prefix recording a join's decisive member.
pub const JOIN_MEMO: &str = "script.join:";
/// The fingerprint of a `wf.map` function scope.
pub const SCOPE_FINGERPRINT: &str = "scope";
/// Longest author-chosen key.
const MAX_KEY_LEN: usize = 128;
/// Longest document id.
const MAX_DOCUMENT_ID_LEN: usize = 256;
/// Most log lines one execution keeps.
pub const MAX_LOG_LINES: usize = 1_000;
/// Longest log line kept, in bytes.
const MAX_LOG_LINE: usize = 4_096;

/// A script's reference to a child, a join of handles, or a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Handle(pub u32);

/// How a join of handles settles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Join {
    /// `wf.all`: every value in order, or the first failure, which aborts the rest.
    All,
    /// `wf.allSettled`: every outcome in order, once all have settled.
    AllSettled,
    /// `wf.any`: the first value, which aborts the rest, or a failure once all have failed.
    Any,
}

impl Join {
    const fn policy(self) -> JoinPolicy {
        match self {
            Self::All => JoinPolicy::FailFast,
            Self::AllSettled => JoinPolicy::AllSettled,
            Self::Any => JoinPolicy::Any,
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::AllSettled => "all_settled",
            Self::Any => "any",
        }
    }
}

/// A failure a `wf.*` call reports to the script, which the script may catch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptCallError {
    /// Stable machine-readable code, such as a failed child's error code or `aborted`.
    pub code: String,
    /// Human-readable description.
    pub message: String,
    /// The failed child's outcome status, such as `failed` or `aborted`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Structured detail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
}

impl ScriptCallError {
    /// An error with a code and message.
    #[must_use]
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            status: None,
            detail: None,
        }
    }

    fn invalid(message: impl Into<String>) -> Self {
        Self::new("invalid_call", message)
    }

    /// The error as JSON, the shape runtimes hand to scripts.
    #[must_use]
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    fn from_outcome(key: &str, outcome: &TaskOutcome) -> Self {
        let status = Some(outcome.status_name().to_owned());
        match outcome {
            TaskOutcome::Failed { error } | TaskOutcome::Faulted { error } => Self {
                code: error.code.clone(),
                message: format!("{key}: {}", error.message),
                status,
                detail: Some(json!({ "class": error.class, "detail": error.detail })),
            },
            TaskOutcome::Aborted { reason } => Self {
                code: "aborted".into(),
                message: format!(
                    "{key} was aborted{}",
                    reason
                        .as_ref()
                        .map(|reason| format!(": {reason}"))
                        .unwrap_or_default()
                ),
                status,
                detail: None,
            },
            TaskOutcome::Orphaned { reason } => Self {
                code: "orphaned".into(),
                message: format!("{key} was orphaned: {reason}"),
                status,
                detail: None,
            },
            TaskOutcome::Completed { .. } => Self::new("completed", key.to_owned()),
        }
    }
}

/// The result of awaiting a handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Awaited {
    /// The handle resolved to this value.
    Ready(Value),
    /// The handle failed.
    Failed(ScriptCallError),
    /// What the handle needs has not finished. The execution must stop awaiting here; the
    /// script runs again once it settles.
    Pending,
}

/// A log line's level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogLevel {
    /// Diagnostic detail.
    Debug,
    /// Progress.
    Info,
    /// Something unexpected.
    Warn,
    /// A failure.
    Error,
}

/// One log line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogLine {
    /// Its level.
    pub level: LogLevel,
    /// Its text.
    pub message: String,
}

#[derive(Debug, Clone, Deserialize)]
struct Claim {
    task: Option<TaskId>,
    fingerprint: String,
}

#[derive(Debug, Clone)]
enum ChildTarget {
    Target(Target),
    /// A key claimed without a task: a `wf.any` loser that was never created.
    Skipped,
}

#[derive(Debug, Clone)]
enum Entry {
    Child {
        key: String,
        target: ChildTarget,
    },
    Join {
        join: Join,
        members: Vec<usize>,
        key: String,
    },
    Value(Value),
}

impl Entry {
    fn key(&self) -> String {
        match self {
            Self::Child { key, .. } | Self::Join { key, .. } => key.clone(),
            Self::Value(value) => format!("value:{}", content_hash(value)),
        }
    }
}

struct Scope {
    prefix: String,
    next_ordinal: u32,
}

struct State {
    snapshot: Snapshot,
    scopes: Vec<Scope>,
    used: BTreeSet<String>,
    entries: Vec<Entry>,
    now_calls: u32,
    /// What the first await of this execution that found unfinished children awaited. From
    /// then on a branch of the script is parked while others may go on, so unkeyed calls would
    /// get ordinals that depend on which children have finished.
    parked_on: Option<String>,
    execution: Execution,
}

/// Mediates one script execution's `wf.*` calls. Clones share state.
///
/// A `wf.*` call that fails returns a [`ScriptCallError`] the runtime throws into the script.
/// After a call detects that a rerun diverged, or could diverge, from the run it reattaches to,
/// the context is **fatal**: every later call that returns a `Result` fails with the same
/// error, and the task fails however the script handles it.
#[derive(Clone)]
pub struct ScriptContext {
    state: Rc<RefCell<State>>,
}

impl std::fmt::Debug for ScriptContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScriptContext").finish_non_exhaustive()
    }
}

/// Why an author-chosen key is unusable, if it is.
fn key_problem(key: &str) -> Option<&'static str> {
    if key.is_empty() {
        Some("a key is not empty")
    } else if key.len() > MAX_KEY_LEN {
        Some("a key is at most 128 bytes")
    } else if key.starts_with('#') {
        Some("keys starting with # are reserved for ordinal keys")
    } else if key.contains(['/', '[', ']']) {
        Some("a key contains no /, [ or ]")
    } else if key.chars().any(char::is_control) {
        Some("a key contains no control characters")
    } else {
        None
    }
}

/// Read a `wf.map` body as a definition's `map` body is read, author shorthands included.
fn lower_body(body: &Value) -> Result<Value, ScriptCallError> {
    let tree = json!({
        "name": "script-map",
        "steps": [{ "key": "map", "kind": "map", "over": "items", "body": body }],
    });
    let document = representation::parse_value(tree).map_err(|diagnostics| {
        let messages: Vec<String> = diagnostics
            .into_iter()
            .map(|diagnostic| diagnostic.to_string())
            .collect();
        ScriptCallError::invalid(format!("wf.map body: {}", messages.join("; ")))
    })?;
    match document
        .workflow
        .steps
        .into_iter()
        .next()
        .map(|step| step.kind)
    {
        Some(StepKind::Map(map)) => Ok(serde_json::to_value(map.body).unwrap_or(Value::Null)),
        _ => Err(ScriptCallError::invalid(
            "wf.map body is not a step or block",
        )),
    }
}

fn truncate(text: &mut String, max: usize) {
    if text.len() > max {
        let mut cut = max;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
    }
}

impl ScriptContext {
    pub(crate) fn new(snapshot: Snapshot) -> Self {
        Self {
            state: Rc::new(RefCell::new(State {
                snapshot,
                scopes: vec![Scope {
                    prefix: String::new(),
                    next_ordinal: 0,
                }],
                used: BTreeSet::new(),
                entries: Vec::new(),
                now_calls: 0,
                parked_on: None,
                execution: Execution::default(),
            })),
        }
    }

    /// The script's input, `wf.input`.
    #[must_use]
    pub fn input(&self) -> Value {
        self.state.borrow().snapshot.input.clone()
    }

    /// The run's parameters, `wf.params`.
    #[must_use]
    pub fn params(&self) -> Value {
        self.state.borrow().snapshot.params.clone()
    }

    /// The limits this execution runs under.
    #[must_use]
    pub fn limits(&self) -> ScriptLimits {
        self.state.borrow().snapshot.limits
    }

    /// The error that made the context fatal, if any.
    #[must_use]
    pub fn fatal(&self) -> Option<ScriptCallError> {
        self.state
            .borrow()
            .execution
            .fatal
            .as_ref()
            .map(|error| ScriptCallError::new(error.code.clone(), error.message.clone()))
    }

    fn check_fatal(state: &State) -> Result<(), ScriptCallError> {
        state.execution.fatal.as_ref().map_or(Ok(()), |error| {
            Err(ScriptCallError::new(
                error.code.clone(),
                error.message.clone(),
            ))
        })
    }

    fn make_fatal(state: &mut State, code: &str, message: String) -> ScriptCallError {
        state.execution.fatal = Some(TaskError::terminal(code, message.clone()));
        ScriptCallError::new(code, message)
    }

    /// Allocate the full key for `what`, a call in the current scope.
    ///
    /// An unkeyed call gets the next ordinal of its scope, which is stable across reruns only
    /// while the calls before it are. Up to the first await that finds unfinished children,
    /// the execution's calls happen in an order fixed by the script, its input and the
    /// outcomes it has seen, all of which every rerun repeats. Past that point a branch of the
    /// script is parked while others can go on, and once its children finish, a rerun resumes
    /// it and its calls can come before theirs. An unkeyed call there is refused, fatally,
    /// with a diagnostic asking for a key: ordinals in concurrent branches cannot be made
    /// deterministic, because no runtime can tell which branch a call comes from.
    fn allocate(
        state: &mut State,
        key: Option<&str>,
        what: &str,
    ) -> Result<String, ScriptCallError> {
        if key.is_none()
            && let Some(parked) = state.parked_on.clone()
        {
            let message = format!(
                "the unkeyed {what} call ran while another part of the script waits on {parked}. \
                 Calls whose order can change between reruns, such as calls in concurrently \
                 running async functions, need explicit keys: pass a key option, such as \
                 {{ key: \"summary\" }}"
            );
            return Err(Self::make_fatal(state, "script_unkeyed_call", message));
        }
        let scope = state
            .scopes
            .last_mut()
            .expect("the root scope is never left");
        let local = if let Some(key) = key {
            if let Some(problem) = key_problem(key) {
                return Err(ScriptCallError::invalid(format!("key {key:?}: {problem}")));
            }
            key.to_owned()
        } else {
            let ordinal = scope.next_ordinal;
            scope.next_ordinal += 1;
            format!("#{ordinal}")
        };
        let full = format!("{}{local}", scope.prefix);
        if !state.used.insert(full.clone()) {
            return Err(ScriptCallError::new(
                "duplicate_key",
                format!("key {full:?} is used twice in one execution"),
            ));
        }
        Ok(full)
    }

    fn claim(state: &State, key: &str) -> Option<Claim> {
        state
            .snapshot
            .memos
            .get(&Execution::claim_name(key))
            .and_then(|value| serde_json::from_value(value.clone()).ok())
    }

    fn push(state: &mut State, entry: Entry) -> Handle {
        let index = u32::try_from(state.entries.len()).unwrap_or(u32::MAX);
        state.entries.push(entry);
        Handle(index)
    }

    /// `wf.agent`, `wf.step`, `wf.call`, `wf.map` with a definition body, `wf.wait` and
    /// `wf.sleep`: start a child, or attach to the child its key already names.
    ///
    /// # Errors
    ///
    /// * `invalid_call` for a request that cannot run, such as an unregistered step kind or an
    ///   unusable key; `duplicate_key` for a key used twice in one execution.
    /// * Fatal `script_call_mismatch` when the key names a child created for a different
    ///   request: the script's calls changed between executions.
    /// * Fatal `script_unkeyed_call` for an unkeyed call after a parked await, and fatal
    ///   `script_state_invalid` when the key names a task the script does not own.
    /// * The fatal error once fatal.
    pub fn spawn(&self, request: SpawnRequest) -> Result<Handle, ScriptCallError> {
        let mut state = self.state.borrow_mut();
        Self::check_fatal(&state)?;
        request
            .check(|kind| state.snapshot.kinds.contains(kind))
            .map_err(ScriptCallError::invalid)?;
        let what = format!("wf.{}", request.call.op());
        let key = Self::allocate(&mut state, request.key.as_deref(), &what)?;
        let fingerprint = request.fingerprint();
        let target = match Self::claim(&state, &key) {
            Some(claim) if claim.fingerprint != fingerprint => {
                let what = if claim.fingerprint == SCOPE_FINGERPRINT {
                    "a wf.map function's scope".to_owned()
                } else {
                    "a different request".to_owned()
                };
                let message = format!(
                    "the {} call keyed {key:?} does not match the earlier execution, where that key \
                     named {what}. A script must make the same wf calls in the same order on every \
                     run; give calls in concurrent branches explicit keys",
                    request.call.op(),
                );
                return Err(Self::make_fatal(
                    &mut state,
                    "script_call_mismatch",
                    message,
                ));
            }
            Some(Claim {
                task: Some(task), ..
            }) => {
                if !state.snapshot.children.contains_key(&task) {
                    let message = format!(
                        "key {key:?} names task {}, which this script does not own",
                        crate::models::task_label(task)
                    );
                    return Err(Self::make_fatal(
                        &mut state,
                        "script_state_invalid",
                        message,
                    ));
                }
                ChildTarget::Target(Target::Task(task))
            }
            Some(Claim { task: None, .. }) => ChildTarget::Skipped,
            None => {
                state.execution.spawned.push(NewChild {
                    key: key.clone(),
                    fingerprint,
                    request,
                    skipped: false,
                });
                ChildTarget::Target(Target::New(state.execution.spawned.len() - 1))
            }
        };
        Ok(Self::push(&mut state, Entry::Child { key, target }))
    }

    /// [`Self::spawn`] with the request as JSON, the shape runtimes receive from scripts.
    /// Unknown fields, including those in a `wf.map` body, are ignored.
    ///
    /// # Errors
    ///
    /// * `invalid_call` when `request` is not a valid [`SpawnRequest`], and as
    ///   [`Self::spawn`].
    pub fn spawn_value(&self, mut request: Value) -> Result<Handle, ScriptCallError> {
        if request.get("op").and_then(Value::as_str) == Some("map")
            && let Some(body) = request.get_mut("body")
        {
            *body = lower_body(body)?;
        }
        let request: SpawnRequest = serde_json::from_value(request)
            .map_err(|error| ScriptCallError::invalid(error.to_string()))?;
        self.spawn(request)
    }

    /// A handle that resolves to `value`, for a `wf.map` function that returns a plain value.
    #[must_use]
    pub fn value(&self, value: Value) -> Handle {
        let mut state = self.state.borrow_mut();
        Self::push(&mut state, Entry::Value(value))
    }

    /// `wf.all`, `wf.allSettled` and `wf.any`: a handle joining `handles`.
    ///
    /// # Errors
    ///
    /// * `invalid_call` for an unknown handle, and the fatal error once fatal.
    pub fn join(&self, handles: &[Handle], join: Join) -> Result<Handle, ScriptCallError> {
        let mut state = self.state.borrow_mut();
        Self::check_fatal(&state)?;
        let mut members = Vec::with_capacity(handles.len());
        let mut keys = Vec::with_capacity(handles.len());
        for handle in handles {
            let index = handle.0 as usize;
            let entry = state
                .entries
                .get(index)
                .ok_or_else(|| ScriptCallError::invalid(format!("unknown handle {}", handle.0)))?;
            keys.push(entry.key());
            members.push(index);
        }
        let key = format!("{}({})", join.name(), keys.join(","));
        Ok(Self::push(&mut state, Entry::Join { join, members, key }))
    }

    /// Await `handle`: its value, its failure, or [`Awaited::Pending`] when it needs children
    /// that have not finished, which the execution then waits on.
    ///
    /// # Errors
    ///
    /// * `invalid_call` for an unknown handle, and the fatal error once fatal.
    pub fn await_handle(&self, handle: Handle) -> Result<Awaited, ScriptCallError> {
        let mut state = self.state.borrow_mut();
        Self::check_fatal(&state)?;
        let index = handle.0 as usize;
        if index >= state.entries.len() {
            return Err(ScriptCallError::invalid(format!(
                "unknown handle {}",
                handle.0
            )));
        }
        Ok(match resolve(&mut state, index) {
            Resolution::Done(Ok(value)) => Awaited::Ready(value),
            Resolution::Done(Err(error)) => Awaited::Failed(error),
            Resolution::Pending {
                targets,
                policy,
                direct,
            } => {
                let policy = if direct { policy } else { JoinPolicy::Any };
                if state.parked_on.is_none() {
                    state.parked_on = Some(state.entries[index].key());
                }
                state
                    .execution
                    .awaits
                    .push(PendingAwait { targets, policy });
                Awaited::Pending
            }
        })
    }

    /// Open a `wf.map` function's scope in the current scope and return its key. Calls the
    /// function makes for element `i` are keyed under `<key>[i]/`.
    ///
    /// # Errors
    ///
    /// * As [`Self::spawn`] for the key; fatal `script_call_mismatch` when the key named a child
    ///   in an earlier execution.
    pub fn open_scope(&self, key: Option<&str>) -> Result<String, ScriptCallError> {
        let mut state = self.state.borrow_mut();
        Self::check_fatal(&state)?;
        let full = Self::allocate(&mut state, key, "wf.map")?;
        match Self::claim(&state, &full) {
            Some(claim) if claim.fingerprint != SCOPE_FINGERPRINT => {
                let message = format!(
                    "the wf.map function keyed {full:?} does not match the earlier execution, \
                     where that key named a child. A script must make the same wf calls in the \
                     same order on every run"
                );
                Err(Self::make_fatal(
                    &mut state,
                    "script_call_mismatch",
                    message,
                ))
            }
            Some(_) => Ok(full),
            None => {
                state.execution.scope_claims.push(full.clone());
                Ok(full)
            }
        }
    }

    /// Enter element `index` of the scope `scope` returned by [`Self::open_scope`].
    pub fn enter_scope(&self, scope: &str, index: usize) {
        self.state.borrow_mut().scopes.push(Scope {
            prefix: format!("{scope}[{index}]/"),
            next_ordinal: 0,
        });
    }

    /// Leave the innermost entered scope.
    pub fn leave_scope(&self) {
        let mut state = self.state.borrow_mut();
        if state.scopes.len() > 1 {
            state.scopes.pop();
        }
    }

    /// `wf.now()`: the engine clock in epoch milliseconds, recorded so every rerun reads the
    /// same values.
    ///
    /// An unkeyed call is recorded by its position among the execution's unkeyed calls, which
    /// is stable only while the execution's order is: up to the first await that finds
    /// unfinished children. After that, concurrently running branches can interleave
    /// differently on each rerun, so an unkeyed call is refused, fatally, as unkeyed `wf.*`
    /// calls are, and a keyed call (`wf.now({ key })`) is recorded under its key in the
    /// current scope.
    ///
    /// # Errors
    ///
    /// * `script_unkeyed_call` for an unkeyed call after a parked await; `invalid_call` for
    ///   an unusable key; the fatal error once fatal.
    pub fn now(&self, key: Option<&str>) -> Result<u64, ScriptCallError> {
        let mut state = self.state.borrow_mut();
        Self::check_fatal(&state)?;
        let name = if let Some(key) = key {
            if let Some(problem) = key_problem(key) {
                return Err(ScriptCallError::invalid(format!("key {key:?}: {problem}")));
            }
            let prefix = state
                .scopes
                .last()
                .map_or("", |scope| scope.prefix.as_str());
            format!("{NOW_MEMO}key:{prefix}{key}")
        } else {
            if let Some(parked) = state.parked_on.clone() {
                let message = format!(
                    "the unkeyed now call ran while another part of the script waits on \
                     {parked}. Its value would be recorded by position, which can change \
                     between reruns when branches run concurrently: pass a key, such as \
                     wf.now({{ key: \"finished\" }})"
                );
                return Err(Self::make_fatal(&mut state, "script_unkeyed_call", message));
            }
            let name = format!("{NOW_MEMO}{}", state.now_calls);
            state.now_calls += 1;
            name
        };
        if let Some(recorded) = state.snapshot.memos.get(&name).and_then(Value::as_u64) {
            return Ok(recorded);
        }
        if let Some((_, recorded)) = state
            .execution
            .memos
            .iter()
            .find(|(memo, _)| *memo == name)
            .and_then(|(memo, value)| value.as_u64().map(|value| (memo, value)))
        {
            return Ok(recorded);
        }
        let now = state.snapshot.now.millis();
        state.execution.memos.push((name, json!(now)));
        Ok(now)
    }

    /// `wf.log(...)`: record a line in the task's log. Lines past the per-execution bound are
    /// dropped, and long lines are truncated.
    pub fn log(&self, level: LogLevel, message: impl Into<String>) {
        let mut state = self.state.borrow_mut();
        if state.execution.logs.len() >= MAX_LOG_LINES {
            return;
        }
        let mut message = message.into();
        truncate(&mut message, MAX_LOG_LINE);
        state.execution.logs.push(LogLine { level, message });
    }

    fn check_document_id(id: &str) -> Result<(), ScriptCallError> {
        if id.is_empty() || id.len() > MAX_DOCUMENT_ID_LEN || id.starts_with("bcode.") {
            return Err(ScriptCallError::invalid(format!(
                "document id {id:?} must be 1 to {MAX_DOCUMENT_ID_LEN} bytes and not start with \
                 \"bcode.\""
            )));
        }
        Ok(())
    }

    /// `wf.document(id).get()`: a run document's value, including this execution's writes.
    ///
    /// # Errors
    ///
    /// * `invalid_call` for an unusable id, and the fatal error once fatal.
    pub fn document(&self, id: &str) -> Result<Option<Value>, ScriptCallError> {
        Self::check_document_id(id)?;
        let state = self.state.borrow();
        Self::check_fatal(&state)?;
        if let Some(write) = state.execution.documents.get(id) {
            return Ok(Some(write.value.clone()));
        }
        Ok(state
            .snapshot
            .documents
            .get(id)
            .map(|document| document.value.clone()))
    }

    /// `wf.document(id).set(value)`: write a run document when the execution commits. The write
    /// fails the commit if another writer changed the document first.
    ///
    /// # Errors
    ///
    /// * `invalid_call` for an unusable id, and the fatal error once fatal.
    pub fn set_document(&self, id: &str, value: Value) -> Result<(), ScriptCallError> {
        Self::check_document_id(id)?;
        let mut state = self.state.borrow_mut();
        Self::check_fatal(&state)?;
        let base = state.snapshot.documents.get(id).cloned();
        state
            .execution
            .documents
            .insert(id.to_owned(), DocumentSet { base, value });
        Ok(())
    }

    /// End the execution and take what it recorded.
    pub(crate) fn take(&self) -> Execution {
        std::mem::take(&mut self.state.borrow_mut().execution)
    }
}

#[cfg(test)]
mod tests;

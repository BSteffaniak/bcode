#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Requests and responses of the bcode workflow service.
//!
//! The workflow plugin (`bcode.workflow`) hosts the durable workflow engine in the daemon and
//! serves it as [`WORKFLOW_SERVICE_INTERFACE_ID`]. Every operation takes one JSON request and
//! returns one JSON response; the operation names are in [`op`]. Errors carry one of the
//! codes in [`error`].
//!
//! # Watching
//!
//! Plugin services answer requests; they do not push. Live views are long polls with a cursor:
//!
//! * [`WatchRunRequest`] waits until a run has commits after `after_seq` and returns them
//!   (bounded) with a fresh [`RunSnapshot`];
//! * [`WatchRunsRequest`] and [`WatchCatalogRequest`] wait until the run list or catalog
//!   revision differs from `after_revision` and return the new value.
//!
//! A watch returns at its deadline with nothing new (`snapshot: None`); the caller asks again
//! with the same cursor. Waits are clamped to [`MAX_WATCH_WAIT_MS`] so that a client's request
//! timeout and daemon shutdown are never held up by a watch.
//!
//! Payload types come from `bcode_workflow_models` (durable records and definitions) and
//! `bcode_workflow_ui_models` (snapshots and control targets), re-exported as [`workflow`] and
//! [`ui`].
//!
//! [`person`] converts a blocked agent step's pending permissions and questions into the
//! [`ui::PersonRequest`]s that clients show, named as the inbox names them.

pub mod person;

/// What a run's agents will likely ask about, shown before launch.
pub use bcode_workflow_ui_models::approvals;

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use bcode_workflow_models as workflow;
pub use bcode_workflow_ui_models as ui;

use crate::ui::{AbortTarget, CatalogSnapshot, RetryTarget, RunList, RunSnapshot, SignalTarget};
use crate::workflow::{
    BindingId, Commit, Diagnostic, PlanEdit, RunId, RunStatus, SignalDelivery, Timestamp,
    TriggerEventOutcome, TriggerStatus, Workflow,
};

/// The workflow plugin's identity.
pub const WORKFLOW_PLUGIN_ID: &str = "bcode.workflow";

/// The versioned workflow service interface.
pub const WORKFLOW_SERVICE_INTERFACE_ID: &str = "bcode.workflow/v1";

/// The TUI surface kind of the workflow UI, which `/workflows` opens and other plugins may
/// open through a command effect.
pub const SURFACE_KIND: &str = "workflows";

/// Option of [`SURFACE_KIND`] naming a catalog entry to launch or a run to open.
pub const SURFACE_TARGET_OPTION: &str = "target";

/// The longest a watch waits before answering with nothing new, in milliseconds.
pub const MAX_WATCH_WAIT_MS: u64 = 10_000;

/// The most commits one [`WatchRunResponse`] carries.
pub const MAX_WATCH_COMMITS: usize = 256;

/// The most runs one run list holds.
pub const MAX_RUN_LIST: u32 = 500;

/// Operation names of [`WORKFLOW_SERVICE_INTERFACE_ID`].
pub mod op {
    /// [`CatalogRequest`](crate::CatalogRequest) → [`CatalogResponse`](crate::CatalogResponse).
    pub const CATALOG: &str = "catalog";
    /// [`WatchCatalogRequest`](crate::WatchCatalogRequest) →
    /// [`WatchCatalogResponse`](crate::WatchCatalogResponse).
    pub const WATCH_CATALOG: &str = "catalog.watch";
    /// [`ValidateRequest`](crate::ValidateRequest) →
    /// [`ValidateResponse`](crate::ValidateResponse).
    pub const VALIDATE: &str = "validate";
    /// [`SaveDefinitionRequest`](crate::SaveDefinitionRequest) →
    /// [`SaveDefinitionResponse`](crate::SaveDefinitionResponse).
    pub const SAVE_DEFINITION: &str = "definition.save";
    /// [`StartRunRequest`](crate::StartRunRequest) →
    /// [`StartRunResponse`](crate::StartRunResponse).
    pub const START: &str = "run.start";
    /// [`InspectRunRequest`](crate::InspectRunRequest) →
    /// [`RunSnapshot`](crate::ui::RunSnapshot).
    pub const INSPECT: &str = "run.inspect";
    /// [`WatchRunRequest`](crate::WatchRunRequest) →
    /// [`WatchRunResponse`](crate::WatchRunResponse).
    pub const WATCH_RUN: &str = "run.watch";
    /// [`ListRunsRequest`](crate::ListRunsRequest) →
    /// [`RunListResponse`](crate::RunListResponse).
    pub const LIST_RUNS: &str = "runs.list";
    /// [`WatchRunsRequest`](crate::WatchRunsRequest) →
    /// [`WatchRunsResponse`](crate::WatchRunsResponse).
    pub const WATCH_RUNS: &str = "runs.watch";
    /// [`AbortRequest`](crate::AbortRequest) → [`Done`](crate::Done).
    pub const ABORT: &str = "run.abort";
    /// [`SignalRequest`](crate::SignalRequest) → [`SignalResponse`](crate::SignalResponse).
    pub const SIGNAL: &str = "run.signal";
    /// [`RetryRequest`](crate::RetryRequest) → [`RetryResponse`](crate::RetryResponse).
    pub const RETRY: &str = "run.retry";
    /// [`DetachRequest`](crate::DetachRequest) → [`Done`](crate::Done).
    pub const DETACH: &str = "run.detach";
    /// [`EditPlanRequest`](crate::EditPlanRequest) → [`Done`](crate::Done).
    pub const EDIT_PLAN: &str = "run.edit_plan";
    /// [`TriggerStatusRequest`](crate::TriggerStatusRequest) →
    /// [`TriggerStatusResponse`](crate::TriggerStatusResponse).
    pub const TRIGGER_STATUS: &str = "triggers.status";
    /// [`EmitTriggerEventRequest`](crate::EmitTriggerEventRequest) →
    /// [`EmitTriggerEventResponse`](crate::EmitTriggerEventResponse).
    pub const EMIT_TRIGGER_EVENT: &str = "triggers.emit";
    /// [`SessionGlanceRequest`](crate::SessionGlanceRequest) →
    /// [`SessionGlance`](crate::ui::SessionGlance).
    pub const SESSION_GLANCE: &str = "session.glance";
    /// [`PreviewApprovalsRequest`](crate::approvals::PreviewApprovalsRequest) →
    /// [`ApprovalPreview`](crate::approvals::ApprovalPreview). Read-only; grants nothing.
    pub const PREVIEW_APPROVALS: &str = "run.preview_approvals";
}

/// Error codes of the workflow service.
pub mod error {
    /// The request payload did not decode.
    pub const INVALID_REQUEST: &str = "invalid_request";
    /// The request was understood and refused: an invalid definition or input, an unknown
    /// target, a plan edit touching started work.
    pub const REJECTED: &str = "rejected";
    /// The named run, definition or binding does not exist.
    pub const NOT_FOUND: &str = "not_found";
    /// The operation needs the run's lease, which another daemon holds.
    pub const NOT_OWNER: &str = "not_owner";
    /// The engine is not running in this process (it is starting, stopping or disabled).
    pub const UNAVAILABLE: &str = "unavailable";
    /// The operation is not part of this interface.
    pub const UNSUPPORTED_OPERATION: &str = "unsupported_operation";
    /// Anything else, such as a storage failure.
    pub const FAILED: &str = "failed";
}

/// An empty success response.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Done {}

/// The definition catalog as seen from one workspace.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogRequest {
    /// The workspace whose `.bcode/workflows` and `workflows` roots are scanned; only the
    /// configured, user and plugin sources when absent. Must be absolute.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<PathBuf>,
}

/// The discovered catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogResponse {
    /// Changes whenever the snapshot does.
    pub revision: String,
    /// The catalog and the roots it was discovered from.
    pub snapshot: CatalogSnapshot,
}

/// Wait for the catalog to change.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchCatalogRequest {
    /// As [`CatalogRequest::workspace`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<PathBuf>,
    /// The revision the caller has; answer at once when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_revision: Option<String>,
    /// How long to wait for a change, clamped to [`MAX_WATCH_WAIT_MS`].
    #[serde(default)]
    pub wait_ms: u64,
}

/// The catalog when it changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchCatalogResponse {
    /// The current revision.
    pub revision: String,
    /// The catalog, when its revision differs from the caller's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<CatalogSnapshot>,
}

/// Check a definition file without registering it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidateRequest {
    /// The file, absolute.
    pub path: PathBuf,
}

/// What validation found.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidateResponse {
    /// Every finding; empty when the definition is valid.
    pub diagnostics: Vec<Diagnostic>,
}

/// Write a definition to disk as TOML.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SaveDefinitionRequest {
    /// Where to write, absolute. When absent the file is
    /// `<workspace>/.bcode/workflows/<name>.workflow.toml`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    /// The workspace a pathless save goes to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<PathBuf>,
    /// The definition.
    pub workflow: Workflow,
}

/// Where a definition was written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SaveDefinitionResponse {
    /// The file.
    pub path: PathBuf,
}

/// Start a run of a catalog entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartRunRequest {
    /// The catalog entry's name (`<package>/<export>` for a package export).
    pub definition: String,
    /// The run input.
    #[serde(default)]
    pub input: Value,
    /// The definition parameters.
    #[serde(default)]
    pub params: Value,
    /// The workspace the catalog is resolved in and the run's steps work in. Must be absolute.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<PathBuf>,
    /// The session to associate the run with. Agent steps start their sessions as its
    /// children.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// Resubmitting with the same key returns the existing run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    /// Exact tool names the person launching the run pre-approved for its agent steps' turns:
    /// those tools do not ask in this run's agent sessions, where the agent policy would
    /// otherwise ask. Never set it without the person choosing it; see
    /// [`op::PREVIEW_APPROVALS`] for what to show them first. Child runs, retries and
    /// continuations do not inherit it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pre_approved_tools: Vec<String>,
    /// The launching client's model selection, as a secret-free recipe. The run's agent
    /// steps act with it, resolving credentials again for every turn; without it they use the
    /// daemon's configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_recipe: Option<Box<bcode_session_models::SubmissionExecutionDescriptor>>,
}

/// Who a run acts for, stored as the run's opaque launch context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunLaunchContext {
    /// The representation's version; this build reads [`RunLaunchContext::VERSION`].
    pub version: u32,
    /// The launching client's model selection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_recipe: Option<Box<bcode_session_models::SubmissionExecutionDescriptor>>,
}

impl RunLaunchContext {
    /// The version this build writes and reads.
    pub const VERSION: u32 = 1;

    /// A launch context acting with `recipe`.
    #[must_use]
    pub const fn new(
        recipe: Option<Box<bcode_session_models::SubmissionExecutionDescriptor>>,
    ) -> Self {
        Self {
            version: Self::VERSION,
            execution_recipe: recipe,
        }
    }
}

impl StartRunRequest {
    /// Start `definition` with `input` and nothing else set.
    #[must_use]
    pub fn new(definition: impl Into<String>, input: Value) -> Self {
        Self {
            definition: definition.into(),
            input,
            params: Value::Null,
            workspace: None,
            session: None,
            idempotency_key: None,
            pre_approved_tools: Vec::new(),
            execution_recipe: None,
        }
    }
}

/// The started run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartRunResponse {
    /// The run.
    pub run_id: RunId,
    /// Whether the idempotency key named a run that already existed.
    #[serde(default)]
    pub existing: bool,
}

/// Read one run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InspectRunRequest {
    /// The run.
    pub run: RunId,
}

/// Wait for a run's next commits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchRunRequest {
    /// The run.
    pub run: RunId,
    /// The newest commit the caller has seen; answer at once with a snapshot when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_seq: Option<u64>,
    /// How long to wait for a commit, clamped to [`MAX_WATCH_WAIT_MS`].
    #[serde(default)]
    pub wait_ms: u64,
}

/// A run's commits after the caller's cursor, and its state at the newest of them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchRunResponse {
    /// The run's newest commit; the next request's `after_seq`.
    pub head_seq: u64,
    /// Commits after the caller's cursor, oldest first, at most [`MAX_WATCH_COMMITS`]. Empty
    /// for a request without a cursor.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commits: Vec<Commit>,
    /// Whether more commits followed those returned.
    #[serde(default)]
    pub more_commits: bool,
    /// The run at `head_seq`; absent when nothing was committed before the deadline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<Box<RunSnapshot>>,
}

/// List runs, newest first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListRunsRequest {
    /// Only runs with this status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<RunStatus>,
    /// At most this many, capped at [`MAX_RUN_LIST`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Only runs older than this position: the previous page's [`RunListResponse::next`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<RunListCursor>,
}

/// A position in the newest-first run list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunListCursor {
    /// The admission time of the last run listed.
    pub created_at: Timestamp,
    /// The last run listed.
    pub run: RunId,
}

/// The run list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunListResponse {
    /// Changes whenever the list does.
    pub revision: String,
    /// The runs, newest first.
    pub list: RunList,
    /// Where the next page starts, when older runs may follow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<RunListCursor>,
}

/// Wait for the run list to change.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchRunsRequest {
    /// Which runs.
    #[serde(flatten)]
    pub query: ListRunsRequest,
    /// The revision the caller has; answer at once when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_revision: Option<String>,
    /// How long to wait for a change, clamped to [`MAX_WATCH_WAIT_MS`].
    #[serde(default)]
    pub wait_ms: u64,
}

/// The run list when it changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchRunsResponse {
    /// The current revision.
    pub revision: String,
    /// The runs, when the revision differs from the caller's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list: Option<RunList>,
}

/// Request an abort. Needs no lease.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbortRequest {
    /// A run or one task.
    pub target: AbortTarget,
    /// Why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Deliver a signal to a task, or to the live task of a step. Needs no lease.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignalRequest {
    /// Where.
    pub target: SignalTarget,
    /// The value.
    #[serde(default)]
    pub value: Value,
}

/// What a signal delivery did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignalResponse {
    /// The outcome.
    pub delivery: SignalDelivery,
}

/// Retry a run or a failed task.
///
/// Either way a new run of the same pinned definition starts with the original run's input and
/// session; the original run is left as it ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetryRequest {
    /// What failed.
    pub target: RetryTarget,
}

/// The run that carries a retry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetryResponse {
    /// The new run.
    pub run_id: RunId,
}

/// Remove a run's session association. Needs no lease and changes nothing else.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetachRequest {
    /// The run.
    pub run: RunId,
}

/// Glance at an agent step's child session: its activity and latest messages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionGlanceRequest {
    /// The session.
    pub session: String,
}

/// Edit steps of a run that have not started. Needs the run's lease, so only the daemon
/// driving the run accepts it; others answer [`error::NOT_OWNER`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditPlanRequest {
    /// The run.
    pub run: RunId,
    /// The edit.
    pub edit: PlanEdit,
}

/// Every trigger binding's status on the answering daemon.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerStatusRequest {}

/// Trigger binding statuses.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerStatusResponse {
    /// One per registered binding, by identity.
    pub bindings: Vec<TriggerStatus>,
}

/// Emit a named external event, as `bcode workflows signal <name>` does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmitTriggerEventRequest {
    /// A signal name, reaching every `signal` binding with that name, or one binding's
    /// identity (`<workflow>#<binding>`).
    pub target: String,
    /// The event's identity; emitting it again returns the run it started. The service
    /// generates one when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_id: Option<String>,
    /// The event payload.
    #[serde(default)]
    pub payload: Value,
}

/// What an emitted event did on one binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmittedTriggerEvent {
    /// The binding.
    pub binding: BindingId,
    /// What happened.
    pub outcome: TriggerEventOutcome,
}

/// What an emitted event did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmitTriggerEventResponse {
    /// The event's identity.
    pub event_id: String,
    /// One entry per binding reached.
    pub emitted: Vec<EmittedTriggerEvent>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::TaskTarget;
    use crate::workflow::{SignalKey, TaskId};

    #[test]
    fn requests_round_trip_through_json() {
        let request = SignalRequest {
            target: SignalTarget {
                run: RunId::new("run-1"),
                task: TaskTarget::Task(TaskId(3)),
                key: SignalKey::new("approval", "approve"),
            },
            value: serde_json::json!({ "approved": true }),
        };
        let text = serde_json::to_string(&request).unwrap();
        assert_eq!(
            serde_json::from_str::<SignalRequest>(&text).unwrap(),
            request
        );

        let watch: WatchRunsRequest =
            serde_json::from_str(r#"{"status":"active","wait_ms":5}"#).unwrap();
        assert_eq!(watch.query.status, Some(RunStatus::Active));
        assert_eq!(watch.wait_ms, 5);
    }

    #[test]
    fn optional_fields_default() {
        let start: StartRunRequest = serde_json::from_str(r#"{"definition":"hello"}"#).unwrap();
        assert_eq!(start, StartRunRequest::new("hello", Value::Null));
        let emit: EmitTriggerEventRequest = serde_json::from_str(r#"{"target":"deploy"}"#).unwrap();
        assert_eq!(emit.event_id, None);
        assert_eq!(emit.payload, Value::Null);
    }
}

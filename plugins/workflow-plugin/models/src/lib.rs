#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! The bcode workflow service contract.
//!
//! The workflow plugin (`bcode.workflow`) hosts the durable workflow engine in the daemon and
//! serves it as `workflow/v1`, declared in `bpdl/workflow.bpdl` and generated into
//! [`contract`]: callers name an operation by its generated endpoint
//! (`contract::client::StartRunEndpoint`, ...) and exchange checked frames. Errors carry one of
//! the codes in [`error`].
//!
//! # Watching
//!
//! Plugin services answer requests; they do not push. Live views are long polls with a cursor:
//!
//! * [`WatchRunRequest`] waits until a run has commits after `after_seq` and returns them
//!   (bounded) with a fresh [`ui::RunSnapshot`]. `head_seq` as the next cursor skips the
//!   commits that `more_commits` reports; to read them, use the last returned commit's `seq`;
//! * [`WatchRunsRequest`] and [`WatchCatalogRequest`] wait until the run list or catalog
//!   revision differs from `after_revision` and return the new value.
//!
//! A watch returns at its deadline with nothing new (`snapshot: None`, or `list: None` for the
//! run list); the caller asks again with the same cursor. Waits are clamped to
//! [`MAX_WATCH_WAIT_MS`] so that a client's default request timeout and daemon shutdown are
//! never held up by a watch. A client configured with a shorter request timeout must raise it
//! or ask for a shorter wait.
//!
//! Payload types come from `bcode_workflow_models` (durable records; definitions travel as
//! their canonical JSON) and `bcode_workflow_ui_models` (snapshots and control targets),
//! re-exported as [`workflow`] and [`ui`]; both are generated from the BPDL packages this
//! contract imports.
//!
//! [`person`] converts a blocked agent step's pending permissions and questions into the
//! [`ui::PersonRequest`]s that clients show, named as the inbox names them.

pub mod person;

/// What a run's agents will likely ask about, shown before launch.
pub use bcode_workflow_ui_models::approvals;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use bcode_workflow_models as workflow;
pub use bcode_workflow_ui_models as ui;

/// The workflow service contract generated from `bpdl/workflow.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/workflow.rs"));
}

/// Interface identity, operations and endpoints of `workflow/v1`.
pub use bpdl::workflow as contract;
/// The requests and responses of `workflow/v1`.
pub use bpdl::workflow::{
    AbortRequest, CatalogRequest, CatalogResponse, DetachRequest, EditPlanRequest,
    EmitTriggerEventRequest, EmitTriggerEventResponse, EmittedTriggerEvent, InspectRunRequest,
    ListRunsRequest, RetryRequest, RetryResponse, RunListCursor, RunListResponse,
    SaveDefinitionRequest, SaveDefinitionResponse, SessionGlanceRequest, SignalRequest,
    SignalResponse, StartRunRequest, StartRunResponse, TriggerStatusResponse, ValidateRequest,
    ValidateResponse, WatchCatalogRequest, WatchCatalogResponse, WatchRunRequest, WatchRunResponse,
    WatchRunsRequest, WatchRunsResponse,
};

/// The workflow plugin's identity.
pub const WORKFLOW_PLUGIN_ID: &str = "bcode.workflow";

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

/// Error codes of the workflow service.
pub mod error {
    /// The request payload did not decode.
    pub const INVALID_REQUEST: &str = "invalid_request";
    /// The request was understood and refused: an invalid definition or input, a plan edit
    /// touching started work.
    pub const REJECTED: &str = "rejected";
    /// The named run, task, definition, binding or file does not exist.
    pub const NOT_FOUND: &str = "not_found";
    /// The operation needs the run's lease, which the answering daemon does not hold.
    pub const NOT_OWNER: &str = "not_owner";
    /// The engine is not running in this process (it is starting, stopped, disabled or failed
    /// to start).
    pub const UNAVAILABLE: &str = "unavailable";
    /// The operation is not part of this interface.
    pub const UNSUPPORTED_OPERATION: &str = "unsupported_operation";
    /// Anything else, such as a storage failure.
    pub const FAILED: &str = "failed";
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

    /// Act with the launching client's model selection `recipe`.
    #[must_use]
    pub fn with_execution_recipe(
        mut self,
        recipe: &bcode_session_models::SubmissionExecutionDescriptor,
    ) -> Self {
        self.execution_recipe = serde_json::to_value(recipe).ok();
        self
    }

    /// The launching client's model selection, when the request names one.
    ///
    /// # Errors
    ///
    /// * The request's recipe is not a model selection.
    pub fn execution_recipe(
        &self,
    ) -> Result<Option<bcode_session_models::SubmissionExecutionDescriptor>, serde_json::Error>
    {
        self.execution_recipe
            .clone()
            .map(serde_json::from_value)
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::{SignalTarget, TaskTarget};
    use crate::workflow::{RunId, RunStatus, SignalKey, TaskId};

    #[test]
    fn requests_round_trip_through_checked_frames() {
        let request = SignalRequest {
            target: SignalTarget {
                run: RunId::new("run-1"),
                task: TaskTarget::Task(TaskId(3)),
                key: SignalKey::new("approval", "approve"),
            },
            value: serde_json::json!({ "approved": true }),
        };
        let call = contract::client::SignalRequest {
            request: request.clone(),
        };
        let frame =
            bmux_plugin_sdk::encode_service_message(&call).expect("a signal request encodes");
        let decoded: contract::client::SignalRequest =
            bmux_plugin_sdk::decode_service_message(&frame).expect("the frame decodes");
        assert_eq!(decoded.request, request);

        let watch: WatchRunsRequest =
            serde_json::from_str(r#"{"query":{"status":"active"},"wait_ms":5}"#).unwrap();
        assert_eq!(watch.query.status, Some(RunStatus::Active));
        assert_eq!(watch.wait_ms, 5);
    }

    #[test]
    fn optional_fields_default() {
        let start: StartRunRequest = serde_json::from_str(r#"{"definition":"hello"}"#).unwrap();
        assert_eq!(start, StartRunRequest::new("hello", Value::Null));
        assert_eq!(start.execution_recipe().unwrap(), None);
        let emit: EmitTriggerEventRequest = serde_json::from_str(r#"{"target":"deploy"}"#).unwrap();
        assert_eq!(emit.event_id, None);
        assert_eq!(emit.payload, Value::Null);
    }
}

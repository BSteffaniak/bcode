//! The plugin contracts through which plugins extend the workflow engine.
//!
//! Each contract is a versioned plugin service interface. A plugin declares the interface in its
//! manifest (`[[services]] interface_id = ...`), so only enabled plugins provide it, and answers
//! the operations below. The engine host forwards every call through the plugin runtime like any
//! other service call; no Rust type or callback crosses the boundary.
//!
//! * [`step`] (`workflow-step/v1`, declared in BPDL): step kinds run as `<namespace>.<op>`
//!   tasks. `describe` returns a [`StepKindsDescription`]; `run` runs one phase of one task and
//!   returns a [`StepRunResponse`]; `abort` tells the plugin that a task whose work may still
//!   run was aborted.
//! * [`TRIGGER_INTERFACE_ID`]: trigger kinds. [`OP_DESCRIBE`] returns a
//!   [`TriggerKindsDescription`]; [`OP_POLL_TRIGGER`] asks for the events after a cursor and
//!   returns a [`TriggerPollResponse`]. The plugin holds no durable state: the engine owns the
//!   cursor and advances it atomically with each admitted run.
//! * [`RUNTIME_INTERFACE_ID`]: script runtimes. [`OP_DESCRIBE`] returns a
//!   [`RuntimeDescription`]. The interface makes a runtime plugin discoverable, enableable and
//!   versioned; the runtime itself runs in the host process, because a script calls back into
//!   the engine on every `wf.*` call.
//! * [`TEMPLATE_INTERFACE_ID`]: workflow templates. [`OP_DESCRIBE`] returns a
//!   [`TemplatesDescription`] holding each template's source text, which the host parses like a
//!   definition file and catalogs after every discovery root.
//!
//! # Compatibility
//!
//! * The interface identifier carries the contract version. Additive changes keep it.
//! * Both sides tolerate unknown fields. Absent optional fields take their documented defaults.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Format, Schema, TriggerEvent};

/// The generated endpoint identity a caller names a contract operation by.
pub use bmux_plugin_sdk::TypedServiceEndpoint;

/// Interface identity, operations and endpoints of `workflow-step/v1`: plugin step kinds.
pub use crate::bpdl::workflow_step as step;
pub use crate::bpdl::workflow_step::{
    EffectClass, FailureClass, StepAbortRequest, StepKindDescriptor, StepKindsDescription,
    StepRunRequest, StepRunResponse,
};

/// Plugin-contributed trigger kinds.
pub const TRIGGER_INTERFACE_ID: &str = "bcode.workflow-trigger/v1";
/// Plugin-contributed script runtimes.
pub const RUNTIME_INTERFACE_ID: &str = "bcode.workflow-runtime/v1";
/// Plugin-contributed workflow templates.
pub const TEMPLATE_INTERFACE_ID: &str = "bcode.workflow-template/v1";
/// The version every contract here implements.
pub const CONTRACT_VERSION: u32 = 1;

/// Describe what the plugin contributes under the interface. The request payload is an empty
/// object.
pub const OP_DESCRIBE: &str = "describe";
/// Ask a trigger for its events after a cursor. Request [`TriggerPollRequest`], response
/// [`TriggerPollResponse`].
pub const OP_POLL_TRIGGER: &str = "poll";
/// The failure code a step answers a resumed phase with when its handle is unknown.
///
/// That is a [`StepRunResponse::Pending`] handle the plugin no longer knows, as when a restart
/// lost the work the handle named. The engine reruns the step from its start when its effect class allows it (`pure` and
/// `idempotent`) and otherwise fails the task as `interrupted`, never repeating an unsafe
/// effect.
pub const HANDLE_UNKNOWN_CODE: &str = "handle_unknown";

impl StepKindDescriptor {
    /// The task kind's name: `<namespace>.<op>`.
    #[must_use]
    pub fn kind(&self) -> String {
        format!("{}.{}", self.namespace, self.op)
    }
}

/// The trigger kinds a plugin contributes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerKindsDescription {
    /// The contract version the plugin implements; [`CONTRACT_VERSION`].
    #[serde(default = "contract_version")]
    pub contract_version: u32,
    /// The kinds.
    #[serde(default)]
    pub kinds: Vec<TriggerKindDescriptor>,
}

/// One plugin trigger kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerKindDescriptor {
    /// The identifier bindings name, such as `git.commit`.
    pub kind: String,
    /// The kind's own version, for diagnostics.
    #[serde(default = "contract_version")]
    pub version: u32,
    /// What produces events, for catalogs and authoring.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Schema a binding's `config` must match. A binding without `config` is checked as an empty
    /// object. Absent accepts any object.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<Schema>,
}

/// Ask a trigger for the events after `cursor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerPollRequest {
    /// The trigger kind.
    pub kind: String,
    /// The binding's identity, `<workflow>#<binding>`. Stable across restarts and daemons.
    pub binding: String,
    /// The binding's configuration.
    #[serde(default)]
    pub config: Value,
    /// The binding's durable cursor: the `cursor_after` of the last admitted event or the last
    /// [`TriggerPollResponse::cursor`]. Absent on the binding's first poll.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<Value>,
    /// How long the plugin may wait for an event before answering with none.
    #[serde(default)]
    pub wait_ms: u64,
    /// Most events to return.
    #[serde(default = "default_max_events")]
    pub max_events: u32,
}

/// The events after a cursor.
///
/// Events are admitted in order, each atomically with its `cursor_after`. An event must have the
/// same `event_id` however often it is produced, so an event produced again after a crash finds
/// its existing run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerPollResponse {
    /// New events, oldest first.
    #[serde(default)]
    pub events: Vec<TriggerEvent>,
    /// A cursor to store without admitting anything, applied after `events`, such as the
    /// starting position on a binding's first poll.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<Value>,
    /// Wait this long before polling again; immediately when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
    /// The trigger will produce nothing more.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub finished: bool,
}

/// A script runtime a plugin provides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeDescription {
    /// The contract version the plugin implements; [`CONTRACT_VERSION`].
    #[serde(default = "contract_version")]
    pub contract_version: u32,
    /// The language identifier `script` steps name, such as `js`.
    pub language: String,
    /// File extensions the runtime reads, without the dot.
    #[serde(default)]
    pub extensions: Vec<String>,
    /// The runtime's own version, for diagnostics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// The workflow templates a plugin contributes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TemplatesDescription {
    /// The contract version the plugin implements; [`CONTRACT_VERSION`].
    #[serde(default = "contract_version")]
    pub contract_version: u32,
    /// The templates.
    #[serde(default)]
    pub templates: Vec<TemplateDescriptor>,
}

/// One template: a definition in one of the file formats, read exactly like a definition file.
/// It must declare a `params` schema to be runnable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TemplateDescriptor {
    /// The format `source` is written in.
    pub format: Format,
    /// The definition's text.
    pub source: String,
}

/// The service error code a trigger or step reports for configuration it cannot use. A trigger
/// binding reporting it is stopped instead of restarted; a step reporting it fails terminally.
pub const INVALID_CONFIG_CODE: &str = "invalid_config";

const fn contract_version() -> u32 {
    CONTRACT_VERSION
}

const fn default_max_events() -> u32 {
    64
}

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
//! * [`trigger`] (`workflow-trigger/v1`, declared in BPDL): trigger kinds. `describe` returns
//!   a [`TriggerKindsDescription`]; `poll` asks for the events after a cursor and returns a
//!   [`TriggerPollResponse`]. The plugin holds no durable state: the engine owns the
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

use crate::Format;

/// The generated endpoint identity a caller names a contract operation by.
pub use bmux_plugin_sdk::TypedServiceEndpoint;

/// Interface identity, operations and endpoints of `workflow-trigger/v1`: plugin trigger kinds.
pub use crate::bpdl::workflow_trigger as trigger;
pub use crate::bpdl::workflow_trigger::{
    TriggerEvent, TriggerKindDescriptor, TriggerKindsDescription, TriggerPollRequest,
    TriggerPollResponse,
};

/// Interface identity, operations and endpoints of `workflow-step/v1`: plugin step kinds.
pub use crate::bpdl::workflow_step as step;
pub use crate::bpdl::workflow_step::{
    EffectClass, FailureClass, StepAbortRequest, StepKindDescriptor, StepKindsDescription,
    StepRunRequest, StepRunResponse,
};

/// Plugin-contributed script runtimes.
pub const RUNTIME_INTERFACE_ID: &str = "bcode.workflow-runtime/v1";
/// Plugin-contributed workflow templates.
pub const TEMPLATE_INTERFACE_ID: &str = "bcode.workflow-template/v1";
/// The version every contract here implements.
pub const CONTRACT_VERSION: u32 = 1;

/// Describe what the plugin contributes under the interface. The request payload is an empty
/// object.
pub const OP_DESCRIBE: &str = "describe";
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

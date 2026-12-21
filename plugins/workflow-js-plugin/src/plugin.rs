//! The plugin face of the runtime: its `workflow-runtime/v1` service.

use bcode_workflow::plugin::{LinkedRuntime, runtime_description};
use bcode_workflow_models::contract::runtime::{self as contract, RuntimeDescription};
use bmux_plugin_sdk::author::{Call, Declarations, Plugin, Result};

use crate::{JsRuntime, runtime};

/// The plugin's identity.
pub const PLUGIN_ID: &str = "bcode.workflow-js";

/// The runtime plugin. Its only service describes the runtime; while the plugin is enabled the
/// workflow host runs the runtime it links in, from [`linked_runtime`].
#[derive(Debug, Default)]
pub struct JsRuntimePlugin;

impl Plugin for JsRuntimePlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn contract::v1::WorkflowRuntime>();
    }
}

impl contract::v1::WorkflowRuntime for JsRuntimePlugin {
    fn describe(&self, _cx: &Call) -> impl Future<Output = Result<RuntimeDescription>> + Send {
        std::future::ready(Ok(runtime_description(
            &JsRuntime,
            Some(env!("CARGO_PKG_VERSION").to_owned()),
        )))
    }
}

/// The runtime as the workflow host links it: enabled while this plugin is.
#[must_use]
pub fn linked_runtime() -> LinkedRuntime {
    LinkedRuntime::new(PLUGIN_ID, runtime())
}

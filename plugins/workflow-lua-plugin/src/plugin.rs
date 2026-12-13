//! The plugin face of the runtime: its `bcode.workflow-runtime/v1` service.

use bcode_plugin_sdk::prelude::*;
use bcode_workflow::plugin::{LinkedRuntime, runtime_description};
use bcode_workflow_models::contract::{OP_DESCRIBE, RUNTIME_INTERFACE_ID};

use crate::{LuaRuntime, runtime};

/// The plugin's identity.
pub const PLUGIN_ID: &str = "bcode.workflow-lua";

/// The runtime plugin. Its only service describes the runtime; while the plugin is enabled the
/// workflow host runs the runtime it links in, from [`linked_runtime`].
#[derive(Debug, Default)]
pub struct LuaRuntimePlugin;

fn respond(context: &NativeServiceContext) -> ServiceResponse {
    if context.request.interface_id != RUNTIME_INTERFACE_ID
        || context.request.operation != OP_DESCRIBE
    {
        return ServiceResponse::error(
            "unsupported_service",
            format!(
                "{PLUGIN_ID} does not support {}:{}",
                context.request.interface_id, context.request.operation
            ),
        );
    }
    let description = runtime_description(&LuaRuntime, Some(env!("CARGO_PKG_VERSION").to_owned()));
    ServiceResponse::json(&description).unwrap_or_else(|error| {
        ServiceResponse::error("encode_failed", format!("runtime description: {error}"))
    })
}

impl RustPlugin for LuaRuntimePlugin {
    fn invoke_service(&mut self, context: NativeServiceContext) -> ServiceResponse {
        respond(&context)
    }
}

impl ConcurrentRustPlugin for LuaRuntimePlugin {
    fn invoke_service_concurrent(&self, context: NativeServiceContext) -> ServiceResponse {
        respond(&context)
    }
}

/// The runtime as the workflow host links it: enabled while this plugin is.
#[must_use]
pub fn linked_runtime() -> LinkedRuntime {
    LinkedRuntime::new(PLUGIN_ID, runtime())
}

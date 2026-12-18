//! The plugin face of the runtime: its `workflow-runtime/v1` service.

use bcode_plugin_sdk::prelude::*;
use bcode_workflow::plugin::{LinkedRuntime, runtime_description};
use bcode_workflow_models::contract::runtime::{self as contract, client::DescribeEndpoint};

use crate::{LuaRuntime, runtime};

/// The plugin's identity.
pub const PLUGIN_ID: &str = "bcode.workflow-lua";

/// The runtime plugin. Its only service describes the runtime; while the plugin is enabled the
/// workflow host runs the runtime it links in, from [`linked_runtime`].
#[derive(Debug, Default)]
pub struct LuaRuntimePlugin;

fn respond(context: &NativeServiceContext) -> ServiceResponse {
    if context.request.interface_id != contract::INTERFACE_ID.as_str() {
        return ServiceResponse::error(
            "unsupported_interface",
            format!(
                "{PLUGIN_ID} does not support {}",
                context.request.interface_id
            ),
        );
    }
    match bcode_plugin_sdk::decode_endpoint_request::<DescribeEndpoint>(&context.request) {
        Ok(()) => bcode_plugin_sdk::endpoint_response::<DescribeEndpoint>(&runtime_description(
            &LuaRuntime,
            Some(env!("CARGO_PKG_VERSION").to_owned()),
        )),
        Err(refused) => refused,
    }
}

/// The plugin's registrations: the `workflow-runtime/v1` contract it serves.
fn registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
    bcode_plugin_sdk::definition::ProductRegistrations::default().with_service_contract(
        bcode_plugin_sdk::definition::ProductServiceContract::new(
            contract::INTERFACE_ID,
            contract::SERVICE_CONTRACT,
            bcode_workflow_models::bpdl::SERVICE_PACKAGES,
        ),
    )
}

impl RustPlugin for LuaRuntimePlugin {
    fn component_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
        registrations()
    }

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

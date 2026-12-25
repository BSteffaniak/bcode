//! The host context and frames of the generated `tool/v2` contract.
//!
//! A failure to run an operation is the call's error (a service error); a tool's own error
//! result is [`ToolInvocationResponse::is_error`](bcode_tool::ToolInvocationResponse::is_error).

use bcode_tool::contract::client::{InvokeToolEndpoint, ListToolsEndpoint, PrepareToolEndpoint};
use bcode_tool::{ToolInvocationRequest, ToolPreparationRequest};

use crate::{NativeServiceContext, ServiceEventEmitter, ServiceRequest};

/// Whether `request` is addressed to the tool contract.
#[must_use]
pub fn is_tool_request(request: &ServiceRequest) -> bool {
    request.interface_id == bcode_tool::contract::INTERFACE_ID_STR
}

/// The product service context of the tool operation `cx` serves.
///
/// For a plugin providing the generated `tool/v2` trait: its host-resolved settings,
/// credentials and bridge, and `events` for the invocation's presentation and progress.
///
/// # Errors
///
/// Returns the `unavailable` service error when `cx` did not arrive through the host or the
/// host refuses it.
pub fn invocation_context(
    cx: &bmux_plugin_sdk::author::Call,
    plugin_id: &str,
    events: ServiceEventEmitter,
) -> bmux_plugin_sdk::author::Result<NativeServiceContext> {
    crate::definition::product_service_context(
        cx,
        plugin_id,
        bcode_tool::contract::INTERFACE_ID_STR,
        bcode_tool::contract::OP_INVOKE_TOOL.as_str(),
        events,
    )
}

/// The product invocation for one tool-contract operation.
///
/// # Errors
///
/// Returns an error when the request cannot be encoded.
pub fn list_tools_request() -> bmux_plugin_sdk::Result<ServiceRequest> {
    crate::endpoint_request::<ListToolsEndpoint>(&())
}

/// The product invocation preparing one tool call.
///
/// # Errors
///
/// Returns an error when the request cannot be encoded.
pub fn prepare_tool_request(
    request: ToolPreparationRequest,
) -> bmux_plugin_sdk::Result<ServiceRequest> {
    crate::endpoint_request::<PrepareToolEndpoint>(
        &bcode_tool::contract::client::PrepareToolRequest { request },
    )
}

/// The product invocation invoking one tool call.
///
/// # Errors
///
/// Returns an error when the request cannot be encoded.
pub fn invoke_tool_request(
    request: ToolInvocationRequest,
) -> bmux_plugin_sdk::Result<ServiceRequest> {
    crate::endpoint_request::<InvokeToolEndpoint>(
        &bcode_tool::contract::client::InvokeToolRequest { request },
    )
}

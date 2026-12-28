//! The request frames of the generated `tool/v2` contract.
//!
//! A failure to run an operation is the call's error (a service error); a tool's own error
//! result is [`ToolInvocationResponse::is_error`](bcode_tool::ToolInvocationResponse::is_error).

use bcode_tool::contract::client::{InvokeToolEndpoint, ListToolsEndpoint, PrepareToolEndpoint};
use bcode_tool::{ToolInvocationRequest, ToolPreparationRequest};

use crate::ServiceRequest;

/// The product invocation listing a tool plugin's tools.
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

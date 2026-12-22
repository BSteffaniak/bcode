//! Serving the generated `tool/v2` contract from a product plugin.
//!
//! A tool owner answers the three operations with typed values; requests and
//! responses cross as the generated client's checked frames. A failure to
//! run an operation is the call's error (a [`ServiceResponse`] error); a
//! tool's own error result is [`ToolInvocationResponse::is_error`].

use bcode_tool::contract::client::{InvokeToolEndpoint, ListToolsEndpoint, PrepareToolEndpoint};
use bcode_tool::{
    ToolInvocationRequest, ToolInvocationResponse, ToolList, ToolPreparationRequest,
    ToolPreparationResponse,
};

use crate::{
    NativeServiceContext, ServiceEventEmitter, ServiceRequest, ServiceResponse,
    decode_endpoint_request, endpoint_response,
};

/// Whether `request` is addressed to the tool contract.
#[must_use]
pub fn is_tool_request(request: &ServiceRequest) -> bool {
    request.interface_id == bcode_tool::contract::INTERFACE_ID_STR
}

/// Answer one tool-contract request.
///
/// Each handler runs only for its own operation, after its request decoded;
/// an undecodable request or unknown operation is answered without calling
/// any handler.
#[must_use]
pub fn serve(
    request: &ServiceRequest,
    list: impl FnOnce() -> Result<ToolList, ServiceResponse>,
    prepare: impl FnOnce(ToolPreparationRequest) -> Result<ToolPreparationResponse, ServiceResponse>,
    invoke: impl FnOnce(ToolInvocationRequest) -> Result<ToolInvocationResponse, ServiceResponse>,
) -> ServiceResponse {
    use bcode_tool::contract::{OP_INVOKE_TOOL, OP_LIST_TOOLS, OP_PREPARE_TOOL};
    let operation = request.operation.as_str();
    let answer = if operation == OP_LIST_TOOLS.as_str() {
        decode_endpoint_request::<ListToolsEndpoint>(request)
            .and_then(|()| list())
            .map(|value| endpoint_response::<ListToolsEndpoint>(&value))
    } else if operation == OP_PREPARE_TOOL.as_str() {
        decode_endpoint_request::<PrepareToolEndpoint>(request)
            .and_then(|request| prepare(request.request))
            .map(|value| endpoint_response::<PrepareToolEndpoint>(&value))
    } else if operation == OP_INVOKE_TOOL.as_str() {
        decode_endpoint_request::<InvokeToolEndpoint>(request)
            .and_then(|request| invoke(request.request))
            .map(|value| endpoint_response::<InvokeToolEndpoint>(&value))
    } else {
        Err(ServiceResponse::error(
            "unsupported_operation",
            "unsupported tool service operation",
        ))
    };
    answer.unwrap_or_else(|response| response)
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

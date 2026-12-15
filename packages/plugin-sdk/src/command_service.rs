//! Serving the generated `commands/v1` contract from a product plugin.
//!
//! A command owner answers invocations with typed values; requests and
//! responses cross as the generated client's checked frames. A failure to
//! run a command is the call's error (a [`ServiceResponse`] error); a
//! command's own failure is [`InvokeCommandResponse::success`] `false`.

use bcode_command::contract::client::{InvokeEndpoint, InvokeRequest, ListEndpoint};
use bcode_command::{CommandList, InvokeCommandRequest, InvokeCommandResponse};

use crate::{ServiceRequest, ServiceResponse, decode_endpoint_request, endpoint_response};

/// Whether `request` is addressed to the command contract.
#[must_use]
pub fn is_command_request(request: &ServiceRequest) -> bool {
    request.interface_id == bcode_command::contract::INTERFACE_ID.as_str()
}

/// Answer one command-contract request whose owner lists no commands of its
/// own (its contributions are registered, not listed).
///
/// `invoke` runs only for an invocation whose request decoded; an
/// undecodable request or another operation is answered without calling it.
#[must_use]
pub fn serve(
    request: &ServiceRequest,
    invoke: impl FnOnce(InvokeCommandRequest) -> Result<InvokeCommandResponse, ServiceResponse>,
) -> ServiceResponse {
    decode_invoke(request)
        .and_then(invoke)
        .map_or_else(|response| response, |response| respond(&response))
}

/// The invocation `request` carries.
///
/// # Errors
///
/// Returns the response refusing a request for another interface or
/// operation, or one that does not decode.
pub fn decode_invoke(request: &ServiceRequest) -> Result<InvokeCommandRequest, ServiceResponse> {
    decode_endpoint_request::<InvokeEndpoint>(request).map(|request| request.request)
}

/// The response carrying a command's outcome.
#[must_use]
pub fn respond(response: &InvokeCommandResponse) -> ServiceResponse {
    endpoint_response::<InvokeEndpoint>(response)
}

/// The product invocation running one command.
///
/// # Errors
///
/// Returns an error when the request cannot be encoded.
pub fn invoke_request(request: InvokeCommandRequest) -> bmux_plugin_sdk::Result<ServiceRequest> {
    crate::endpoint_request::<InvokeEndpoint>(&InvokeRequest { request })
}

/// The product invocation listing an owner's commands.
///
/// # Errors
///
/// Returns an error when the request cannot be encoded.
pub fn list_request() -> bmux_plugin_sdk::Result<ServiceRequest> {
    crate::endpoint_request::<ListEndpoint>(&())
}

/// The response carrying an owner's commands.
#[must_use]
pub fn list_response(commands: &CommandList) -> ServiceResponse {
    endpoint_response::<ListEndpoint>(commands)
}

/// The checked request frame of one command invocation.
///
/// # Errors
///
/// Returns an error when the request cannot be encoded.
pub fn invoke_payload(request: InvokeCommandRequest) -> bmux_plugin_sdk::Result<Vec<u8>> {
    crate::endpoint_request_payload::<InvokeEndpoint>(&InvokeRequest { request })
}

/// Decode the checked response frame of one command invocation.
///
/// # Errors
///
/// Returns an error when `payload` is not an invocation's response frame.
pub fn decode_response(payload: &[u8]) -> bmux_plugin_sdk::Result<InvokeCommandResponse> {
    crate::decode_endpoint_response_payload::<InvokeEndpoint>(payload)
}

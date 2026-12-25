//! The frames of the generated `commands/v1` contract.
//!
//! A failure to run a command is the call's error (a service error); a command's own
//! failure is [`InvokeCommandResponse::success`] `false`.

use bcode_command::contract::client::{InvokeEndpoint, InvokeRequest};
use bcode_command::{InvokeCommandRequest, InvokeCommandResponse};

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

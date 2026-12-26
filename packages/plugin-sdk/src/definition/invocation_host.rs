//! `invocation-host/v1`, the product host operations an admitted invocation reaches through
//! BMUX's invocation-bound host port, declared in `bpdl/invocation-host.bpdl`.
//!
//! A host call names the contract's interface and operation and carries the operation's
//! checked request frame; the host answers with its response frame. The bridge requests and
//! resolutions stay the hand-written tool-model types and cross as their JSON; the settings
//! and outcome convert to and from the contract records here.

use super::{ProductHostOutcome, ProductInvocationSettings};
use crate::{ServiceBridgeError, ServiceBridgeRequest};

/// The invocation host contract generated from `bpdl/invocation-host.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/invocation_host.rs"));
}

/// Interface identity, operations and endpoints of `invocation-host/v1`.
pub use bpdl::invocation_host as contract;

use contract::client::{
    ExchangeEndpoint, ExchangeRequest, InvocationContextEndpoint, InvokeServiceEndpoint,
    InvokeServiceRequest, ReceiveInputEndpoint, ReceiveInputRequest, WriteArtifactEndpoint,
    WriteArtifactRequest,
};

/// Interface identity, operations and endpoints of `invocation-credential/v1`.
pub use bpdl::invocation_credential as credential_contract;

/// Capability a host call to this contract names.
pub const CAPABILITY: &str = "bcode.product";

fn json_error(error: &serde_json::Error) -> bmux_plugin_sdk::PluginError {
    bmux_plugin_sdk::PluginError::ServiceProtocol {
        details: error.to_string(),
    }
}

fn encode_error(error: impl std::fmt::Display) -> ServiceBridgeError {
    ServiceBridgeError::Encode(error.to_string())
}

/// The `invocation-context` request frame.
///
/// # Errors
///
/// Returns an error when the frame cannot be encoded.
pub fn context_request() -> bmux_plugin_sdk::Result<Vec<u8>> {
    crate::endpoint_request_payload::<InvocationContextEndpoint>(&())
}

/// Whether `payload` is the `invocation-context` request frame.
#[must_use]
pub fn is_context_request(payload: &[u8]) -> bool {
    crate::decode_endpoint_request_payload::<InvocationContextEndpoint>(payload).is_ok()
}

/// The `invocation-context` response frame carrying `settings`.
///
/// # Errors
///
/// Returns an error when the settings cannot be encoded.
pub fn settings_response(settings: &ProductInvocationSettings) -> bmux_plugin_sdk::Result<Vec<u8>> {
    let settings = contract::InvocationSettings {
        config: serde_json::to_value(&settings.config).map_err(|error| json_error(&error))?,
        transient_progress_limits: serde_json::to_value(settings.transient_progress_limits)
            .map_err(|error| json_error(&error))?,
    };
    response_frame(&settings)
}

/// Read the `invocation-context` response frame.
///
/// # Errors
///
/// Returns an error when `payload` is not the frame or its settings do not read back.
pub fn decode_settings(payload: &[u8]) -> bmux_plugin_sdk::Result<ProductInvocationSettings> {
    let settings = crate::decode_endpoint_response_payload::<InvocationContextEndpoint>(payload)?;
    Ok(ProductInvocationSettings {
        config: serde_json::from_value(settings.config).map_err(|error| json_error(&error))?,
        transient_progress_limits: serde_json::from_value(settings.transient_progress_limits)
            .map_err(|error| json_error(&error))?,
    })
}

/// The bridge operation `request` is sent as, and its request frame.
///
/// # Errors
///
/// Returns an encode error when the request cannot be encoded.
pub fn bridge_call(
    request: &ServiceBridgeRequest,
) -> Result<(String, Vec<u8>), ServiceBridgeError> {
    match request {
        ServiceBridgeRequest::Exchange(request) => Ok((
            contract::OP_EXCHANGE.as_str().to_owned(),
            crate::endpoint_request_payload::<ExchangeEndpoint>(&ExchangeRequest {
                request: serde_json::to_value(request).map_err(encode_error)?,
            })
            .map_err(encode_error)?,
        )),
        ServiceBridgeRequest::ReceiveInput {
            invocation_id,
            timeout_ms,
        } => Ok((
            contract::OP_RECEIVE_INPUT.as_str().to_owned(),
            crate::endpoint_request_payload::<ReceiveInputEndpoint>(&ReceiveInputRequest {
                request: contract::ReceiveInputRequest {
                    invocation_id: invocation_id.clone(),
                    timeout_ms: *timeout_ms,
                },
            })
            .map_err(encode_error)?,
        )),
        ServiceBridgeRequest::InvokeService(request) => Ok((
            contract::OP_INVOKE_SERVICE.as_str().to_owned(),
            crate::endpoint_request_payload::<InvokeServiceEndpoint>(&InvokeServiceRequest {
                request: serde_json::to_value(request).map_err(encode_error)?,
            })
            .map_err(encode_error)?,
        )),
        ServiceBridgeRequest::WriteArtifact(request) => Ok((
            contract::OP_WRITE_ARTIFACT.as_str().to_owned(),
            crate::endpoint_request_payload::<WriteArtifactEndpoint>(&WriteArtifactRequest {
                request: serde_json::to_value(request).map_err(encode_error)?,
            })
            .map_err(encode_error)?,
        )),
    }
}

/// Artifact content one call carries: with base64 and its frame it stays below the bound of a
/// single native call.
const ARTIFACT_PART_BYTES: usize = 640 * 1024;

/// Position of one call in an artifact write sent in parts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ArtifactPart {
    /// Zero-based position.
    pub index: usize,
    /// Whether this part completes the artifact.
    pub last: bool,
}

/// The calls that carry an artifact too large for a single one; `None` when one call holds it.
///
/// A call that cannot be encoded is an error in its place.
#[must_use]
pub fn artifact_part_calls(
    request: &bcode_tool::ToolArtifactWriteRequest,
) -> Option<impl Iterator<Item = Result<(String, Vec<u8>), ServiceBridgeError>> + '_> {
    let count = request.bytes.len().div_ceil(ARTIFACT_PART_BYTES);
    (count > 1).then(|| {
        request
            .bytes
            .chunks(ARTIFACT_PART_BYTES)
            .enumerate()
            .map(move |(index, bytes)| {
                let mut value = serde_json::to_value(bcode_tool::ToolArtifactWriteRequest {
                    invocation_id: request.invocation_id.clone(),
                    artifact_id: request.artifact_id.clone(),
                    content_type: request.content_type.clone(),
                    bytes: bytes.to_vec(),
                    metadata: request.metadata.clone(),
                })
                .map_err(encode_error)?;
                value["part"] = serde_json::to_value(ArtifactPart {
                    index,
                    last: index + 1 == count,
                })
                .map_err(encode_error)?;
                Ok((
                    contract::OP_WRITE_ARTIFACT.as_str().to_owned(),
                    crate::endpoint_request_payload::<WriteArtifactEndpoint>(
                        &WriteArtifactRequest { request: value },
                    )
                    .map_err(encode_error)?,
                ))
            })
    })
}

/// Read one part of an artifact write; `None` when the call is not one.
#[must_use]
pub fn decode_artifact_part(
    operation: &str,
    payload: &[u8],
) -> Option<(ArtifactPart, bcode_tool::ToolArtifactWriteRequest)> {
    if operation != contract::OP_WRITE_ARTIFACT.as_str() {
        return None;
    }
    let call = crate::decode_endpoint_request_payload::<WriteArtifactEndpoint>(payload).ok()?;
    let part = serde_json::from_value(call.request.get("part")?.clone()).ok()?;
    Some((part, serde_json::from_value(call.request).ok()?))
}

/// Read a bridge call of `operation` carrying `payload`; `None` when `operation` is not a
/// bridge operation of the contract or `payload` is not its request frame.
///
/// A part of an artifact write reads as a whole write, so try [`decode_artifact_part`] first.
#[must_use]
pub fn decode_bridge_call(operation: &str, payload: &[u8]) -> Option<ServiceBridgeRequest> {
    if operation == contract::OP_EXCHANGE.as_str() {
        let call = crate::decode_endpoint_request_payload::<ExchangeEndpoint>(payload).ok()?;
        serde_json::from_value(call.request)
            .ok()
            .map(ServiceBridgeRequest::Exchange)
    } else if operation == contract::OP_RECEIVE_INPUT.as_str() {
        let call = crate::decode_endpoint_request_payload::<ReceiveInputEndpoint>(payload).ok()?;
        Some(ServiceBridgeRequest::ReceiveInput {
            invocation_id: call.request.invocation_id,
            timeout_ms: call.request.timeout_ms,
        })
    } else if operation == contract::OP_INVOKE_SERVICE.as_str() {
        let call = crate::decode_endpoint_request_payload::<InvokeServiceEndpoint>(payload).ok()?;
        serde_json::from_value(call.request)
            .ok()
            .map(ServiceBridgeRequest::InvokeService)
    } else if operation == contract::OP_WRITE_ARTIFACT.as_str() {
        let call = crate::decode_endpoint_request_payload::<WriteArtifactEndpoint>(payload).ok()?;
        serde_json::from_value(call.request)
            .ok()
            .map(ServiceBridgeRequest::WriteArtifact)
    } else {
        None
    }
}

/// The bridge operations' response frame carrying `outcome`.
///
/// # Errors
///
/// Returns an error when the outcome cannot be encoded.
pub fn outcome_response(outcome: &ProductHostOutcome) -> bmux_plugin_sdk::Result<Vec<u8>> {
    let outcome = match outcome {
        ProductHostOutcome::Responded { response } => contract::HostOutcome::Responded {
            response: serde_json::to_value(response).map_err(|error| json_error(&error))?,
        },
        ProductHostOutcome::Cancelled => contract::HostOutcome::Cancelled,
        ProductHostOutcome::Failed { status } => contract::HostOutcome::Failed { status: *status },
    };
    response_frame(&outcome)
}

/// Read a bridge operation's response frame.
///
/// # Errors
///
/// Returns an error when `payload` is not the frame or its resolution does not read back.
pub fn decode_outcome(payload: &[u8]) -> bmux_plugin_sdk::Result<ProductHostOutcome> {
    Ok(
        match crate::decode_endpoint_response_payload::<ExchangeEndpoint>(payload)? {
            contract::HostOutcome::Responded { response } => ProductHostOutcome::Responded {
                response: serde_json::from_value(response).map_err(|error| json_error(&error))?,
            },
            contract::HostOutcome::Cancelled => ProductHostOutcome::Cancelled,
            contract::HostOutcome::Failed { status } => ProductHostOutcome::Failed { status },
        },
    )
}

/// The `invocation-credential` `read` request frame for `selection`.
///
/// # Errors
///
/// Returns an error when the frame cannot be encoded.
pub fn credential_request(
    selection: &crate::PluginCredentialSelection,
) -> bmux_plugin_sdk::Result<Vec<u8>> {
    crate::endpoint_request_payload::<credential_contract::client::ReadEndpoint>(
        &credential_contract::client::ReadRequest {
            selection: serde_json::to_value(selection).map_err(|error| json_error(&error))?,
        },
    )
}

/// Read an `invocation-credential` `read` request frame; `None` when `payload` is not the
/// frame or its selection is not a valid [`crate::PluginCredentialSelection`].
#[must_use]
pub fn decode_credential_request(payload: &[u8]) -> Option<crate::PluginCredentialSelection> {
    let call = crate::decode_endpoint_request_payload::<credential_contract::client::ReadEndpoint>(
        payload,
    )
    .ok()?;
    let selection: crate::PluginCredentialSelection =
        serde_json::from_value(call.selection).ok()?;
    selection.validate().ok()?;
    Some(selection)
}

/// The `read` response frame carrying `credential`.
///
/// # Errors
///
/// Returns an error when the frame cannot be encoded.
pub fn credential_response(
    credential: &crate::SensitiveCredential,
) -> bmux_plugin_sdk::Result<Vec<u8>> {
    let mut response = credential_contract::Credential {
        value: credential.expose().to_owned(),
    };
    let frame = response_frame(&response);
    zeroize::Zeroize::zeroize(&mut response.value);
    frame
}

/// Read a `read` response frame. The frame bytes are left to the caller to clear.
///
/// # Errors
///
/// Fails closed when `payload` is not the frame or its material is not a valid credential.
pub fn decode_credential(
    payload: &[u8],
) -> Result<crate::SensitiveCredential, crate::PluginCredentialError> {
    let credential = crate::decode_endpoint_response_payload::<
        credential_contract::client::ReadEndpoint,
    >(payload)
    .map_err(|_| crate::PluginCredentialError::Unavailable)?;
    crate::SensitiveCredential::new(credential.value)
}

fn response_frame(response: &impl serde::Serialize) -> bmux_plugin_sdk::Result<Vec<u8>> {
    bmux_plugin_sdk::encode_service_message(response)
        .map(|payload| bmux_plugin_sdk::service_contract::encode_response(&payload))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bridge_calls_and_outcomes_cross_by_operation() {
        let requests = [
            ServiceBridgeRequest::ReceiveInput {
                invocation_id: "call".into(),
                timeout_ms: Some(5),
            },
            ServiceBridgeRequest::InvokeService(bcode_tool::ToolInvocationServiceRequest {
                invocation_id: "call".into(),
                request_id: "nested".into(),
                route_id: None,
                interface_id: "example/v1".into(),
                operation: "read".into(),
                payload: serde_json::json!({"a": 1}),
            }),
        ];
        for request in requests {
            let (operation, payload) = bridge_call(&request).unwrap();
            assert_eq!(decode_bridge_call(&operation, &payload), Some(request));
            assert_eq!(
                decode_bridge_call(contract::OP_EXCHANGE.as_str(), &payload),
                None
            );
        }
        for outcome in [
            ProductHostOutcome::Cancelled,
            ProductHostOutcome::Failed { status: 7 },
            ProductHostOutcome::Responded {
                response: crate::ServiceBridgeResponse::Input(
                    bcode_tool::ToolInvocationInputResolution::Closed,
                ),
            },
        ] {
            let frame = outcome_response(&outcome).unwrap();
            assert_eq!(decode_outcome(&frame).unwrap(), outcome);
        }
        assert!(is_context_request(&context_request().unwrap()));
        assert!(!is_context_request(&[]));
    }
}

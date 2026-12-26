//! `invocation-host/v1`, the product host operations an admitted invocation reaches through
//! BMUX's invocation-bound host port, declared in `bpdl/invocation-host.bpdl`.
//!
//! A host call names the contract's interface and operation and carries the operation's
//! checked request frame; the host answers with its response frame. The bridge request and
//! resolution stay the hand-written tool-model types and cross as their JSON; the settings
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

use contract::client::{InvokeServiceEndpoint, InvokeServiceRequest};

/// Interface identity, operations and endpoints of `invocation-settings/v1`.
pub use bpdl::invocation_settings as settings_contract;

/// Interface identity, operations and endpoints of `invocation-artifacts/v1`.
pub use bpdl::invocation_artifacts as artifact_contract;
/// Interface identity, operations and endpoints of `invocation-credential/v1`.
pub use bpdl::invocation_credential as credential_contract;
/// Interface identity, operations and endpoints of `invocation-exchange/v1`.
pub use bpdl::invocation_exchange as exchange_contract;
/// Interface identity, operations and endpoints of `invocation-input/v1`.
pub use bpdl::invocation_input as input_contract;
/// Interface identity, operations and endpoints of `nested-services/v1`.
pub use bpdl::nested_services as nested_contract;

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

/// The `invocation-settings` `read` request frame.
///
/// # Errors
///
/// Returns an error when the frame cannot be encoded.
pub fn settings_request() -> bmux_plugin_sdk::Result<Vec<u8>> {
    crate::endpoint_request_payload::<settings_contract::client::ReadEndpoint>(&())
}

/// Whether `payload` is the `invocation-settings` `read` request frame.
#[must_use]
pub fn is_settings_request(payload: &[u8]) -> bool {
    crate::decode_endpoint_request_payload::<settings_contract::client::ReadEndpoint>(payload)
        .is_ok()
}

/// The `invocation-settings` `read` response frame carrying `settings`.
///
/// # Errors
///
/// Returns an error when a state root is not UTF-8 or the settings cannot be encoded.
pub fn settings_response(settings: &ProductInvocationSettings) -> bmux_plugin_sdk::Result<Vec<u8>> {
    let root = |root: &Option<std::path::PathBuf>| {
        root.as_ref()
            .map(|root| {
                root.to_str().map(str::to_owned).ok_or_else(|| {
                    bmux_plugin_sdk::PluginError::ServiceProtocol {
                        details: "plugin state root is not UTF-8".to_owned(),
                    }
                })
            })
            .transpose()
    };
    let limits = settings.transient_progress_limits;
    response_frame(&settings_contract::Settings {
        config: settings.config.config.clone(),
        redacted_config: settings.config.redacted_config.clone(),
        state_root: root(&settings.config.state_root)?,
        durable_state_root: root(&settings.config.durable_state_root)?,
        progress_limits: settings_contract::ProgressLimits {
            max_encoded_bytes: limits.max_encoded_bytes as u64,
            min_interval_ms: limits.min_interval_ms,
        },
    })
}

/// Read the `invocation-settings` `read` response frame.
///
/// # Errors
///
/// Returns an error when `payload` is not the frame.
pub fn decode_settings(payload: &[u8]) -> bmux_plugin_sdk::Result<ProductInvocationSettings> {
    let settings = crate::decode_endpoint_response_payload::<
        settings_contract::client::ReadEndpoint,
    >(payload)?;
    Ok(ProductInvocationSettings {
        config: crate::PluginConfigContext {
            config: settings.config,
            redacted_config: settings.redacted_config,
            state_root: settings.state_root.map(Into::into),
            durable_state_root: settings.durable_state_root.map(Into::into),
        },
        transient_progress_limits: crate::TransientProgressLimits {
            max_encoded_bytes: usize::try_from(settings.progress_limits.max_encoded_bytes)
                .unwrap_or(usize::MAX),
            min_interval_ms: settings.progress_limits.min_interval_ms,
        },
    })
}

/// The `invoke-service` request frame carrying `request`.
///
/// # Errors
///
/// Returns an encode error when the request cannot be encoded.
pub fn service_call(request: &ServiceBridgeRequest) -> Result<Vec<u8>, ServiceBridgeError> {
    let ServiceBridgeRequest::InvokeService(request) = request;
    crate::endpoint_request_payload::<InvokeServiceEndpoint>(&InvokeServiceRequest {
        request: serde_json::to_value(request).map_err(encode_error)?,
    })
    .map_err(encode_error)
}

/// Read a call of `operation` carrying `payload`; `None` when it is not `invoke-service` with
/// its request frame.
#[must_use]
pub fn decode_service_call(operation: &str, payload: &[u8]) -> Option<ServiceBridgeRequest> {
    if operation != contract::OP_INVOKE_SERVICE.as_str() {
        return None;
    }
    let call = crate::decode_endpoint_request_payload::<InvokeServiceEndpoint>(payload).ok()?;
    serde_json::from_value(call.request)
        .ok()
        .map(ServiceBridgeRequest::InvokeService)
}

/// The `invoke-service` response frame carrying `outcome`.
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

/// Read the `invoke-service` response frame.
///
/// # Errors
///
/// Returns an error when `payload` is not the frame or its resolution does not read back.
pub fn decode_outcome(payload: &[u8]) -> bmux_plugin_sdk::Result<ProductHostOutcome> {
    Ok(
        match crate::decode_endpoint_response_payload::<InvokeServiceEndpoint>(payload)? {
            contract::HostOutcome::Responded { response } => ProductHostOutcome::Responded {
                response: serde_json::from_value(response).map_err(|error| json_error(&error))?,
            },
            contract::HostOutcome::Cancelled => ProductHostOutcome::Cancelled,
            contract::HostOutcome::Failed { status } => ProductHostOutcome::Failed { status },
        },
    )
}

pub(super) fn response_frame(response: &impl serde::Serialize) -> bmux_plugin_sdk::Result<Vec<u8>> {
    bmux_plugin_sdk::encode_service_message(response)
        .map(|payload| bmux_plugin_sdk::service_contract::encode_response(&payload))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_calls_and_outcomes_cross_by_operation() {
        let request =
            ServiceBridgeRequest::InvokeService(bcode_tool::ToolInvocationServiceRequest {
                invocation_id: "call".into(),
                request_id: "nested".into(),
                route_id: None,
                interface_id: "example/v1".into(),
                operation: "read".into(),
                payload: serde_json::json!({"a": 1}),
            });
        let payload = service_call(&request).unwrap();
        let operation = contract::OP_INVOKE_SERVICE;
        let operation = operation.as_str();
        assert_eq!(decode_service_call(operation, &payload), Some(request));
        assert_eq!(decode_service_call(operation, &[]), None);
        for removed in ["exchange", "receive-input", "write-artifact", "read"] {
            assert_eq!(decode_service_call(removed, &payload), None);
        }
        for outcome in [
            ProductHostOutcome::Cancelled,
            ProductHostOutcome::Failed { status: 7 },
            ProductHostOutcome::Responded {
                response: crate::ServiceBridgeResponse::Service(
                    bcode_tool::ToolInvocationServiceResolution::Unsupported,
                ),
            },
        ] {
            let frame = outcome_response(&outcome).unwrap();
            assert_eq!(decode_outcome(&frame).unwrap(), outcome);
        }
        assert!(is_settings_request(&settings_request().unwrap()));
        assert!(!is_settings_request(&[]));
    }
}

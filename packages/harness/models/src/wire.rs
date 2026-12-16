//! Checked frames of the generated harness contracts.
//!
//! Requests cross as the generated client's request frame of the operation they name, and
//! responses as checked response frames. Decoding validates every invariant serde cannot
//! express (`validate`), and a request whose kind names another operation than the one it
//! was sent to is refused.
use crate::bpdl::harness::client as harness;
use crate::bpdl::harness_candidates::client as candidates;
use crate::bpdl::harness_models::client as models;
use crate::bpdl::harness_recovery::client as recovery;
use crate::bpdl::harness_tool_queue::client as tool_queue;
use crate::{
    HarnessCandidatesRequest, HarnessContractError, HarnessModelsRequest, HarnessOperation,
    HarnessPrepareCandidateRequest, HarnessRecoveryRequest, HarnessRecoveryRequestKind,
    HarnessRequest, ManagedToolQueueRequest, models_contract, recovery_contract,
    tool_queue_contract,
};
use bmux_plugin_sdk::TypedServiceEndpoint;
use serde::{Serialize, de::DeserializeOwned};

fn request_frame<E: TypedServiceEndpoint>(
    request: &E::Request,
) -> Result<Vec<u8>, HarnessContractError> {
    let message = bmux_plugin_sdk::encode_service_message(request)
        .map_err(|_| HarnessContractError::InvalidShape)?;
    bmux_plugin_sdk::service_contract::encode(
        E::INTERFACE_ID.as_str(),
        E::SERVICE_CONTRACT,
        &message,
    )
    .map_err(|_| HarnessContractError::InvalidShape)
}

fn decode_request_frame<E: TypedServiceEndpoint>(
    payload: &[u8],
) -> Result<E::Request, HarnessContractError>
where
    E::Request: DeserializeOwned,
{
    if payload.len() > crate::MAX_HARNESS_WIRE_BYTES {
        return Err(HarnessContractError::BoundsExceeded);
    }
    bmux_plugin_sdk::service_contract::decode_for(
        E::INTERFACE_ID.as_str(),
        E::SERVICE_CONTRACT,
        payload,
    )
    .and_then(bmux_plugin_sdk::decode_service_message)
    .map_err(|_| HarnessContractError::InvalidShape)
}

/// Encode a response of any harness contract as its checked response frame.
///
/// # Errors
///
/// Returns an error when the response cannot be encoded.
pub fn encode_response_frame<T: Serialize>(response: &T) -> Result<Vec<u8>, HarnessContractError> {
    bmux_plugin_sdk::encode_service_message(response)
        .map(|message| bmux_plugin_sdk::service_contract::encode_response(&message))
        .map_err(|_| HarnessContractError::InvalidShape)
}

/// Decode the checked response frame of any harness contract.
///
/// Callers validate the decoded response against their pending request.
///
/// # Errors
///
/// Returns an error when `payload` is oversized or not a response frame carrying `T`.
pub fn decode_response_frame<T: DeserializeOwned>(
    payload: &[u8],
) -> Result<T, HarnessContractError> {
    if payload.len() > crate::MAX_HARNESS_WIRE_BYTES {
        return Err(HarnessContractError::BoundsExceeded);
    }
    bmux_plugin_sdk::service_contract::decode_response(payload)
        .and_then(bmux_plugin_sdk::decode_service_message)
        .map_err(|_| HarnessContractError::InvalidShape)
}

macro_rules! harness_operations {
    ($($variant:ident => $endpoint:ident, $request:ident;)+) => {
        /// The `harness/v1` request frame of the operation `request` names.
        ///
        /// # Errors
        ///
        /// Returns an error when the request cannot be encoded.
        pub fn encode_harness_request(request: &HarnessRequest) -> Result<Vec<u8>, HarnessContractError> {
            match request.kind.operation() {
                $(HarnessOperation::$variant => request_frame::<harness::$endpoint>(
                    &harness::$request { request: request.clone() },
                ),)+
            }
        }

        /// Decode and validate the `harness/v1` request frame sent to `operation`.
        ///
        /// # Errors
        ///
        /// Rejects unknown operations, malformed or oversized frames, invalid requests and a
        /// request whose kind names another operation.
        pub fn decode_harness_request(
            operation: &str,
            payload: &[u8],
        ) -> Result<HarnessRequest, HarnessContractError> {
            $(if operation == <harness::$endpoint as TypedServiceEndpoint>::OPERATION.as_str() {
                let request = decode_request_frame::<harness::$endpoint>(payload)?.request;
                request.validate()?;
                if request.kind.operation() != HarnessOperation::$variant {
                    return Err(HarnessContractError::OperationMismatch);
                }
                return Ok(request);
            })+
            Err(HarnessContractError::OperationMismatch)
        }
    };
}

harness_operations! {
    Inspect => InspectEndpoint, InspectRequest;
    Open => OpenEndpoint, OpenRequest;
    Submit => SubmitEndpoint, SubmitRequest;
    Observe => ObserveEndpoint, ObserveRequest;
    Respond => RespondEndpoint, RespondRequest;
    Interrupt => InterruptEndpoint, InterruptRequest;
    Configure => ConfigureEndpoint, ConfigureRequest;
    Close => CloseEndpoint, CloseRequest;
    Reconcile => ReconcileEndpoint, ReconcileRequest;
    AuthStatus => AuthStatusEndpoint, AuthStatusRequest;
    AuthBegin => AuthBeginEndpoint, AuthBeginRequest;
    AuthContinue => AuthContinueEndpoint, AuthContinueRequest;
    AuthCancel => AuthCancelEndpoint, AuthCancelRequest;
}

/// The `harness-recovery/v1` operation and request frame of `request`.
///
/// # Errors
///
/// Returns an error when the request cannot be encoded.
pub fn encode_recovery_request(
    request: &HarnessRecoveryRequest,
) -> Result<(bmux_plugin_sdk::OperationId, Vec<u8>), HarnessContractError> {
    match request.kind {
        HarnessRecoveryRequestKind::PrepareResume { .. } => Ok((
            recovery_contract::OP_PREPARE_RESUME,
            request_frame::<recovery::PrepareResumeEndpoint>(&recovery::PrepareResumeRequest {
                request: request.clone(),
            })?,
        )),
        HarnessRecoveryRequestKind::ReleaseTransport { .. } => Ok((
            recovery_contract::OP_RELEASE_TRANSPORT,
            request_frame::<recovery::ReleaseTransportEndpoint>(
                &recovery::ReleaseTransportRequest {
                    request: request.clone(),
                },
            )?,
        )),
    }
}

/// Decode the `harness-recovery/v1` request frame sent to `operation`.
///
/// # Errors
///
/// Rejects unknown operations, malformed frames and a kind naming another operation.
pub fn decode_recovery_request(
    operation: &str,
    payload: &[u8],
) -> Result<HarnessRecoveryRequest, HarnessContractError> {
    let request = if operation == recovery_contract::OP_PREPARE_RESUME.as_str() {
        let request = decode_request_frame::<recovery::PrepareResumeEndpoint>(payload)?.request;
        matches!(
            request.kind,
            HarnessRecoveryRequestKind::PrepareResume { .. }
        )
        .then_some(request)
    } else if operation == recovery_contract::OP_RELEASE_TRANSPORT.as_str() {
        let request = decode_request_frame::<recovery::ReleaseTransportEndpoint>(payload)?.request;
        matches!(
            request.kind,
            HarnessRecoveryRequestKind::ReleaseTransport { .. }
        )
        .then_some(request)
    } else {
        None
    };
    request.ok_or(HarnessContractError::OperationMismatch)
}

/// The `harness-candidates/v1` `discover_candidates` request frame.
///
/// # Errors
///
/// Returns an error when the request cannot be encoded.
pub fn encode_discover_candidates_request(
    request: &HarnessCandidatesRequest,
) -> Result<Vec<u8>, HarnessContractError> {
    request_frame::<candidates::DiscoverCandidatesEndpoint>(
        &candidates::DiscoverCandidatesRequest {
            request: request.clone(),
        },
    )
}

/// Decode the `discover_candidates` request frame.
///
/// # Errors
///
/// Rejects malformed or oversized frames.
pub fn decode_discover_candidates_request(
    payload: &[u8],
) -> Result<HarnessCandidatesRequest, HarnessContractError> {
    decode_request_frame::<candidates::DiscoverCandidatesEndpoint>(payload)
        .map(|request| request.request)
}

/// The `harness-candidates/v1` `prepare_candidate` request frame.
///
/// # Errors
///
/// Returns an error when the request cannot be encoded.
pub fn encode_prepare_candidate_request(
    request: &HarnessPrepareCandidateRequest,
) -> Result<Vec<u8>, HarnessContractError> {
    request_frame::<candidates::PrepareCandidateEndpoint>(&candidates::PrepareCandidateRequest {
        request: request.clone(),
    })
}

/// Decode the `prepare_candidate` request frame.
///
/// # Errors
///
/// Rejects malformed or oversized frames.
pub fn decode_prepare_candidate_request(
    payload: &[u8],
) -> Result<HarnessPrepareCandidateRequest, HarnessContractError> {
    decode_request_frame::<candidates::PrepareCandidateEndpoint>(payload)
        .map(|request| request.request)
}

/// The `harness-models/v1` request frame of the operation `request` names.
///
/// # Errors
///
/// Returns an error when the request cannot be encoded.
pub fn encode_models_request(
    request: &HarnessModelsRequest,
) -> Result<Vec<u8>, HarnessContractError> {
    if request.kind.operation() == models_contract::OP_DISCOVER_MODELS.as_str() {
        request_frame::<models::DiscoverModelsEndpoint>(&models::DiscoverModelsRequest {
            request: request.clone(),
        })
    } else {
        request_frame::<models::OpenSelectedEndpoint>(&models::OpenSelectedRequest {
            request: request.clone(),
        })
    }
}

/// Decode the `harness-models/v1` request frame sent to `operation`.
///
/// # Errors
///
/// Rejects unknown operations, malformed frames and a kind naming another operation.
pub fn decode_models_request(
    operation: &str,
    payload: &[u8],
) -> Result<HarnessModelsRequest, HarnessContractError> {
    let request = if operation == models_contract::OP_DISCOVER_MODELS.as_str() {
        decode_request_frame::<models::DiscoverModelsEndpoint>(payload)?.request
    } else if operation == models_contract::OP_OPEN_SELECTED.as_str() {
        decode_request_frame::<models::OpenSelectedEndpoint>(payload)?.request
    } else {
        return Err(HarnessContractError::OperationMismatch);
    };
    if request.kind.operation() != operation {
        return Err(HarnessContractError::OperationMismatch);
    }
    Ok(request)
}

/// The `harness-tool-queue/v1` request frame of the operation `request` names.
///
/// # Errors
///
/// Returns an error when the request cannot be encoded.
pub fn encode_tool_queue_request(
    request: &ManagedToolQueueRequest,
) -> Result<Vec<u8>, HarnessContractError> {
    match request {
        ManagedToolQueueRequest::Bind { .. } => {
            request_frame::<tool_queue::BindEndpoint>(&tool_queue::BindRequest {
                request: request.clone(),
            })
        }
        ManagedToolQueueRequest::Drain { .. } => {
            request_frame::<tool_queue::DrainEndpoint>(&tool_queue::DrainRequest {
                request: request.clone(),
            })
        }
        ManagedToolQueueRequest::Complete { .. } => {
            request_frame::<tool_queue::CompleteEndpoint>(&tool_queue::CompleteRequest {
                request: request.clone(),
            })
        }
        ManagedToolQueueRequest::Revoke { .. } => {
            request_frame::<tool_queue::RevokeEndpoint>(&tool_queue::RevokeRequest {
                request: request.clone(),
            })
        }
    }
}

/// Decode the `harness-tool-queue/v1` request frame sent to `operation`.
///
/// # Errors
///
/// Rejects unknown operations, malformed frames and a request naming another operation.
pub fn decode_tool_queue_request(
    operation: &str,
    payload: &[u8],
) -> Result<ManagedToolQueueRequest, HarnessContractError> {
    let request = if operation == tool_queue_contract::OP_BIND.as_str() {
        decode_request_frame::<tool_queue::BindEndpoint>(payload)?.request
    } else if operation == tool_queue_contract::OP_DRAIN.as_str() {
        decode_request_frame::<tool_queue::DrainEndpoint>(payload)?.request
    } else if operation == tool_queue_contract::OP_COMPLETE.as_str() {
        decode_request_frame::<tool_queue::CompleteEndpoint>(payload)?.request
    } else if operation == tool_queue_contract::OP_REVOKE.as_str() {
        decode_request_frame::<tool_queue::RevokeEndpoint>(payload)?.request
    } else {
        return Err(HarnessContractError::OperationMismatch);
    };
    if request.operation() != operation {
        return Err(HarnessContractError::OperationMismatch);
    }
    Ok(request)
}

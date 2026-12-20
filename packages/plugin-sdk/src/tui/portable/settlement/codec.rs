//! Crossing settlement [`Request`] and [`Response`] as `tui-frontend-settlement/v1`
//! operations.
//!
//! An execution carries the exact `tui-frontend/v5` call it runs, and a result the exact
//! frontend response frame, as base64 strings.

use super::contract::{self, client};
use super::{
    FrontendRequest, FrontendResult, LedgerError, PluginCommandError, PluginResult, Request,
    Response, ResponseId, SettlementState,
};
use crate::definition::extensions::{
    decode_extension_call, endpoint_extension_call, endpoint_extension_response,
};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;

impl From<ResponseId> for contract::ResponseId {
    fn from(id: ResponseId) -> Self {
        Self {
            session_id: id.session_id.into(),
            sequence: id.sequence,
        }
    }
}

impl From<contract::ResponseId> for ResponseId {
    fn from(id: contract::ResponseId) -> Self {
        Self {
            session_id: id.session_id.into_inner(),
            sequence: id.sequence,
        }
    }
}

impl From<LedgerError> for contract::LedgerError {
    fn from(error: LedgerError) -> Self {
        match error {
            LedgerError::InvalidIdentity => Self::InvalidIdentity,
            LedgerError::ConflictingDuplicate => Self::ConflictingDuplicate,
            LedgerError::Capacity => Self::Capacity,
            LedgerError::AdmissionClosed => Self::AdmissionClosed,
            LedgerError::UnknownResponse => Self::UnknownResponse,
            LedgerError::Unsettled => Self::Unsettled,
            LedgerError::InvalidRequest => Self::InvalidRequest,
        }
    }
}

impl From<contract::LedgerError> for LedgerError {
    fn from(error: contract::LedgerError) -> Self {
        match error {
            contract::LedgerError::InvalidIdentity => Self::InvalidIdentity,
            contract::LedgerError::ConflictingDuplicate => Self::ConflictingDuplicate,
            contract::LedgerError::Capacity => Self::Capacity,
            contract::LedgerError::AdmissionClosed => Self::AdmissionClosed,
            contract::LedgerError::UnknownResponse => Self::UnknownResponse,
            contract::LedgerError::Unsettled => Self::Unsettled,
            contract::LedgerError::InvalidRequest => Self::InvalidRequest,
        }
    }
}

impl From<SettlementState> for contract::SettlementState {
    fn from(state: SettlementState) -> Self {
        match state {
            SettlementState::Pending => Self::Pending,
            SettlementState::Settled => Self::Settled,
            SettlementState::RecoveryRequired => Self::RecoveryRequired,
        }
    }
}

impl From<contract::SettlementState> for SettlementState {
    fn from(state: contract::SettlementState) -> Self {
        match state {
            contract::SettlementState::Pending => Self::Pending,
            contract::SettlementState::Settled => Self::Settled,
            contract::SettlementState::RecoveryRequired => Self::RecoveryRequired,
        }
    }
}

impl From<&FrontendResult> for contract::FrontendResult {
    fn from(result: &FrontendResult) -> Self {
        match result {
            FrontendResult::Completed(frame) => Self::Completed(BASE64.encode(frame)),
            FrontendResult::Failed(error) => Self::Failed((*error).into()),
        }
    }
}

fn frontend_result(result: contract::FrontendResult) -> Option<FrontendResult> {
    Some(match result {
        contract::FrontendResult::Completed(frame) => {
            FrontendResult::Completed(BASE64.decode(frame).ok()?)
        }
        contract::FrontendResult::Failed(error) => FrontendResult::Failed(error.into()),
    })
}

impl FrontendResult {
    /// The bytes a ledger retains for this result: its encoded wire value.
    ///
    /// # Errors
    /// Returns an error when the result cannot be encoded.
    pub fn retained(&self) -> PluginResult<Vec<u8>> {
        bmux_plugin_sdk::encode_service_message(&contract::FrontendResult::from(self))
            .map_err(|_| PluginCommandError::failed("frontend correlated result encoding failed"))
    }

    /// Read bytes made by [`Self::retained`]; `None` when they are not a result.
    #[must_use]
    pub fn from_retained(bytes: &[u8]) -> Option<Self> {
        bmux_plugin_sdk::decode_service_message(bytes)
            .ok()
            .and_then(frontend_result)
    }
}

impl Request {
    /// This request's extension call: the generated client's invocation of the
    /// operation it is.
    ///
    /// # Errors
    /// Returns an error when the request cannot be encoded.
    pub fn call(&self) -> PluginResult<Vec<u8>> {
        match self {
            Self::Execute { id, request } => {
                endpoint_extension_call::<client::ExecuteEndpoint>(&client::ExecuteRequest {
                    request: contract::ExecuteRequest {
                        id: (*id).into(),
                        request: BASE64.encode(request.call()?),
                    },
                })
            }
            Self::ObserveResponse { id } => {
                endpoint_extension_call::<client::ObserveResponseEndpoint>(
                    &client::ObserveResponseRequest { id: (*id).into() },
                )
            }
            Self::CommitResponse { id } => {
                endpoint_extension_call::<client::CommitResponseEndpoint>(
                    &client::CommitResponseRequest { id: (*id).into() },
                )
            }
            Self::Settle { session_id, limit } => {
                endpoint_extension_call::<client::SettleEndpoint>(&client::SettleRequest {
                    request: contract::SettleRequest {
                        session_id: (*session_id).into(),
                        limit: *limit,
                    },
                })
            }
            Self::CloseAdmission { session_id } => endpoint_extension_call::<
                client::CloseAdmissionEndpoint,
            >(&client::CloseAdmissionRequest {
                session_id: (*session_id).into(),
            }),
        }
    }

    /// Read a settlement call within the existing request byte budget, before any admission
    /// or side effect.
    ///
    /// # Errors
    /// Rejects oversize, malformed and invalid bounded-control requests, and frontend calls
    /// that are not this contract's.
    pub fn decode_call(bytes: &[u8]) -> Result<Self, LedgerError> {
        use crate::decode_endpoint_request_payload as decode;
        if bytes.len() > crate::SERVICE_BRIDGE_MAX_REQUEST_BYTES {
            return Err(LedgerError::Capacity);
        }
        let invocation = decode_extension_call(bytes)
            .filter(|invocation| invocation.interface_id == contract::INTERFACE_ID_STR)
            .ok_or(LedgerError::InvalidRequest)?;
        let (operation, frame) = (invocation.operation.as_str(), &invocation.payload);
        let is = |endpoint: bmux_plugin_sdk::OperationId| operation == endpoint.as_str();
        let invalid = |_| LedgerError::InvalidRequest;
        let request = if is(contract::OP_EXECUTE) {
            let call = decode::<client::ExecuteEndpoint>(frame)
                .map_err(invalid)?
                .request;
            let request = BASE64
                .decode(call.request)
                .ok()
                .and_then(|call| FrontendRequest::decode_call(&call))
                .ok_or(LedgerError::InvalidRequest)?;
            Self::Execute {
                id: call.id.into(),
                request: Box::new(request),
            }
        } else if is(contract::OP_OBSERVE_RESPONSE) {
            let call = decode::<client::ObserveResponseEndpoint>(frame).map_err(invalid)?;
            Self::ObserveResponse { id: call.id.into() }
        } else if is(contract::OP_COMMIT_RESPONSE) {
            let call = decode::<client::CommitResponseEndpoint>(frame).map_err(invalid)?;
            Self::CommitResponse { id: call.id.into() }
        } else if is(contract::OP_SETTLE) {
            let call = decode::<client::SettleEndpoint>(frame)
                .map_err(invalid)?
                .request;
            Self::Settle {
                session_id: call.session_id.into_inner(),
                limit: call.limit,
            }
        } else if is(contract::OP_CLOSE_ADMISSION) {
            let call = decode::<client::CloseAdmissionEndpoint>(frame).map_err(invalid)?;
            Self::CloseAdmission {
                session_id: call.session_id.into_inner(),
            }
        } else {
            return Err(LedgerError::InvalidRequest);
        };
        request.validate()?;
        Ok(request)
    }

    const fn validate(&self) -> Result<(), LedgerError> {
        match self {
            Self::Execute { id, .. }
            | Self::ObserveResponse { id }
            | Self::CommitResponse { id } => {
                if id.session_id.is_nil() || id.sequence == 0 {
                    return Err(LedgerError::InvalidIdentity);
                }
            }
            Self::Settle { session_id, limit } => {
                if session_id.is_nil() || *limit == 0 || *limit > 32 {
                    return Err(LedgerError::InvalidRequest);
                }
            }
            Self::CloseAdmission { session_id } => {
                if session_id.is_nil() {
                    return Err(LedgerError::InvalidIdentity);
                }
            }
        }
        Ok(())
    }
}

impl Response {
    /// This response's frame. Every settlement operation answers a `response`, so the frame
    /// does not depend on the operation.
    ///
    /// # Errors
    /// Returns an error when the response cannot be encoded.
    pub fn frame(&self) -> PluginResult<Vec<u8>> {
        let response = match self {
            Self::Pending { id } => contract::Response::Pending((*id).into()),
            Self::Result {
                id,
                result,
                committed,
            } => contract::Response::Result {
                id: (*id).into(),
                result: result.into(),
                committed: *committed,
            },
            Self::Retired { id } => contract::Response::Retired((*id).into()),
            Self::Committed {
                id,
                already_committed,
            } => contract::Response::Committed {
                id: (*id).into(),
                already_committed: *already_committed,
            },
            Self::Settlement { session_id, state } => contract::Response::Settlement {
                session_id: (*session_id).into(),
                state: (*state).into(),
            },
            Self::AdmissionClosed { session_id } => {
                contract::Response::AdmissionClosed((*session_id).into())
            }
            Self::Rejected { error } => contract::Response::Rejected((*error).into()),
        };
        endpoint_extension_response::<client::ExecuteEndpoint>(&response)
    }

    /// Read a settlement response frame.
    ///
    /// # Errors
    /// Returns an error when `frame` is not a settlement response frame.
    pub fn decode(frame: &[u8]) -> PluginResult<Self> {
        let invalid = || PluginCommandError::failed("invalid frontend settlement response");
        let response = crate::decode_endpoint_response_payload::<client::ExecuteEndpoint>(frame)
            .map_err(|_| invalid())?;
        Ok(match response {
            contract::Response::Pending(id) => Self::Pending { id: id.into() },
            contract::Response::Result {
                id,
                result,
                committed,
            } => Self::Result {
                id: id.into(),
                result: frontend_result(result).ok_or_else(invalid)?,
                committed,
            },
            contract::Response::Retired(id) => Self::Retired { id: id.into() },
            contract::Response::Committed {
                id,
                already_committed,
            } => Self::Committed {
                id: id.into(),
                already_committed,
            },
            contract::Response::Settlement { session_id, state } => Self::Settlement {
                session_id: session_id.into_inner(),
                state: state.into(),
            },
            contract::Response::AdmissionClosed(session_id) => Self::AdmissionClosed {
                session_id: session_id.into_inner(),
            },
            contract::Response::Rejected(error) => Self::Rejected {
                error: error.into(),
            },
        })
    }
}

//! Invocation-bound product TUI host contract, `tui-host/v1` ([`contract`]).
//!
//! Declared in `bpdl/tui-host.bpdl`. No daemon or Tokio handles cross it. [`Request`] and
//! [`Response`] are the routing types on each side; a call is sent as the operation it is.
mod retained_callbacks;
pub(super) use retained_callbacks::RetainedCallbacks;

use super::{
    PluginSessionViewSubscriptionRequest, PluginSessionViewUpdate,
    PluginStructuredGenerationFailure, PluginStructuredGenerationRequest,
    PluginStructuredGenerationResult, PluginTuiHost, PluginTuiHostError, SessionId,
};
use bmux_plugin_sdk::definition::PluginHostServices;
use serde::{Deserialize, Serialize};
/// The TUI host contract generated from `bpdl/tui-host.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/tui_host.rs"));
}

/// Interface identity, operations and endpoints of `tui-host/v1`.
pub use bpdl::tui_host as contract;

/// Capability a host call to this contract names.
pub const CAPABILITY: &str = "bcode.tui.host";

mod wire {
    //! Crossing [`Request`] and [`Response`] as `tui-host/v1` operations.
    //!
    //! A request is sent as the operation it is, carrying that operation's checked request
    //! frame; its response is that operation's response frame. Payloads owned by other
    //! models cross as their JSON.

    use super::contract::{self, client};
    use super::{
        GenerationStatus, PluginStructuredGenerationFailure, PluginTuiHostError, Request, Response,
    };
    use bmux_plugin_sdk::TypedServiceEndpoint;
    use serde::Serialize;
    use serde::de::DeserializeOwned;

    impl From<PluginTuiHostError> for contract::HostError {
        fn from(error: PluginTuiHostError) -> Self {
            match error {
                PluginTuiHostError::Unsupported(message) => Self::Unsupported(message),
                PluginTuiHostError::PermissionDenied(message) => Self::PermissionDenied(message),
                PluginTuiHostError::InvalidRequest(message) => Self::InvalidRequest(message),
                PluginTuiHostError::Internal(message) => Self::Internal(message),
                PluginTuiHostError::Generation(failure) => match serde_json::to_value(&failure) {
                    Ok(value) => Self::GenerationFailed(value),
                    Err(_) => Self::Internal(failure.message),
                },
            }
        }
    }

    impl From<contract::HostError> for PluginTuiHostError {
        fn from(error: contract::HostError) -> Self {
            match error {
                contract::HostError::Unsupported(message) => Self::Unsupported(message),
                contract::HostError::PermissionDenied(message) => Self::PermissionDenied(message),
                contract::HostError::InvalidRequest(message) => Self::InvalidRequest(message),
                contract::HostError::Internal(message) => Self::Internal(message),
                contract::HostError::GenerationFailed(failure) => {
                    serde_json::from_value::<PluginStructuredGenerationFailure>(failure)
                        .map_or_else(|_| protocol(), Self::Generation)
                }
            }
        }
    }

    fn protocol() -> PluginTuiHostError {
        super::protocol_error()
    }

    fn json<T: Serialize>(value: &T) -> Result<serde_json::Value, PluginTuiHostError> {
        serde_json::to_value(value).map_err(|_| protocol())
    }

    fn value<T: DeserializeOwned>(value: serde_json::Value) -> Option<T> {
        serde_json::from_value(value).ok()
    }

    fn frame<E: TypedServiceEndpoint>(
        request: &E::Request,
    ) -> Result<(String, Vec<u8>), PluginTuiHostError> {
        crate::endpoint_request_payload::<E>(request)
            .map(|payload| (E::OPERATION.as_str().to_owned(), payload))
            .map_err(|_| protocol())
    }

    fn decoded<E: TypedServiceEndpoint>(payload: &[u8]) -> Option<E::Request>
    where
        E::Request: DeserializeOwned,
    {
        crate::decode_endpoint_request_payload::<E>(payload).ok()
    }

    fn respond<E: TypedServiceEndpoint>(
        response: &E::Response,
    ) -> Result<Vec<u8>, PluginTuiHostError>
    where
        E::Response: Serialize,
    {
        bmux_plugin_sdk::encode_service_message(response)
            .map(|payload| bmux_plugin_sdk::service_contract::encode_response(&payload))
            .map_err(|_| protocol())
    }

    fn answer<E: TypedServiceEndpoint>(payload: &[u8]) -> Option<E::Response> {
        crate::decode_endpoint_response_payload::<E>(payload).ok()
    }

    type WireResult<T> = Result<T, contract::HostError>;

    fn wire<T, U>(
        result: Result<T, PluginTuiHostError>,
        map: impl FnOnce(T) -> Result<U, PluginTuiHostError>,
    ) -> Result<WireResult<U>, PluginTuiHostError> {
        match result {
            Ok(value) => map(value).map(Ok),
            Err(error) => Ok(Err(error.into())),
        }
    }

    fn domain<T, U>(
        result: WireResult<T>,
        map: impl FnOnce(T) -> Option<U>,
    ) -> Option<Result<U, PluginTuiHostError>> {
        match result {
            Ok(value) => map(value).map(Ok),
            Err(error) => Some(Err(error.into())),
        }
    }

    impl Request {
        /// The operation this request is sent as, and its checked request frame.
        ///
        /// # Errors
        ///
        /// Returns a protocol error when the request cannot be encoded.
        pub fn call(&self) -> Result<(String, Vec<u8>), PluginTuiHostError> {
            match self {
                Self::CopyText { text } => {
                    frame::<client::CopyTextEndpoint>(&client::CopyTextRequest {
                        text: text.clone(),
                    })
                }
                Self::Redraw {} => frame::<client::RedrawEndpoint>(&()),
                Self::GenerationOptions {} => frame::<client::GenerationOptionsEndpoint>(&()),
                Self::SubscribeSession { request } => {
                    frame::<client::SubscribeSessionEndpoint>(&client::SubscribeSessionRequest {
                        request: json(request)?,
                    })
                }
                Self::PollSession { subscription } => {
                    frame::<client::PollSessionEndpoint>(&client::PollSessionRequest {
                        subscription: (*subscription).into(),
                    })
                }
                Self::CloseSession { subscription } => {
                    frame::<client::CloseSessionEndpoint>(&client::CloseSessionRequest {
                        subscription: (*subscription).into(),
                    })
                }
                Self::StartGeneration { request } => {
                    frame::<client::StartGenerationEndpoint>(&client::StartGenerationRequest {
                        request: json(request)?,
                    })
                }
                Self::PollGeneration { generation } => {
                    frame::<client::PollGenerationEndpoint>(&client::PollGenerationRequest {
                        generation: (*generation).into(),
                    })
                }
                Self::CancelGeneration { generation } => {
                    frame::<client::CancelGenerationEndpoint>(&client::CancelGenerationRequest {
                        generation: (*generation).into(),
                    })
                }
                Self::ValidateJudgementSetup { selection } => {
                    frame::<client::ValidateJudgementSetupEndpoint>(
                        &client::ValidateJudgementSetupRequest {
                            selection: json(selection)?,
                        },
                    )
                }
                Self::JudgementSetup {} => frame::<client::JudgementSetupEndpoint>(&()),
                Self::UsageReport { query } => {
                    frame::<client::UsageReportEndpoint>(&client::UsageReportRequest {
                        query: json(query)?,
                    })
                }
                Self::CollectUsage { session_id, query } => {
                    frame::<client::CollectUsageEndpoint>(&client::CollectUsageRequest {
                        request: contract::CollectUsageRequest {
                            session_id: (*session_id).into(),
                            query: json(query)?,
                        },
                    })
                }
                Self::PrepareFreshSession { existing } => {
                    frame::<client::PrepareFreshSessionEndpoint>(
                        &client::PrepareFreshSessionRequest {
                            existing: existing.map(Into::into),
                        },
                    )
                }
                Self::SessionWorkingDocument { request } => {
                    frame::<client::SessionWorkingDocumentEndpoint>(
                        &client::SessionWorkingDocumentRequest {
                            request: json(request)?,
                        },
                    )
                }
                Self::GenerateStructuredOutput { request } => {
                    frame::<client::GenerateStructuredOutputEndpoint>(
                        &client::GenerateStructuredOutputRequest {
                            request: json(request)?,
                        },
                    )
                }
            }
        }

        /// Read a call of `operation` carrying `payload`; `None` when either is not the
        /// contract's.
        #[must_use]
        pub fn decode(operation: &str, payload: &[u8]) -> Option<Self> {
            let is = |endpoint: bmux_plugin_sdk::OperationId| operation == endpoint.as_str();
            if is(contract::OP_COPY_TEXT) {
                let call = decoded::<client::CopyTextEndpoint>(payload)?;
                Some(Self::CopyText { text: call.text })
            } else if is(contract::OP_REDRAW) {
                decoded::<client::RedrawEndpoint>(payload).map(|()| Self::Redraw {})
            } else if is(contract::OP_GENERATION_OPTIONS) {
                decoded::<client::GenerationOptionsEndpoint>(payload)
                    .map(|()| Self::GenerationOptions {})
            } else if is(contract::OP_SUBSCRIBE_SESSION) {
                let call = decoded::<client::SubscribeSessionEndpoint>(payload)?;
                Some(Self::SubscribeSession {
                    request: value(call.request)?,
                })
            } else if is(contract::OP_POLL_SESSION) {
                let call = decoded::<client::PollSessionEndpoint>(payload)?;
                Some(Self::PollSession {
                    subscription: call.subscription.into_inner(),
                })
            } else if is(contract::OP_CLOSE_SESSION) {
                let call = decoded::<client::CloseSessionEndpoint>(payload)?;
                Some(Self::CloseSession {
                    subscription: call.subscription.into_inner(),
                })
            } else if is(contract::OP_START_GENERATION) {
                let call = decoded::<client::StartGenerationEndpoint>(payload)?;
                Some(Self::StartGeneration {
                    request: value(call.request)?,
                })
            } else if is(contract::OP_POLL_GENERATION) {
                let call = decoded::<client::PollGenerationEndpoint>(payload)?;
                Some(Self::PollGeneration {
                    generation: call.generation.into_inner(),
                })
            } else if is(contract::OP_CANCEL_GENERATION) {
                let call = decoded::<client::CancelGenerationEndpoint>(payload)?;
                Some(Self::CancelGeneration {
                    generation: call.generation.into_inner(),
                })
            } else if is(contract::OP_VALIDATE_JUDGEMENT_SETUP) {
                let call = decoded::<client::ValidateJudgementSetupEndpoint>(payload)?;
                Some(Self::ValidateJudgementSetup {
                    selection: value(call.selection)?,
                })
            } else if is(contract::OP_JUDGEMENT_SETUP) {
                decoded::<client::JudgementSetupEndpoint>(payload).map(|()| Self::JudgementSetup {})
            } else if is(contract::OP_USAGE_REPORT) {
                let call = decoded::<client::UsageReportEndpoint>(payload)?;
                Some(Self::UsageReport {
                    query: value(call.query)?,
                })
            } else if is(contract::OP_COLLECT_USAGE) {
                let call = decoded::<client::CollectUsageEndpoint>(payload)?;
                Some(Self::CollectUsage {
                    session_id: call.request.session_id.into(),
                    query: value(call.request.query)?,
                })
            } else if is(contract::OP_PREPARE_FRESH_SESSION) {
                let call = decoded::<client::PrepareFreshSessionEndpoint>(payload)?;
                Some(Self::PrepareFreshSession {
                    existing: call.existing.map(Into::into),
                })
            } else if is(contract::OP_SESSION_WORKING_DOCUMENT) {
                let call = decoded::<client::SessionWorkingDocumentEndpoint>(payload)?;
                Some(Self::SessionWorkingDocument {
                    request: value(call.request)?,
                })
            } else if is(contract::OP_GENERATE_STRUCTURED_OUTPUT) {
                let call = decoded::<client::GenerateStructuredOutputEndpoint>(payload)?;
                Some(Self::GenerateStructuredOutput {
                    request: value(call.request)?,
                })
            } else {
                None
            }
        }
    }

    impl Response {
        /// This response's frame (the response of the operation it answers).
        ///
        /// # Errors
        ///
        /// Returns a protocol error when the response cannot be encoded.
        pub fn frame(&self) -> Result<Vec<u8>, PluginTuiHostError> {
            match self.clone() {
                Self::CopyText(result) => respond::<client::CopyTextEndpoint>(&wire(result, Ok)?),
                Self::Redrawn => respond::<client::RedrawEndpoint>(&()),
                Self::GenerationOptions(options) => {
                    respond::<client::GenerationOptionsEndpoint>(&options)
                }
                Self::Subscribed(result) => {
                    respond::<client::SubscribeSessionEndpoint>(&wire(result, |id| Ok(id.into()))?)
                }
                Self::SessionUpdate(result) => {
                    respond::<client::PollSessionEndpoint>(&wire(result, |update| json(&update))?)
                }
                Self::Closed(result) => respond::<client::CloseSessionEndpoint>(&wire(result, Ok)?),
                Self::GenerationStarted(result) => {
                    respond::<client::StartGenerationEndpoint>(&wire(result, |id| Ok(id.into()))?)
                }
                Self::GenerationStatus(result) => {
                    respond::<client::PollGenerationEndpoint>(&wire(result, |status| {
                        Ok(contract::GenerationStatus {
                            session_id: status.session_id.map(Into::into),
                            result: status
                                .result
                                .map(|result| wire(result, |result| json(&result)))
                                .transpose()?,
                        })
                    })?)
                }
                Self::CancellationRequested(result) => {
                    respond::<client::CancelGenerationEndpoint>(&wire(result, Ok)?)
                }
                Self::ValidateJudgementSetup(result) => {
                    respond::<client::ValidateJudgementSetupEndpoint>(&wire(result, Ok)?)
                }
                Self::JudgementSetup(result) => {
                    respond::<client::JudgementSetupEndpoint>(&wire(result, |catalog| {
                        json(&catalog)
                    })?)
                }
                Self::UsageReport(result) => {
                    respond::<client::UsageReportEndpoint>(&wire(result, |report| json(&report))?)
                }
                Self::CollectUsage(result) => {
                    respond::<client::CollectUsageEndpoint>(&wire(result, |page| json(&page))?)
                }
                Self::PrepareFreshSession(result) => {
                    respond::<client::PrepareFreshSessionEndpoint>(&wire(result, |id| {
                        Ok(id.into())
                    })?)
                }
                Self::SessionWorkingDocument(result) => {
                    respond::<client::SessionWorkingDocumentEndpoint>(&wire(result, |document| {
                        json(&document)
                    })?)
                }
                Self::GenerateStructuredOutput(result) => {
                    respond::<client::GenerateStructuredOutputEndpoint>(&wire(result, |output| {
                        json(&output)
                    })?)
                }
            }
        }

        /// Read the response frame of `operation`; `None` when it is not the contract's
        /// or does not read back.
        #[must_use]
        pub fn decode(operation: &str, payload: &[u8]) -> Option<Self> {
            let is = |endpoint: bmux_plugin_sdk::OperationId| operation == endpoint.as_str();
            if is(contract::OP_COPY_TEXT) {
                Some(Self::CopyText(domain(
                    answer::<client::CopyTextEndpoint>(payload)?,
                    Some,
                )?))
            } else if is(contract::OP_REDRAW) {
                answer::<client::RedrawEndpoint>(payload).map(|()| Self::Redrawn)
            } else if is(contract::OP_GENERATION_OPTIONS) {
                answer::<client::GenerationOptionsEndpoint>(payload).map(Self::GenerationOptions)
            } else if is(contract::OP_SUBSCRIBE_SESSION) {
                Some(Self::Subscribed(domain(
                    answer::<client::SubscribeSessionEndpoint>(payload)?,
                    |id| Some(id.into_inner()),
                )?))
            } else if is(contract::OP_POLL_SESSION) {
                Some(Self::SessionUpdate(domain(
                    answer::<client::PollSessionEndpoint>(payload)?,
                    value,
                )?))
            } else if is(contract::OP_CLOSE_SESSION) {
                Some(Self::Closed(domain(
                    answer::<client::CloseSessionEndpoint>(payload)?,
                    Some,
                )?))
            } else if is(contract::OP_START_GENERATION) {
                Some(Self::GenerationStarted(domain(
                    answer::<client::StartGenerationEndpoint>(payload)?,
                    |id| Some(id.into_inner()),
                )?))
            } else if is(contract::OP_POLL_GENERATION) {
                Some(Self::GenerationStatus(domain(
                    answer::<client::PollGenerationEndpoint>(payload)?,
                    |status| {
                        let result = match status.result {
                            Some(result) => Some(domain(result, value)?),
                            None => None,
                        };
                        Some(Box::new(GenerationStatus {
                            session_id: status.session_id.map(Into::into),
                            result,
                        }))
                    },
                )?))
            } else if is(contract::OP_CANCEL_GENERATION) {
                Some(Self::CancellationRequested(domain(
                    answer::<client::CancelGenerationEndpoint>(payload)?,
                    Some,
                )?))
            } else if is(contract::OP_VALIDATE_JUDGEMENT_SETUP) {
                Some(Self::ValidateJudgementSetup(domain(
                    answer::<client::ValidateJudgementSetupEndpoint>(payload)?,
                    Some,
                )?))
            } else if is(contract::OP_JUDGEMENT_SETUP) {
                Some(Self::JudgementSetup(domain(
                    answer::<client::JudgementSetupEndpoint>(payload)?,
                    value,
                )?))
            } else if is(contract::OP_USAGE_REPORT) {
                Some(Self::UsageReport(domain(
                    answer::<client::UsageReportEndpoint>(payload)?,
                    value,
                )?))
            } else if is(contract::OP_COLLECT_USAGE) {
                Some(Self::CollectUsage(domain(
                    answer::<client::CollectUsageEndpoint>(payload)?,
                    value,
                )?))
            } else if is(contract::OP_PREPARE_FRESH_SESSION) {
                Some(Self::PrepareFreshSession(domain(
                    answer::<client::PrepareFreshSessionEndpoint>(payload)?,
                    |id| Some(id.into()),
                )?))
            } else if is(contract::OP_SESSION_WORKING_DOCUMENT) {
                Some(Self::SessionWorkingDocument(domain(
                    answer::<client::SessionWorkingDocumentEndpoint>(payload)?,
                    value,
                )?))
            } else if is(contract::OP_GENERATE_STRUCTURED_OUTPUT) {
                Some(Self::GenerateStructuredOutput(domain(
                    answer::<client::GenerateStructuredOutputEndpoint>(payload)?,
                    value,
                )?))
            } else {
                None
            }
        }
    }
}
/// Maximum callback bytes.
pub const MAX_BYTES: usize = crate::SERVICE_BRIDGE_MAX_REQUEST_BYTES;
/// One TUI host callback, as the operation it is sent as ([`Request::call`]).
#[derive(Debug, Clone)]
pub enum Request {
    /// Copy text using the exact frontend-owned clipboard policy.
    CopyText {
        text: String,
    },
    /// Invalidate the owning frontend only.
    Redraw {},
    /// Open one bounded semantic session observer on the actual host.
    SubscribeSession {
        request: PluginSessionViewSubscriptionRequest,
    },
    /// Read one observer update without replay or implicit resubscription.
    PollSession {
        subscription: uuid::Uuid,
    },
    /// Release one observer owned by this selected callback port.
    CloseSession {
        subscription: uuid::Uuid,
    },
    /// Which optional request fields the host's generation takes.
    GenerationOptions {},
    /// Start observable generation exactly once.
    StartGeneration {
        request: PluginStructuredGenerationRequest,
    },
    /// Read current observation and terminal outcome without starting new work.
    PollGeneration {
        generation: uuid::Uuid,
    },
    /// Request cancellation; this is not terminal acknowledgement.
    CancelGeneration {
        generation: uuid::Uuid,
    },
    ValidateJudgementSetup {
        selection: bcode_model::judgement::SetupSelection,
    },
    JudgementSetup {},
    UsageReport {
        query: bcode_usage_models::UsageQuery,
    },
    CollectUsage {
        session_id: SessionId,
        query: bcode_session_models::SessionUsageQuery,
    },
    PrepareFreshSession {
        existing: Option<SessionId>,
    },
    SessionWorkingDocument {
        request: bcode_session_models::SessionWorkingDocumentRequest,
    },
    GenerateStructuredOutput {
        request: PluginStructuredGenerationRequest,
    },
}
/// The answer to one TUI host callback ([`Response::frame`]).
#[derive(Debug, Clone)]
pub enum Response {
    CopyText(Result<(), PluginTuiHostError>),
    Redrawn,
    /// Session observer identity is meaningful only within its bound callback port.
    Subscribed(Result<uuid::Uuid, PluginTuiHostError>),
    SessionUpdate(Result<Box<Option<PluginSessionViewUpdate>>, PluginTuiHostError>),
    Closed(Result<(), PluginTuiHostError>),
    GenerationOptions(Vec<String>),
    GenerationStarted(Result<uuid::Uuid, PluginTuiHostError>),
    GenerationStatus(Result<Box<GenerationStatus>, PluginTuiHostError>),
    CancellationRequested(Result<(), PluginTuiHostError>),
    ValidateJudgementSetup(Result<bool, PluginTuiHostError>),
    JudgementSetup(Result<Box<bcode_model::judgement::SetupCatalog>, PluginTuiHostError>),
    UsageReport(Result<Box<bcode_usage_models::UsageReport>, PluginTuiHostError>),
    CollectUsage(Result<Box<bcode_session_models::SessionUsagePage>, PluginTuiHostError>),
    PrepareFreshSession(Result<SessionId, PluginTuiHostError>),
    SessionWorkingDocument(
        Result<Box<Option<bcode_session_models::SessionWorkingDocument>>, PluginTuiHostError>,
    ),
    GenerateStructuredOutput(Result<Box<PluginStructuredGenerationResult>, PluginTuiHostError>),
}
/// One bounded observation of host-owned generation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GenerationStatus {
    pub session_id: Option<SessionId>,
    pub result: Option<Result<PluginStructuredGenerationResult, PluginTuiHostError>>,
}

/// Dispatch stateless calls only on the actual frontend-owned host supplied by the caller.
pub async fn dispatch(host: &dyn PluginTuiHost, request: Request) -> Response {
    match request {
        Request::CopyText { text } => Response::CopyText(host.copy_text(text)),
        Request::Redraw {} => {
            host.request_redraw();
            Response::Redrawn
        }
        Request::GenerationOptions {} => Response::GenerationOptions(
            crate::generation::GENERATION_OPTIONS
                .map(str::to_owned)
                .to_vec(),
        ),
        Request::SubscribeSession { .. } => Response::Subscribed(Err(protocol_error())),
        Request::PollSession { .. } => Response::SessionUpdate(Err(protocol_error())),
        Request::CloseSession { .. } => Response::Closed(Err(protocol_error())),
        Request::StartGeneration { .. } => Response::GenerationStarted(Err(protocol_error())),
        Request::PollGeneration { .. } => Response::GenerationStatus(Err(protocol_error())),
        Request::CancelGeneration { .. } => Response::CancellationRequested(Err(protocol_error())),
        Request::ValidateJudgementSetup { selection } => {
            Response::ValidateJudgementSetup(host.validate_judgement_setup(selection).await)
        }
        Request::JudgementSetup {} => {
            Response::JudgementSetup(host.judgement_setup().await.map(Box::new))
        }
        Request::UsageReport { query } => {
            Response::UsageReport(host.usage_report(query).await.map(Box::new))
        }
        Request::CollectUsage { session_id, query } => {
            Response::CollectUsage(host.collect_usage(session_id, query).await.map(Box::new))
        }
        Request::PrepareFreshSession { existing } => {
            Response::PrepareFreshSession(host.prepare_fresh_session(existing).await)
        }
        Request::SessionWorkingDocument { request } => Response::SessionWorkingDocument(
            host.session_working_document(request).await.map(Box::new),
        ),
        Request::GenerateStructuredOutput { request } => Response::GenerateStructuredOutput(
            host.generate_structured_output(request).await.map(Box::new),
        ),
    }
}

#[derive(Clone)]
pub(super) struct RemoteHost {
    pub services: PluginHostServices,
}
impl RemoteHost {
    /// Execute only the explicitly synchronous presentation callbacks.
    pub(super) fn synchronous(&self, request: &Request) -> Result<Response, PluginTuiHostError> {
        let (operation, payload) = request.call()?;
        if payload.len() > MAX_BYTES {
            return Err(protocol_error());
        }
        let bytes = self
            .services
            .invoke(bmux_plugin_sdk::HostServiceRequest::new(
                CAPABILITY,
                bmux_plugin_sdk::ServiceKind::Command,
                contract::INTERFACE_ID_STR,
                &operation,
                &payload,
            ))
            .map_err(|_| protocol_error())?;
        if bytes.len() > MAX_BYTES {
            return Err(protocol_error());
        }
        Response::decode(&operation, &bytes).ok_or_else(protocol_error)
    }

    pub(super) async fn request(&self, request: Request) -> Result<Response, PluginTuiHostError> {
        let (operation, payload) = request.call()?;
        if payload.len() > MAX_BYTES {
            return Err(protocol_error());
        }
        let bytes = self
            .services
            .call_service_async(bmux_plugin_sdk::HostServiceOwnedRequest::new(
                CAPABILITY,
                bmux_plugin_sdk::ServiceKind::Command,
                contract::INTERFACE_ID_STR,
                operation.clone(),
                payload,
            ))
            .await
            .map_err(|_| {
                PluginTuiHostError::Internal(
                    "selected frontend callback failed; do not replay".to_owned(),
                )
            })?;
        if bytes.len() > MAX_BYTES {
            return Err(protocol_error());
        }
        Response::decode(&operation, &bytes).ok_or_else(protocol_error)
    }
}
fn protocol_error() -> PluginTuiHostError {
    PluginTuiHostError::InvalidRequest("invalid bounded tui host protocol".to_owned())
}

#[cfg(test)]
mod tests {
    use super::{
        CAPABILITY, GenerationStatus, PluginStructuredGenerationFailure,
        PluginStructuredGenerationRequest, PluginStructuredGenerationResult, PluginTuiHost,
        PluginTuiHostError, Request, Response, SessionId, contract,
    };
    use crate::tui::{FocusedTextFieldEditResult, TokioPluginTuiHost};
    use bmux_plugin_sdk::definition::PluginHostServices;
    use std::sync::Arc;
    use tokio::sync::mpsc;
    #[tokio::test(flavor = "current_thread")]
    async fn async_product_proxy_uses_owned_callback_only_when_polled() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&calls);
        let services = PluginHostServices::new(|_| panic!("async proxy used synchronous callback"))
            .with_async(move |request| {
                let observed = Arc::clone(&observed);
                Box::pin(async move {
                    assert_eq!(request.capability, CAPABILITY);
                    assert_eq!(request.interface, contract::INTERFACE_ID_STR);
                    assert_eq!(
                        request.operation,
                        contract::OP_PREPARE_FRESH_SESSION.as_str()
                    );
                    assert_eq!(request.kind, bmux_plugin_sdk::ServiceKind::Command);
                    let Some(Request::PrepareFreshSession { existing }) =
                        Request::decode(&request.operation, &request.payload)
                    else {
                        panic!("wrong typed callback");
                    };
                    observed.fetch_add(1, Ordering::Relaxed);
                    Ok(Response::PrepareFreshSession(Ok(existing.unwrap()))
                        .frame()
                        .unwrap())
                })
            });
        let (sender, _) = mpsc::channel(1);
        let mut host = TokioPluginTuiHost::current(sender);
        host.set_product_host(Some(services));
        let id = SessionId::new();
        let future = host.prepare_fresh_session(Some(id));
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert_eq!(future.await.unwrap(), id);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    /// A frontend whose generations are answered by `answer`; a request it does not know is
    /// refused as hosts refuse it.
    fn generating_host(
        answer: impl Fn(Request) -> Option<Response> + Send + Sync + 'static,
    ) -> TokioPluginTuiHost {
        let answer = Arc::new(answer);
        let services = PluginHostServices::new(|_| panic!("synchronous callback")).with_async(
            move |request| {
                let answer = Arc::clone(&answer);
                Box::pin(async move {
                    Request::decode(&request.operation, &request.payload)
                        .and_then(|request| answer(request))
                        .map(|response| response.frame().unwrap())
                        .ok_or_else(|| bmux_plugin_sdk::PluginError::ServiceProtocol {
                            details: "refused".to_owned(),
                        })
                })
            },
        );
        let (sender, _) = mpsc::channel(1);
        let mut host = TokioPluginTuiHost::current(sender);
        host.set_product_host(Some(services));
        host
    }

    fn generation(model: Option<&str>) -> PluginStructuredGenerationRequest {
        PluginStructuredGenerationRequest {
            source_session_id: None,
            session_name: "judge".to_owned(),
            system_prompt: "Answer.".to_owned(),
            prompt: "Which?".to_owned(),
            output_name: "choice".to_owned(),
            output_schema: serde_json::json!({"type": "object"}),
            timeout_ms: 1_000,
            model: model.map(str::to_owned),
            max_output_tokens: None,
        }
    }

    #[tokio::test]
    async fn an_older_host_is_told_apart_before_a_named_generation_starts() {
        let host = generating_host(|request| match request {
            Request::GenerateStructuredOutput { request } => {
                assert_eq!(request.model, None, "an older host never sees a name");
                Some(Response::GenerateStructuredOutput(Ok(Box::new(
                    PluginStructuredGenerationResult {
                        output: serde_json::json!({}),
                        source: None,
                        usage: None,
                    },
                ))))
            }
            Request::GenerationOptions {} => None,
            request => panic!("nothing may start: {request:?}"),
        });
        assert!(
            host.generate_structured_output(generation(None))
                .await
                .is_ok()
        );
        for refused in [
            host.generate_structured_output(generation(Some("haiku")))
                .await,
            host.generate_observable_structured_output(
                generation(Some("haiku")),
                crate::tui::PluginStructuredGenerationControl::default(),
            )
            .await,
        ] {
            assert!(
                matches!(refused, Err(PluginTuiHostError::Unsupported(_))),
                "{refused:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_named_generation_brings_its_typed_failure_to_the_plugin() {
        let failure = PluginStructuredGenerationFailure::new(
            crate::tui::PluginStructuredGenerationFailureKind::OutOfUsage,
            "no usage left",
        );
        let answered = failure.clone();
        let host = generating_host(move |request| match request {
            Request::GenerationOptions {} => Some(Response::GenerationOptions(vec![
                "model".to_owned(),
                "something newer".to_owned(),
            ])),
            Request::GenerateStructuredOutput { request } => {
                assert_eq!(request.model.as_deref(), Some("haiku"));
                Some(Response::GenerateStructuredOutput(Err(
                    PluginTuiHostError::Generation(answered.clone()),
                )))
            }
            request => panic!("unexpected {request:?}"),
        });
        assert_eq!(
            host.generate_structured_output(generation(Some("haiku")))
                .await,
            Err(PluginTuiHostError::Generation(failure))
        );
    }

    #[test]
    fn deferred_edit_admission_is_not_a_committed_mutation() {
        let pending = FocusedTextFieldEditResult::Pending;
        for unsettled in [pending, FocusedTextFieldEditResult::Unknown] {
            assert_ne!(unsettled, FocusedTextFieldEditResult::Applied);
            let bytes = serde_json::to_vec(&unsettled).unwrap();
            assert_eq!(
                serde_json::from_slice::<FocusedTextFieldEditResult>(&bytes).unwrap(),
                unsettled
            );
        }
        assert!(serde_json::from_str::<FocusedTextFieldEditResult>("\"future_result\"").is_err());
    }

    #[test]
    fn callbacks_cross_as_their_operation_and_preserve_nested_results() {
        let generation = uuid::Uuid::new_v4();
        let request = Request::CancelGeneration { generation };
        let (operation, payload) = request.call().unwrap();
        assert_eq!(operation, contract::OP_CANCEL_GENERATION.as_str());
        assert!(matches!(
            Request::decode(&operation, &payload),
            Some(Request::CancelGeneration { generation: decoded }) if decoded == generation
        ));
        assert!(Request::decode(contract::OP_REDRAW.as_str(), &payload).is_none());
        assert!(Request::decode("invoke", &payload).is_none());
        let response = Response::GenerationStatus(Ok(Box::new(GenerationStatus {
            session_id: None,
            result: Some(Err(PluginTuiHostError::PermissionDenied(
                "denied".to_owned(),
            ))),
        })));
        let frame = response.frame().unwrap();
        let decoded = Response::decode(contract::OP_POLL_GENERATION.as_str(), &frame).unwrap();
        assert!(matches!(
            decoded,
            Response::GenerationStatus(Ok(status))
                if status.session_id.is_none()
                    && status.result == Some(Err(PluginTuiHostError::PermissionDenied("denied".to_owned())))
        ));
    }
}

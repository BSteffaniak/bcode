//! Calls of the typed services a host offers an invocation beside its own.
//!
//! A call names an interface and an operation of a BPDL contract and carries that operation's
//! checked frame. The host decides, from what it admitted the invocation for, which services
//! it answers.

use bmux_plugin_sdk::TypedServiceEndpoint;

use super::invocation_host::nested_contract;
use super::invocation_services::InvocationHostPort;

pub use nested_contract::ServiceOutcome;

/// One call of a service, as the host receives it.
#[derive(Clone, PartialEq, Eq)]
pub struct NestedCall {
    /// The service.
    pub interface_id: String,
    /// Its operation.
    pub operation: String,
    /// The operation's checked request frame.
    pub request: Vec<u8>,
}

impl std::fmt::Debug for NestedCall {
    /// Leaves the request out: it may hold a credential.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NestedCall")
            .field("interface_id", &self.interface_id)
            .field("operation", &self.operation)
            .field("request_bytes", &self.request.len())
            .finish()
    }
}

impl NestedCall {
    /// A call of `E` carrying `request`.
    ///
    /// # Errors
    ///
    /// Returns an error when the request cannot be encoded.
    pub fn new<E: TypedServiceEndpoint>(request: &E::Request) -> bmux_plugin_sdk::Result<Self> {
        Ok(Self {
            interface_id: E::INTERFACE_ID.as_str().to_owned(),
            operation: E::OPERATION.as_str().to_owned(),
            request: crate::endpoint_request_payload::<E>(request)?,
        })
    }

    /// Whether this calls `E`.
    #[must_use]
    pub fn names<E: TypedServiceEndpoint>(&self) -> bool {
        self.interface_id == E::INTERFACE_ID.as_str() && self.operation == E::OPERATION.as_str()
    }

    /// The request of a call of `E`; `None` when it calls something else or its frame is not
    /// that operation's.
    #[must_use]
    pub fn read<E: TypedServiceEndpoint>(&self) -> Option<E::Request>
    where
        E::Request: serde::de::DeserializeOwned,
    {
        self.names::<E>()
            .then(|| crate::decode_endpoint_request_payload::<E>(&self.request).ok())
            .flatten()
    }
}

impl ServiceOutcome {
    /// The answer `response` of a call of `E`.
    #[must_use]
    pub fn answer<E: TypedServiceEndpoint>(response: &E::Response) -> Self
    where
        E::Response: serde::Serialize,
    {
        super::invocation_host::response_frame(response).map_or_else(
            |_| Self::failed("response_encode_failed", "the answer cannot be encoded"),
            |response| Self::Responded { response },
        )
    }

    /// A refusal or failure.
    #[must_use]
    pub fn failed(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Failed {
            code: code.into(),
            message: message.into(),
        }
    }
}

/// Why a call of a service has no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NestedServiceError {
    /// The invocation or turn was cancelled.
    Cancelled,
    /// The host has no such service for this invocation.
    Unsupported,
    /// The service refused or failed.
    Failed {
        /// Stable reason.
        code: String,
        /// Diagnostic.
        message: String,
    },
    /// The invocation has no host, or the call itself failed; it may have had effects.
    Host(String),
}

impl NestedServiceError {
    /// The service's stable reason, when it gave one.
    #[must_use]
    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Failed { code, .. } => Some(code),
            Self::Cancelled | Self::Unsupported | Self::Host(_) => None,
        }
    }
}

impl std::fmt::Display for NestedServiceError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => formatter.write_str("the call was cancelled"),
            Self::Unsupported => formatter.write_str("the host does not offer this service"),
            Self::Failed { code, message } => write!(formatter, "{message} ({code})"),
            Self::Host(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for NestedServiceError {}

impl InvocationHostPort {
    /// Call the operation `E` of a service the host offers this invocation.
    ///
    /// # Errors
    ///
    /// Returns an error when the host does not offer it, the service refuses or fails, the
    /// invocation is cancelled or has no host, or the call itself failed.
    pub async fn invoke<E: TypedServiceEndpoint>(
        &self,
        request: &E::Request,
    ) -> Result<E::Response, NestedServiceError> {
        let failed =
            |error: bmux_plugin_sdk::PluginError| NestedServiceError::Host(error.to_string());
        let NestedCall {
            interface_id,
            operation,
            request,
        } = NestedCall::new::<E>(request).map_err(failed)?;
        let outcome = self
            .call::<nested_contract::client::CallEndpoint>(
                nested_contract::INTERFACE_ID_STR,
                nested_contract::OP_CALL.as_str(),
                &nested_contract::client::CallRequest {
                    interface_id,
                    operation,
                    request,
                },
            )
            .await
            .map_err(failed)?;
        match outcome.unwrap_or(ServiceOutcome::Cancelled) {
            ServiceOutcome::Responded { response } => {
                crate::decode_endpoint_response_payload::<E>(&response).map_err(failed)
            }
            ServiceOutcome::Cancelled => Err(NestedServiceError::Cancelled),
            ServiceOutcome::Unsupported => Err(NestedServiceError::Unsupported),
            ServiceOutcome::Failed { code, message } => {
                Err(NestedServiceError::Failed { code, message })
            }
        }
    }
}

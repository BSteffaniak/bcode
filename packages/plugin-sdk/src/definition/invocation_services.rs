//! The asynchronous host services of one admitted invocation.
//!
//! A plugin calls them through its [`InvocationHostPort`]; a host answers them with an
//! [`InvocationHost`]. Both sides use the contracts in `bpdl/invocation-host.bpdl`, and no
//! request names an invocation: the host answers for the one the call arrived through.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use bmux_plugin_sdk::definition::PluginHostServices;
use bmux_plugin_sdk::{HostServiceOwnedRequest, PluginError, ServiceKind};
use zeroize::Zeroize as _;

use super::invocation_host::{CAPABILITY, credential_contract, response_frame};
use crate::{
    PluginCredentialError, PluginCredentialSelection, SensitiveCredential, ServiceCancellation,
};
use credential_contract::client::{ReadEndpoint, ReadRequest};

/// Largest credential read request.
const MAX_CREDENTIAL_REQUEST_BYTES: usize = 8192;

/// A host's pending answer.
pub type HostAnswer<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// What a host answers for one admitted invocation. A value serves exactly one invocation;
/// an operation it does not implement is refused.
pub trait InvocationHost: Send + Sync {
    /// Read the exact credential `selection` names, already checked to be well formed.
    fn credential(
        &self,
        selection: PluginCredentialSelection,
    ) -> HostAnswer<Result<SensitiveCredential, PluginCredentialError>> {
        drop(selection);
        Box::pin(std::future::ready(Err(PluginCredentialError::Unavailable)))
    }
}

/// Whether `interface` is one of the services [`serve`] answers.
#[must_use]
pub fn serves(interface: &str) -> bool {
    interface == credential_contract::INTERFACE_ID_STR
}

/// Answer one asynchronous host call of the invocation `host` serves.
///
/// # Errors
///
/// Returns a protocol error, before any effect, when `request` is not an operation of these
/// services or does not carry its request frame.
pub async fn serve(
    host: Arc<dyn InvocationHost>,
    request: HostServiceOwnedRequest,
) -> bmux_plugin_sdk::Result<Vec<u8>> {
    if request.capability != CAPABILITY || request.kind != ServiceKind::Command {
        return Err(refused_call("invocation host authority mismatch"));
    }
    if request.interface == credential_contract::INTERFACE_ID_STR
        && request.operation == credential_contract::OP_READ.as_str()
    {
        if request.payload.len() > MAX_CREDENTIAL_REQUEST_BYTES {
            return Err(refused_call("invocation credential selection is too large"));
        }
        let ReadRequest { selection } =
            crate::decode_endpoint_request_payload::<ReadEndpoint>(&request.payload)?;
        let answer = if selection.validate().is_ok() {
            host.credential(selection).await
        } else {
            Err(PluginCredentialError::Unavailable)
        };
        return credential_answer(answer.as_ref().ok());
    }
    Err(refused_call("unknown invocation host operation"))
}

fn credential_answer(credential: Option<&SensitiveCredential>) -> bmux_plugin_sdk::Result<Vec<u8>> {
    let mut answer = credential.map_or(credential_contract::CredentialAnswer::Refused, |value| {
        credential_contract::CredentialAnswer::Delivered {
            value: value.expose().to_owned(),
        }
    });
    let frame = response_frame(&answer);
    if let credential_contract::CredentialAnswer::Delivered { value } = &mut answer {
        value.zeroize();
    }
    frame
}

fn refused_call(details: &str) -> PluginError {
    PluginError::ServiceProtocol {
        details: details.to_owned(),
    }
}

/// The asynchronous host services of the invocation being served.
///
/// Every call is awaited: it never blocks the thread that polls it. An empty port, of an
/// invocation without a host, refuses every call.
#[derive(Debug, Clone, Default)]
pub struct InvocationHostPort {
    services: Option<PluginHostServices>,
    cancellation: ServiceCancellation,
}

impl InvocationHostPort {
    /// The port of the invocation whose host services are `services`.
    #[must_use]
    pub const fn new(services: PluginHostServices, cancellation: ServiceCancellation) -> Self {
        Self {
            services: Some(services),
            cancellation,
        }
    }

    /// A port answered by `host` in this process, for tests and in-process callers.
    #[must_use]
    pub fn serving(host: Arc<dyn InvocationHost>, cancellation: ServiceCancellation) -> Self {
        Self::new(
            PluginHostServices::new(|_| Err(refused_call("this host answers asynchronously")))
                .with_async(move |request| Box::pin(serve(Arc::clone(&host), request))),
            cancellation,
        )
    }

    /// Read the exact credential `selection` names.
    ///
    /// # Errors
    ///
    /// Fails closed: an invalid selection, a host without credential delivery, a denied or
    /// exhausted selection, cancellation and malformed material are all errors.
    pub async fn credential(
        &self,
        selection: &PluginCredentialSelection,
    ) -> Result<SensitiveCredential, PluginCredentialError> {
        const UNAVAILABLE: PluginCredentialError = PluginCredentialError::Unavailable;
        selection.validate()?;
        let services = self
            .services
            .as_ref()
            .filter(|_| !self.cancellation.is_cancelled())
            .ok_or(UNAVAILABLE)?;
        let request = crate::endpoint_request_payload::<ReadEndpoint>(&ReadRequest {
            selection: selection.clone(),
        })
        .map_err(|_| UNAVAILABLE)?;
        let mut frame = services
            .call_service_async(HostServiceOwnedRequest::new(
                CAPABILITY,
                ServiceKind::Command,
                credential_contract::INTERFACE_ID_STR,
                credential_contract::OP_READ.as_str(),
                request,
            ))
            .await
            .map_err(|_| UNAVAILABLE)?;
        let answer = crate::decode_endpoint_response_payload::<ReadEndpoint>(&frame);
        frame.zeroize();
        match answer {
            Ok(credential_contract::CredentialAnswer::Delivered { value }) => {
                let credential = SensitiveCredential::new(value)?;
                if self.cancellation.is_cancelled() {
                    return Err(UNAVAILABLE);
                }
                Ok(credential)
            }
            Ok(credential_contract::CredentialAnswer::Refused) | Err(_) => Err(UNAVAILABLE),
        }
    }
}

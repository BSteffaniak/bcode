//! Managed-session transport: one `managed-session/v1` checked frame per request and response.
//!
//! The contract, its validation and its frames are `bcode_plugin_sdk::managed_session`. These
//! carriers only move frames over the dedicated `Request::ManagedSession` route: they never log
//! a frame, their `Debug` omits it (a request's shows only the operation), and each zeroizes
//! its frame on drop because authentication frames carry sensitive material.
use bcode_plugin_sdk::TypedServiceEndpoint;
use bcode_plugin_sdk::managed_session::{self, CallOperation, InvalidFrame, ManagedSessionCall};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

/// One managed-session operation and its checked request frame.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedSessionRequest {
    /// The contract operation the frame is sent to.
    pub operation: String,
    /// That operation's checked request frame.
    pub frame: Vec<u8>,
}

impl ManagedSessionRequest {
    /// The request sending `request` to endpoint `E`.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidFrame`] when the request cannot be encoded within the bound.
    pub fn new<E: TypedServiceEndpoint>(request: &E::Request) -> Result<Self, InvalidFrame>
    where
        E::Request: Serialize,
    {
        Ok(Self {
            operation: E::OPERATION.as_str().to_owned(),
            frame: managed_session::request_frame::<E>(request)?,
        })
    }

    /// The request sending `call` to `operation`. Validate the call first.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidFrame`] when the call cannot be encoded within the bound.
    pub fn call(operation: CallOperation, call: &ManagedSessionCall) -> Result<Self, InvalidFrame> {
        Ok(Self {
            operation: operation.as_str().to_owned(),
            frame: operation.request_frame(call)?,
        })
    }

    /// Whether this is an authentication operation, whose response is sensitive.
    #[must_use]
    pub fn is_auth(&self) -> bool {
        managed_session::is_auth_operation(&self.operation)
    }

    /// Decode the frame as endpoint `E`'s request, refusing one sent to another operation.
    /// Callers validate the decoded request.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidFrame`] for another operation or a frame that is not `E`'s request.
    pub fn decode<E: TypedServiceEndpoint>(&self) -> Result<E::Request, InvalidFrame>
    where
        E::Request: DeserializeOwned,
    {
        if self.operation != E::OPERATION.as_str() {
            return Err(InvalidFrame);
        }
        managed_session::decode_request_frame::<E>(&self.frame)
    }

    fn clear(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.frame);
    }
}

impl Drop for ManagedSessionRequest {
    fn drop(&mut self) {
        self.clear();
    }
}

impl std::fmt::Debug for ManagedSessionRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManagedSessionRequest")
            .field("operation", &self.operation)
            .finish_non_exhaustive()
    }
}

/// One managed-session checked response frame.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedSessionResponse {
    /// The operation's checked response frame.
    pub frame: Vec<u8>,
}

impl ManagedSessionResponse {
    /// The response carrying endpoint `E`'s `response`.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidFrame`] when the response cannot be encoded within the bound.
    pub fn new<E: TypedServiceEndpoint>(response: &E::Response) -> Result<Self, InvalidFrame>
    where
        E::Response: Serialize,
    {
        Ok(Self {
            frame: managed_session::response_frame::<E>(response)?,
        })
    }

    /// Decode the frame as endpoint `E`'s response. Callers validate it against their request.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidFrame`] for a frame that is not `E`'s response.
    pub fn decode<E: TypedServiceEndpoint>(&self) -> Result<E::Response, InvalidFrame>
    where
        E::Response: DeserializeOwned,
    {
        managed_session::decode_response_frame::<E>(&self.frame)
    }

    fn clear(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.frame);
    }
}

impl Drop for ManagedSessionResponse {
    fn drop(&mut self) {
        self.clear();
    }
}

impl std::fmt::Debug for ManagedSessionResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManagedSessionResponse")
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_plugin_sdk::managed_session::{
        ManagedAuthContinueRequest, ManagedAuthInteraction, contract::client,
    };
    use bcode_provider_auth_models::managed::{
        AuthSensitiveInput, ManagedAuthHandle, SensitiveAuthInteraction,
    };

    fn continue_request() -> client::AuthContinueRequest {
        client::AuthContinueRequest {
            request: ManagedAuthContinueRequest {
                session_id: "062eb7ca-1970-4e5c-9f2e-43121a388b11"
                    .parse::<bcode_session_models::SessionId>()
                    .unwrap()
                    .into(),
                instance_id: "instance".into(),
                handle: ManagedAuthHandle {
                    daemon_epoch: "epoch".into(),
                    flow_id: 1,
                },
                input: Some(
                    AuthSensitiveInput::new("step".into(), "private-callback".into()).unwrap(),
                ),
            },
        }
    }

    #[test]
    fn sensitive_envelopes_roundtrip_through_the_ipc_codec_without_leaking() {
        let request = crate::Request::ManagedSession {
            request: Box::new(
                ManagedSessionRequest::new::<client::AuthContinueEndpoint>(&continue_request())
                    .unwrap(),
            ),
        };
        let wire = crate::encode_request(&request).unwrap();
        let decoded = crate::decode_request(&wire).unwrap();
        assert_eq!(decoded, request);
        assert!(!format!("{decoded:?}").contains("private-callback"));
        let crate::Request::ManagedSession { request: carried } = decoded else {
            panic!("wrong request");
        };
        assert!(carried.is_auth());
        let typed = carried.decode::<client::AuthContinueEndpoint>().unwrap();
        assert_eq!(typed.request, continue_request().request);
        assert!(carried.decode::<client::AuthBeginEndpoint>().is_err());

        let interaction = Some(ManagedAuthInteraction {
            revision: 1,
            interaction: SensitiveAuthInteraction::Browser {
                request_id: "browser".into(),
                url: "https://example.test/private-callback".into(),
                user_code: None,
            },
        });
        let response = crate::Response::Ok(crate::ResponsePayload::ManagedSession {
            response: ManagedSessionResponse::new::<client::AuthInteractionEndpoint>(&interaction)
                .unwrap(),
        });
        let decoded = crate::decode_response(&crate::encode_response(&response).unwrap()).unwrap();
        assert_eq!(decoded, response);
        assert!(!format!("{decoded:?}").contains("private-callback"));
        let crate::Response::Ok(crate::ResponsePayload::ManagedSession { response }) = decoded
        else {
            panic!("wrong response");
        };
        assert_eq!(
            response
                .decode::<client::AuthInteractionEndpoint>()
                .unwrap(),
            interaction
        );
    }

    #[test]
    fn carriers_zeroize_their_frames() {
        let mut request =
            ManagedSessionRequest::new::<client::AuthContinueEndpoint>(&continue_request())
                .unwrap();
        assert_ne!(request.frame, [] as [u8; 0]);
        request.clear();
        assert_eq!(request.frame, [] as [u8; 0]);
        let mut response = ManagedSessionResponse {
            frame: b"private-callback".to_vec(),
        };
        assert!(!format!("{response:?}").contains("private-callback"));
        response.clear();
        assert_eq!(response.frame, [] as [u8; 0]);
    }
}

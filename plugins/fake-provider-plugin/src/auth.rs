//! Offline sign-in of the fake provider, for tests that drive a whole setup.

use std::collections::BTreeMap;
use std::future::Future;

use bcode_model::{
    StartupModelChoicesResponse, StartupRecommendation, StartupRecommendationRequest,
};
use bcode_provider_auth_models::{
    AUTH_FLOW_SCHEMA_VERSION, AuthDiagnostic, AuthDiagnosticSeverity, AuthFlowEffect,
    AuthFlowOperation, AuthFlowRequest, AuthFlowResponse, AuthFlowStatus, AuthPoolCompatibility,
    AuthPoolCompatibilityRequest, AuthRenewRequest, AuthRenewResponse, auth_contract,
};
use bmux_plugin_sdk::author::{self, Call};

use crate::{FAKE_AUTH_METHOD_ID, FAKE_AUTH_PROVIDER_ID, FakeProviderPlugin};

/// The fake sign-in accepts every pasted token that starts with this and refuses all others.
pub const FAKE_ACCEPTED_TOKEN_PREFIX: &str = "fake-";
/// Diagnostic code of a refused token.
pub const FAKE_TOKEN_REFUSED_CODE: &str = "fake_token_refused";

const PROMPT_ID: &str = "fake_token";

const fn step(status: AuthFlowStatus) -> AuthFlowResponse {
    AuthFlowResponse {
        schema_version: AUTH_FLOW_SCHEMA_VERSION,
        status,
        state: None,
        effects: Vec::new(),
        credentials: BTreeMap::new(),
        diagnostics: Vec::new(),
    }
}

fn respond(request: &AuthFlowRequest) -> AuthFlowResponse {
    if request.operation == AuthFlowOperation::Cancel {
        return step(AuthFlowStatus::Cancelled);
    }
    let Some(token) = request
        .input
        .as_ref()
        .filter(|input| input.prompt_id == PROMPT_ID)
        .map(|input| input.value.as_str())
    else {
        return AuthFlowResponse {
            state: Some("waiting".to_owned()),
            effects: vec![
                AuthFlowEffect::PasteInput {
                    prompt_id: PROMPT_ID.to_owned(),
                    message: format!(
                        "Paste a fake token. One that starts with \"{FAKE_ACCEPTED_TOKEN_PREFIX}\" is accepted."
                    ),
                },
                AuthFlowEffect::Wait { millis: 200 },
            ],
            ..step(AuthFlowStatus::Pending)
        };
    };
    if token.starts_with(FAKE_ACCEPTED_TOKEN_PREFIX) {
        AuthFlowResponse {
            credentials: BTreeMap::from([
                ("access_token".to_owned(), token.to_owned()),
                ("refresh_token".to_owned(), "fake-refresh".to_owned()),
                (
                    "expires_at".to_owned(),
                    u64::MAX.saturating_sub(1).to_string(),
                ),
            ]),
            ..step(AuthFlowStatus::Succeeded)
        }
    } else {
        AuthFlowResponse {
            diagnostics: vec![AuthDiagnostic {
                code: FAKE_TOKEN_REFUSED_CODE.to_owned(),
                severity: AuthDiagnosticSeverity::Error,
                message: "The fake provider refused this token.".to_owned(),
                remediation: Some(format!(
                    "Use a token that starts with \"{FAKE_ACCEPTED_TOKEN_PREFIX}\"."
                )),
            }],
            ..step(AuthFlowStatus::Failed)
        }
    }
}

impl auth_contract::v1::Auth for FakeProviderPlugin {
    fn flow(
        &self,
        _cx: &Call,
        request: AuthFlowRequest,
    ) -> impl Future<Output = author::Result<AuthFlowResponse>> + Send {
        std::future::ready(
            if request.validate().is_err()
                || request.provider_id != FAKE_AUTH_PROVIDER_ID
                || request.method_id != FAKE_AUTH_METHOD_ID
            {
                Err(author::Error::service(
                    "unsupported_auth_method",
                    "unsupported fake authentication request",
                ))
            } else {
                Ok(respond(&request))
            },
        )
    }

    fn pool_compatibility(
        &self,
        _cx: &Call,
        _request: AuthPoolCompatibilityRequest,
    ) -> impl Future<Output = author::Result<AuthPoolCompatibility>> + Send {
        std::future::ready(Err(author::Error::service(
            "unsupported_provider",
            "fake accounts are not pooled",
        )))
    }

    fn renew(
        &self,
        _cx: &Call,
        _request: AuthRenewRequest,
    ) -> impl Future<Output = author::Result<AuthRenewResponse>> + Send {
        std::future::ready(Err(author::Error::service(
            "unsupported_auth_method",
            "this sign-in is not renewed separately",
        )))
    }
}

/// The echo model for the fake sign-in; nothing for another authentication owner.
#[must_use]
pub fn startup_model_choices(
    request: &StartupRecommendationRequest,
) -> StartupModelChoicesResponse {
    let choices = if request.auth_provider_id == FAKE_AUTH_PROVIDER_ID
        && request.method_id == FAKE_AUTH_METHOD_ID
    {
        vec![StartupRecommendation {
            provider_plugin_id: "bcode.fake-provider".to_owned(),
            model_id: "fake-echo".to_owned(),
            settings: BTreeMap::new(),
        }]
    } else {
        Vec::new()
    };
    StartupModelChoicesResponse {
        choices,
        routing_settings: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_provider_auth_models::AuthFlowInput;

    fn request(input: Option<&str>) -> AuthFlowRequest {
        AuthFlowRequest {
            schema_version: AUTH_FLOW_SCHEMA_VERSION,
            provider_id: FAKE_AUTH_PROVIDER_ID.to_owned(),
            method_id: FAKE_AUTH_METHOD_ID.to_owned(),
            profile: "fake".to_owned(),
            operation: AuthFlowOperation::Continue,
            state: Some("waiting".to_owned()),
            input: input.map(|value| AuthFlowInput {
                prompt_id: PROMPT_ID.to_owned(),
                value: value.to_owned(),
            }),
            verify: false,
            revoke: false,
        }
    }

    #[test]
    fn sign_in_waits_for_a_token_and_then_accepts_or_refuses_it() {
        let waiting = respond(&request(None));
        assert_eq!(waiting.status, AuthFlowStatus::Pending);
        let accepted = respond(&request(Some("fake-token")));
        assert_eq!(accepted.status, AuthFlowStatus::Succeeded);
        assert_eq!(accepted.credentials["access_token"], "fake-token");
        let refused = respond(&request(Some("other-token")));
        assert_eq!(refused.status, AuthFlowStatus::Failed);
        assert!(refused.credentials.is_empty());
        for response in [waiting, accepted, refused] {
            response.validate().unwrap();
            for diagnostic in &response.diagnostics {
                assert!(!diagnostic.message.contains("other-token"));
            }
        }
    }
}

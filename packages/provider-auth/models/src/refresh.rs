//! Host-coordinated credential refresh contracts. Credential values never appear in Debug.

use crate::{AuthContractError, AuthCredentialUpdateRequest};

pub use crate::provider_auth_bpdl::provider_auth::{
    AuthRefreshAttemptRequest, AuthRefreshAttemptResponse, AuthRefreshBeginRequest,
    AuthRefreshBeginResponse, AuthRefreshCommitRequest,
};

impl AuthRefreshBeginRequest {
    /// Validate bounded input before host ownership checks.
    ///
    /// # Errors
    /// Rejects unsupported versions, invalid identifiers, empty or excessive credential records,
    /// or blank or oversized credential values.
    pub fn validate(&self) -> Result<(), AuthContractError> {
        AuthCredentialUpdateRequest {
            schema_version: self.schema_version,
            provider_id: self.provider_id.clone(),
            profile: self.profile.clone(),
            credentials: self.credentials.clone(),
        }
        .validate()
    }
}

impl AuthRefreshAttemptRequest {
    /// Validate bounded input before host ownership checks.
    ///
    /// # Errors
    /// Rejects unsupported versions and invalid provider, profile or attempt identities.
    pub fn validate(&self) -> Result<(), AuthContractError> {
        super::validate_schema(
            "auth refresh attempt",
            self.schema_version,
            crate::AUTH_CREDENTIAL_UPDATE_SCHEMA_VERSION,
        )?;
        super::validate_id("provider_id", &self.provider_id)?;
        super::validate_id("profile", &self.profile)?;
        super::validate_id("refresh_attempt", &self.attempt)
    }
}

impl AuthRefreshCommitRequest {
    /// Validate bounded input before host ownership checks.
    ///
    /// # Errors
    /// Rejects invalid attempt identities and invalid credential records.
    pub fn validate(&self) -> Result<(), AuthContractError> {
        super::validate_id("refresh_attempt", &self.attempt)?;
        AuthRefreshBeginRequest {
            schema_version: self.schema_version,
            provider_id: self.provider_id.clone(),
            profile: self.profile.clone(),
            credentials: self.credentials.clone(),
            staged: None,
        }
        .validate()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AUTH_CREDENTIAL_UPDATE_SCHEMA_VERSION;
    use std::collections::BTreeMap;

    #[test]
    fn refresh_payload_debug_redacts_credentials_and_attempts() {
        let begin = AuthRefreshBeginRequest {
            schema_version: AUTH_CREDENTIAL_UPDATE_SCHEMA_VERSION,
            provider_id: "test".into(),
            profile: "test".into(),
            credentials: BTreeMap::from([("token".into(), Some("secret-value".into()))]),
            staged: None,
        };
        assert!(begin.validate().is_ok());
        assert!(!format!("{begin:?}").contains("secret-value"));
        let commit = AuthRefreshCommitRequest {
            schema_version: begin.schema_version,
            provider_id: begin.provider_id,
            profile: begin.profile,
            attempt: "opaque-attempt".into(),
            credentials: begin.credentials,
        };
        assert!(commit.validate().is_ok());
        let debug = format!("{commit:?}");
        assert!(!debug.contains("secret-value"));
        assert!(!debug.contains("opaque-attempt"));
    }

    #[test]
    fn host_requests_refuse_undeclared_fields_and_redact_credentials() {
        use crate::host_contract::client::UpdateCredentialsRequest;
        let update = serde_json::json!({"request": {
            "schema_version": AUTH_CREDENTIAL_UPDATE_SCHEMA_VERSION,
            "provider_id": "test",
            "profile": "test",
            "credentials": {"token": "secret-value", "refresh": null},
        }});
        let decoded: UpdateCredentialsRequest = serde_json::from_value(update.clone()).unwrap();
        assert!(decoded.request.validate().is_ok());
        assert_eq!(decoded.request.credentials["refresh"], None);
        assert!(!format!("{:?}", decoded.request).contains("secret-value"));
        let mut undeclared = update;
        undeclared["request"]["vault_path"] = serde_json::json!("/elsewhere");
        assert!(serde_json::from_value::<UpdateCredentialsRequest>(undeclared).is_err());
    }
}

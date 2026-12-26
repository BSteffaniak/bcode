//! Optional native terminal login preparation (`harness-terminal-auth/v1`).
//!
//! A plan is a direct-execution description for a client-owned terminal. Neither the
//! declaration nor a prepared plan is readiness or permission: host admission binds the
//! plan to the selected namespace, and auth status is reinspected after the child exits.
use crate::{
    HARNESS_SCHEMA_VERSION, HarnessContractError, HarnessLoginPlan, HarnessLoginReply,
    HarnessLoginRequest, HarnessNativeLoginState, HarnessSupportLevel, MAX_HARNESS_ID_BYTES,
    MAX_HARNESS_WIRE_BYTES, id, wire,
};
use bcode_provider_auth_models::managed::AuthCustodyMode;
use std::path::Path;

/// Maximum arguments or environment entries of a login plan.
const MAX_LOGIN_ITEMS: usize = 32;
/// Maximum bytes of one login argument.
const MAX_LOGIN_ARGUMENT_BYTES: usize = 4 * 1024;
/// Maximum bytes of an environment variable name.
const MAX_LOGIN_ENV_KEY_BYTES: usize = 128;
/// Maximum bytes of an environment variable value.
const MAX_LOGIN_ENV_VALUE_BYTES: usize = 16 * 1024;

impl HarnessLoginRequest {
    /// Check compatibility, correlation and the selected instance.
    ///
    /// # Errors
    ///
    /// Rejects unknown versions, malformed identities and invalid instances.
    pub fn validate(&self) -> Result<(), HarnessContractError> {
        if self.schema_version != HARNESS_SCHEMA_VERSION {
            return Err(HarnessContractError::UnsupportedVersion);
        }
        id(&self.request_id)?;
        self.instance.validate()?;
        wire(self, MAX_HARNESS_WIRE_BYTES)
    }
}

impl HarnessLoginPlan {
    /// Check the bounded direct-execution shape. Host admission must additionally bind the
    /// plan's namespace and executable to the selected instance.
    ///
    /// # Errors
    ///
    /// Rejects unsupported versions or methods (including one reporting an active native
    /// login), invalid namespaces or expected versions, relative paths, missing or malformed
    /// arguments, malformed environment and excessive data.
    pub fn validate(&self) -> Result<(), HarnessContractError> {
        let method = &self.method;
        if self.schema_version != HARNESS_SCHEMA_VERSION {
            return Err(HarnessContractError::UnsupportedVersion);
        }
        id(&method.method_id)?;
        if method.support != HarnessSupportLevel::Supported
            || method.custody != AuthCustodyMode::NativeManaged
            || method.native_inactivity == HarnessNativeLoginState::Active
            || !self.namespace.is_valid()
            || !Path::new(&self.executable).is_absolute()
            || !Path::new(&self.working_directory).is_absolute()
            || self.expected_version.is_empty()
            || self.expected_version.len() > MAX_HARNESS_ID_BYTES
            || self.expected_version.chars().any(char::is_control)
            || self.arguments.is_empty()
            || self.arguments.len() > MAX_LOGIN_ITEMS
            || self.environment.len() > MAX_LOGIN_ITEMS
        {
            return Err(HarnessContractError::InvalidShape);
        }
        if self.arguments.iter().any(|argument| {
            argument.len() > MAX_LOGIN_ARGUMENT_BYTES || argument.chars().any(char::is_control)
        }) || self.environment.iter().any(|(key, value)| {
            key.is_empty()
                || key.len() > MAX_LOGIN_ENV_KEY_BYTES
                || !key
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                || value.len() > MAX_LOGIN_ENV_VALUE_BYTES
                || value.contains('\0')
        }) {
            return Err(HarnessContractError::BoundsExceeded);
        }
        Ok(())
    }
}

impl HarnessLoginReply {
    /// Check that this reply answers `request` with a valid plan.
    ///
    /// Only `request_id` is compared with `request`. The host must still bind the plan's
    /// namespace and executable to the selected instance.
    ///
    /// # Errors
    ///
    /// Rejects unknown versions, a different correlation, an invalid plan and an oversized
    /// reply.
    pub fn validate_for(&self, request: &HarnessLoginRequest) -> Result<(), HarnessContractError> {
        if self.schema_version != HARNESS_SCHEMA_VERSION {
            return Err(HarnessContractError::UnsupportedVersion);
        }
        if self.request_id != request.request_id {
            return Err(HarnessContractError::OperationMismatch);
        }
        self.plan.validate()?;
        wire(self, MAX_HARNESS_WIRE_BYTES)
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        HarnessLoginExecution, HarnessLoginMethod, HarnessLoginPlan, HarnessNativeLoginState,
        HarnessSupportLevel,
    };
    use bcode_provider_auth_models::managed::{AuthCustodyMode, AuthNamespace};
    use std::collections::BTreeMap;

    fn plan() -> HarnessLoginPlan {
        HarnessLoginPlan {
            schema_version: 1,
            namespace: AuthNamespace {
                plugin_id: "example.native".into(),
                credential_namespace: "/home/user/.native".into(),
            },
            method: HarnessLoginMethod {
                method_id: "native-login".into(),
                support: HarnessSupportLevel::Supported,
                custody: AuthCustodyMode::NativeManaged,
                execution: HarnessLoginExecution::ClientTerminal,
                native_inactivity: HarnessNativeLoginState::Unknown,
            },
            executable: "/bin/native".into(),
            expected_version: "1.0.0".into(),
            working_directory: "/home/user/.native".into(),
            arguments: vec!["login".into()],
            environment: BTreeMap::from([("HOME".into(), "/home/user".into())]),
        }
    }

    #[test]
    fn plans_run_absolute_executables_with_bounded_environment_only() {
        plan().validate().unwrap();
        let mut relative = plan();
        relative.executable = "native".into();
        assert!(relative.validate().is_err());
        let mut active = plan();
        active.method.native_inactivity = HarnessNativeLoginState::Active;
        assert!(active.validate().is_err());
        let mut vaulted = plan();
        vaulted.method.custody = AuthCustodyMode::VaultManaged;
        assert!(vaulted.validate().is_err());
        let mut empty = plan();
        empty.arguments.clear();
        assert!(empty.validate().is_err());
        let mut shell_key = plan();
        shell_key
            .environment
            .insert("BAD-KEY".into(), "value".into());
        assert!(shell_key.validate().is_err());
    }
}

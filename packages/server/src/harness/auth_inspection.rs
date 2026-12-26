//! Host consumption of optional plugin-native auth admission inspection.
//!
//! This read-only auth-status extension is transient, bounded and never canonical session data.
//! Missing evidence preserves ordinary status readability but cannot authorize a new login.
use super::ManagedHarnessError;
use bcode_harness_models::{HarnessInstance, HarnessLoginExecution, HarnessLoginMethod};
use bcode_provider_auth_models::managed::{AuthReadiness, ManagedAuthStatus};

pub use bcode_harness_models::{HarnessAuthAdmissionEvidence, HarnessNativeLoginState};

/// Validate a plugin's terminal login method as non-launching preparation capability.
///
/// Namespace reservation, prior-issued claims and explicit client launch/reap fencing remain
/// mandatory dispatch checks.
///
/// # Errors
///
/// Rejects unsupported/constrained capability, active login, wrong custody or a malformed
/// method identifier.
pub fn validate_client_terminal(
    method: &HarnessLoginMethod,
    instance: &HarnessInstance,
) -> Result<(), ManagedHarnessError> {
    use bcode_provider_auth_models::managed::AuthCustodyMode;
    if method.support != bcode_harness_models::HarnessSupportLevel::Supported
        || method.execution != HarnessLoginExecution::ClientTerminal
        || method.custody != AuthCustodyMode::NativeManaged
        || instance.auth.custody != method.custody
    {
        return Err(ManagedHarnessError::Unsupported);
    }
    if method.native_inactivity == HarnessNativeLoginState::Active {
        return Err(ManagedHarnessError::Uncertain);
    }
    if method.method_id.trim().is_empty()
        || method.method_id.trim() != method.method_id
        || method.method_id.len() > bcode_harness_models::MAX_HARNESS_ID_BYTES
        || method.method_id.chars().any(char::is_control)
    {
        return Err(ManagedHarnessError::Invalid);
    }
    Ok(())
}

/// Read-only inspected status plus optional native admission evidence.
/// A status without evidence remains actionable to clients, but grants no new begin.
pub struct InspectedHarnessAuth {
    /// Sanitized, namespace-bound readiness.
    pub status: ManagedAuthStatus,
    /// Optional plugin-derived method and native-login activity.
    pub admission: Option<HarnessAuthAdmissionEvidence>,
}

/// Host checks of plugin-derived native admission evidence.
pub trait AdmissionEvidenceChecks {
    /// Validate plugin evidence against the exact canonical selection and status.
    /// # Errors
    /// Rejects unsupported versions, invalid methods and contradictory instance/namespace/custody.
    fn validate_for(
        &self,
        instance: &HarnessInstance,
        status: &ManagedAuthStatus,
    ) -> Result<(), ManagedHarnessError>;

    /// Credential readiness is not inactivity proof. Blocked/unknown readiness cannot begin.
    fn permits_fresh_begin(&self, status: &ManagedAuthStatus) -> bool;
}

impl AdmissionEvidenceChecks for HarnessAuthAdmissionEvidence {
    /// Validate plugin evidence against the exact canonical selection and status.
    /// # Errors
    /// Rejects unsupported versions, invalid methods and contradictory instance/namespace/custody.
    fn validate_for(
        &self,
        instance: &HarnessInstance,
        status: &ManagedAuthStatus,
    ) -> Result<(), ManagedHarnessError> {
        if self.schema_version != 1 {
            return Err(ManagedHarnessError::Unsupported);
        }
        if self.instance != *instance
            || status.namespace.plugin_id != instance.plugin_id
            || status.namespace.credential_namespace != instance.auth.credential_namespace
            || status.custody != instance.auth.custody
        {
            return Err(ManagedHarnessError::StaleOwner);
        }
        if self.method_id.trim().is_empty()
            || self.method_id.trim() != self.method_id
            || self.method_id.len() > bcode_harness_models::MAX_HARNESS_ID_BYTES
            || self.method_id.chars().any(char::is_control)
        {
            return Err(ManagedHarnessError::Invalid);
        }
        Ok(())
    }

    /// Credential readiness is not inactivity proof. Blocked/unknown readiness cannot begin.
    fn permits_fresh_begin(&self, status: &ManagedAuthStatus) -> bool {
        self.native_login == HarnessNativeLoginState::Inactive
            && matches!(
                status.readiness,
                AuthReadiness::Ready | AuthReadiness::Verified | AuthReadiness::LoginRequired
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_harness_models::{HarnessAuthBinding, HarnessAuthCustody};
    use bcode_provider_auth_models::managed::AuthNamespace;

    fn fixture() -> (HarnessAuthAdmissionEvidence, ManagedAuthStatus) {
        let instance = HarnessInstance {
            instance_id: "native-instance".into(),
            plugin_id: "native".into(),
            executable: "/native".into(),
            config_namespace: "/selected".into(),
            auth: HarnessAuthBinding {
                provider_id: "native-auth".into(),
                profile: "selected".into(),
                credential_namespace: "/selected".into(),
                custody: HarnessAuthCustody::NativeManaged,
            },
        };
        let status = ManagedAuthStatus {
            namespace: AuthNamespace {
                plugin_id: instance.plugin_id.clone(),
                credential_namespace: instance.auth.credential_namespace.clone(),
            },
            custody: instance.auth.custody,
            readiness: AuthReadiness::LoginRequired,
        };
        (
            HarnessAuthAdmissionEvidence {
                schema_version: 1,
                instance,
                method_id: "plugin-selected".into(),
                native_login: HarnessNativeLoginState::Inactive,
            },
            status,
        )
    }

    #[test]
    fn readiness_alone_is_never_native_inactivity_evidence() {
        let (mut evidence, status) = fixture();
        assert!(evidence.permits_fresh_begin(&status));
        evidence.native_login = HarnessNativeLoginState::Unknown;
        assert!(!evidence.permits_fresh_begin(&status));
        evidence.native_login = HarnessNativeLoginState::Active;
        assert!(!evidence.permits_fresh_begin(&status));
    }

    #[test]
    fn inspection_rejects_wrong_namespace_and_future_schema() {
        let (mut evidence, mut status) = fixture();
        assert!(evidence.validate_for(&evidence.instance, &status).is_ok());
        status.namespace.credential_namespace = "/other".into();
        assert_eq!(
            evidence.validate_for(&evidence.instance, &status),
            Err(ManagedHarnessError::StaleOwner)
        );
        evidence.schema_version = 2;
        assert_eq!(
            evidence.validate_for(&evidence.instance, &status),
            Err(ManagedHarnessError::Unsupported)
        );
    }

    #[test]
    fn terminal_preparation_does_not_assert_native_inactivity() {
        use bcode_provider_auth_models::managed::AuthCustodyMode;
        let (evidence, status) = fixture();
        let mut method = HarnessLoginMethod {
            method_id: evidence.method_id.clone(),
            support: bcode_harness_models::HarnessSupportLevel::Supported,
            custody: AuthCustodyMode::NativeManaged,
            execution: HarnessLoginExecution::ClientTerminal,
            native_inactivity: HarnessNativeLoginState::Unknown,
        };
        assert_eq!(
            validate_client_terminal(&method, &evidence.instance),
            Ok(())
        );
        let mut native = evidence;
        native.native_login = HarnessNativeLoginState::Unknown;
        assert!(!native.permits_fresh_begin(&status));
        method.native_inactivity = HarnessNativeLoginState::Active;
        assert_eq!(
            validate_client_terminal(&method, &native.instance),
            Err(ManagedHarnessError::Uncertain)
        );
        method.native_inactivity = HarnessNativeLoginState::Unknown;
        method.support = bcode_harness_models::HarnessSupportLevel::Constrained;
        assert_eq!(
            validate_client_terminal(&method, &native.instance),
            Err(ManagedHarnessError::Unsupported)
        );
    }
}

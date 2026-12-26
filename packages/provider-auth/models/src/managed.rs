//! Managed authentication contracts. Sensitive payloads are transient transport only;
//! they must never enter session events, model context, telemetry, or request tracing.

use zeroize::Zeroize as _;

/// The managed authentication types generated from `bpdl/managed-auth.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/managed_auth.rs"));
}

pub use bpdl::managed_auth::{
    AuthCustodyMode, AuthNamespace, AuthPreparationMode, AuthReadiness, AuthSensitiveInput,
    ManagedAuthFailure, ManagedAuthHandle, ManagedAuthStatus, ManagedFlowPhase,
    ManagedFlowSnapshot, SensitiveAuthInteraction,
};

impl AuthNamespace {
    /// Validate bounds, without resolving paths or inferring namespace equivalence.
    ///
    /// Both fields must be non-empty without control characters; `plugin_id` is limited to 256
    /// bytes and `credential_namespace` to 4096.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        bounded(&self.plugin_id, 256) && bounded(&self.credential_namespace, 4096)
    }
}

impl PartialOrd for AuthNamespace {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for AuthNamespace {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (&self.plugin_id, &self.credential_namespace)
            .cmp(&(&other.plugin_id, &other.credential_namespace))
    }
}

impl SensitiveAuthInteraction {
    /// Interaction identity, not authority.
    #[must_use]
    pub fn request_id(&self) -> &str {
        match self {
            Self::Browser { request_id, .. }
            | Self::Input { request_id }
            | Self::NativeHandoff { request_id } => request_id,
        }
    }

    /// Validate payload bounds before presentation. URLs are not opened automatically.
    ///
    /// A browser URL must start with `https://`, `http://localhost:` or `http://127.0.0.1:`.
    /// Values must be non-empty without control characters, and at most 256 bytes for the
    /// request ID, 8192 for the URL and 1024 for the user code.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        bounded(self.request_id(), 256)
            && match self {
                Self::Browser { url, user_code, .. } => {
                    bounded(url, 8192)
                        && (url.starts_with("https://")
                            || url.starts_with("http://localhost:")
                            || url.starts_with("http://127.0.0.1:"))
                        && user_code.as_ref().is_none_or(|code| bounded(code, 1024))
                }
                Self::Input { .. } | Self::NativeHandoff { .. } => true,
            }
    }
}

impl Drop for SensitiveAuthInteraction {
    fn drop(&mut self) {
        if let Self::Browser { url, user_code, .. } = self {
            url.zeroize();
            if let Some(code) = user_code {
                code.zeroize();
            }
        }
    }
}

impl AuthSensitiveInput {
    /// Create bounded secret input; invalid input is cleared on drop.
    /// # Errors
    /// Returns [`InvalidSensitiveInput`] for an empty identifier or value, an identifier over
    /// 256 bytes, a value over 16384 bytes, or control characters in either.
    pub fn new(request_id: String, value: String) -> Result<Self, InvalidSensitiveInput> {
        let input = Self { request_id, value };
        if !input.is_valid() {
            return Err(InvalidSensitiveInput);
        }
        Ok(input)
    }

    /// Match against the currently pending sensitive request.
    #[must_use]
    pub fn request_id(&self) -> &str {
        &self.request_id
    }

    /// Borrow only for direct authenticated transport to the owning plugin.
    #[must_use]
    pub fn expose_for_transport(&self) -> &str {
        &self.value
    }

    /// Decoding does not check semantic input bounds; receivers check them here.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        bounded(&self.request_id, 256) && bounded(&self.value, 16384)
    }
}

impl Drop for AuthSensitiveInput {
    fn drop(&mut self) {
        self.value.zeroize();
    }
}

/// Sanitized bounded-input rejection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidSensitiveInput;

impl std::fmt::Display for InvalidSensitiveInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("invalid sensitive authentication input")
    }
}
impl std::error::Error for InvalidSensitiveInput {}

fn bounded(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitive_payloads_redact_debug_and_bound_deserialized_input() {
        let input = AuthSensitiveInput::new("request".into(), "private-callback".into()).unwrap();
        assert!(!format!("{input:?}").contains("private-callback"));
        let effect = SensitiveAuthInteraction::Browser {
            request_id: "request".into(),
            url: "https://example.test/private".into(),
            user_code: Some("private-code".into()),
        };
        assert!(!format!("{effect:?}").contains("private"));
        assert!(effect.is_valid());
        let invalid: AuthSensitiveInput =
            serde_json::from_str(r#"{"request_id":"request","value":""}"#).unwrap();
        assert!(!invalid.is_valid());
    }

    #[test]
    fn unknown_future_custody_fails_closed() {
        assert!(serde_json::from_str::<AuthCustodyMode>("\"invented\"").is_err());
        assert_ne!(AuthReadiness::Ready, AuthReadiness::Verified);
    }
}

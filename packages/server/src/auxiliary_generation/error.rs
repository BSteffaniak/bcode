//! Typed failures for auxiliary inference. Provider and service causes remain intact until presentation.

use bcode_model::{ProviderError, ProviderErrorCategory, ProviderFailureCapability};
use bcode_plugin_sdk::generation::PluginStructuredGenerationFailureKind as FailureKind;
use bcode_provider_auth_models::external::ExternalAuthError;

#[cfg(test)]
#[path = "error_tests.rs"]
mod tests;

fn sanitize(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(text) => {
            *text = bcode_model_provider_runtime::sanitize_provider_diagnostic(text);
        }
        serde_json::Value::Object(fields) => {
            for value in fields.values_mut() {
                sanitize(value);
            }
        }
        serde_json::Value::Array(values) => {
            for value in values {
                sanitize(value);
            }
        }
        _ => {}
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum GenerationError {
    #[error("{0}")]
    Host(String),
    #[error("auxiliary generation cancelled")]
    Cancelled,
    #[error("auxiliary generation deadline exceeded")]
    DeadlineExceeded,
    #[error("the answer was cut off by the output limit")]
    OutputLimit,
    /// The approved external connection could not be used for this request.
    #[error("{}", external_failure(*.0))]
    ExternalConnection(ExternalAuthError),
    #[error("{}", super::super::provider_error_message(.0))]
    Provider(Box<ProviderError>),
    #[error("{}", bcode_model_provider_runtime::sanitize_provider_diagnostic(&.0.to_string()))]
    Service(#[from] bcode_plugin::PluginServiceCallError),
    #[error("{}", bcode_model_provider_runtime::sanitize_provider_diagnostic(&.0.to_string()))]
    Invocation(#[from] bcode_plugin::PluginLoadError),
    #[error("{primary}; additionally: {secondary}")]
    Secondary {
        primary: Box<Self>,
        secondary: Box<Self>,
    },
    /// The provider classified the selected model as unusable for the attempted serving
    /// surface or account; presentation is that of the underlying cause.
    #[error("{cause}")]
    ModelUnusable {
        cause: Box<Self>,
        /// The model is served, but not to this account.
        denied: bool,
    },
}

impl From<String> for GenerationError {
    fn from(message: String) -> Self {
        Self::Host(message)
    }
}

impl From<&str> for GenerationError {
    fn from(message: &str) -> Self {
        Self::Host(message.into())
    }
}

impl GenerationError {
    pub(super) fn diagnostic(&self) -> serde_json::Value {
        use serde_json::json;
        let mut value = match self {
            Self::Provider(error) => {
                let mut error = *error.clone();
                // Provider-native response text is not a public diagnostic contract.
                error.provider_message = None;
                json!({"kind": "provider", "error": error})
            }
            Self::Service(bcode_plugin::PluginServiceCallError::Service { code, message }) => {
                json!({"kind": "service", "code": code, "message": message})
            }
            Self::Secondary { primary, secondary } => {
                json!({"primary": primary.diagnostic(), "secondary": secondary.diagnostic()})
            }
            Self::ModelUnusable { cause, .. } => cause.diagnostic(),
            _ => json!({"kind": "host", "message": self.to_string()}),
        };
        sanitize(&mut value);
        value
    }

    /// Short secret-safe explanation for operators and degraded-path messages: the provider's
    /// normalized code and message, never provider-native response text.
    pub(super) fn summary(&self) -> String {
        let text = match self {
            Self::Provider(error) => format!("{}: {}", error.code, error.message),
            Self::Secondary { primary, secondary } => {
                format!(
                    "{}; additionally: {}",
                    primary.summary(),
                    secondary.summary()
                )
            }
            Self::ModelUnusable { cause, .. } => cause.summary(),
            _ => self.to_string(),
        };
        bcode_model_provider_runtime::sanitize_provider_diagnostic(&text)
    }

    /// Whether the selected model itself is unusable for this provider binding, so another
    /// model may still serve the request. Transport, auth, quota and output failures are not.
    pub(super) fn model_unusable(&self) -> bool {
        match self {
            Self::ModelUnusable { .. } => true,
            Self::Provider(error) => error.category == ProviderErrorCategory::ModelNotFound,
            Self::Secondary { primary, .. } => primary.model_unusable(),
            _ => false,
        }
    }

    /// What a caller that asked for one certain model can act on, from the provider's normalized
    /// classification and never from error text.
    pub(super) fn failure_kind(&self) -> FailureKind {
        match self {
            Self::Cancelled => FailureKind::Cancelled,
            Self::DeadlineExceeded => FailureKind::TimedOut,
            Self::OutputLimit => FailureKind::InvalidOutput,
            Self::ExternalConnection(error) => external_failure_kind(*error),
            Self::ModelUnusable { denied: true, .. } => FailureKind::Refused,
            Self::ModelUnusable { denied: false, .. } => FailureKind::ModelUnavailable,
            Self::Secondary { primary, .. } => primary.failure_kind(),
            Self::Provider(error) => provider_failure_kind(error),
            Self::Host(_) | Self::Service(_) | Self::Invocation(_) => FailureKind::Failed,
        }
    }

    pub(super) fn secondary(self, error: Self) -> Self {
        Self::Secondary {
            primary: Box::new(self),
            secondary: Box::new(error),
        }
    }
}

fn external_failure(error: ExternalAuthError) -> String {
    match error {
        // Not the caller's request: an alias or a profile set options next to the connection.
        ExternalAuthError::InvalidRequest => {
            "the external connection cannot be combined with this model's configured options".into()
        }
        error => error.to_string(),
    }
}

const fn external_failure_kind(error: ExternalAuthError) -> FailureKind {
    match error {
        // Signed in, but the provider does not vouch for this model with this connection.
        ExternalAuthError::DestinationRejected => FailureKind::Refused,
        ExternalAuthError::InvalidRequest
        | ExternalAuthError::UnsupportedState
        | ExternalAuthError::StateUnavailable => FailureKind::Failed,
        ExternalAuthError::NotApproved
        | ExternalAuthError::SourceUnavailable
        | ExternalAuthError::Expired
        | ExternalAuthError::AccountChanged
        | ExternalAuthError::DeclarationChanged => FailureKind::NotSignedIn,
    }
}

fn provider_failure_kind(error: &ProviderError) -> FailureKind {
    // The provider runtime reports an answer that does not fit the schema with this code.
    if error.code == "invalid_structured_output" {
        return FailureKind::InvalidOutput;
    }
    match error.category {
        ProviderErrorCategory::Auth => FailureKind::NotSignedIn,
        ProviderErrorCategory::Config
            if error.failure.as_ref().is_some_and(|failure| {
                matches!(
                    failure.capability,
                    ProviderFailureCapability::Authentication
                        | ProviderFailureCapability::TokenRefresh
                        | ProviderFailureCapability::CredentialStorage
                )
            }) =>
        {
            FailureKind::NotSignedIn
        }
        ProviderErrorCategory::RateLimit => FailureKind::OutOfUsage,
        ProviderErrorCategory::ModelNotFound => FailureKind::ModelUnavailable,
        ProviderErrorCategory::UnsupportedFeature => FailureKind::StructuredOutputUnsupported,
        ProviderErrorCategory::Timeout => FailureKind::TimedOut,
        ProviderErrorCategory::Cancelled => FailureKind::Cancelled,
        _ => FailureKind::Failed,
    }
}

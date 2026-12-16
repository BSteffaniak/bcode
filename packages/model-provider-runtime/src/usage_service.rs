//! Provider usage-service dispatch without protocol or plugin-specific policy.

use bcode_model::{TokenUsage, UsageDecoder};
use bcode_plugin_sdk::ServiceResponse;
use bcode_plugin_sdk::model_provider_service::Answer;

/// Answer `normalize_usage` from the provider's registered decoders.
///
/// # Errors
///
/// Returns `usage_normalization_failed` when the evidence is incomplete, unsupported or
/// invalid.
pub fn normalize_usage_service(
    provider: &str,
    decoders: &[&dyn UsageDecoder],
    original: &bcode_session_models::OriginalUsage,
) -> Answer<TokenUsage> {
    super::normalize_registered_usage(provider, decoders, original).map_err(|_| {
        ServiceResponse::error(
            "usage_normalization_failed",
            "original usage is incomplete, unsupported, or invalid",
        )
    })
}

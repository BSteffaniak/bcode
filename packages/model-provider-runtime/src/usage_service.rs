//! Provider usage-service dispatch without protocol or plugin-specific policy.

use bcode_model::{TokenUsage, UsageDecoder};
use bmux_plugin_sdk::author;

/// Answer `normalize_usage` from the provider's registered decoders.
///
/// While the evidence is not marked `complete`, output and total token counts are withheld.
///
/// # Errors
///
/// Returns `usage_normalization_failed` when the evidence is incompletely captured, unsupported or
/// invalid.
pub fn normalize_usage_service(
    provider: &str,
    decoders: &[&dyn UsageDecoder],
    original: &bcode_session_models::OriginalUsage,
) -> author::Result<TokenUsage> {
    super::normalize_registered_usage(provider, decoders, original).map_err(|_| {
        author::Error::service(
            "usage_normalization_failed",
            "original usage is incomplete, unsupported, or invalid",
        )
    })
}

//! `Default` for contract records that carry required fields.
//!
//! The wire requires these fields, so the generated records derive no `Default`. Code that
//! builds them field by field starts from these empty values.

use crate::{
    AuthPrimeResponse, AuthResetCreditConsumeRequest, AuthResetCreditConsumeResponse,
    AuthResetCreditSnapshot, AuthUsageMeterSnapshot, AuthUsageWindowRef, AuthUsageWindowSnapshot,
    ModelCatalogSupportHint, NativeWebSearchResponse, NativeWebSearchResult,
    ProviderAuthCredential, ProviderAuthStorageRef, ProviderContextFormat, ProviderRetryRule,
};

/// Implements `Default` with every field empty.
///
/// The records are generated, so `#[derive(Default)]` cannot be added to them; the macro keeps
/// these field-by-field impls from reading as hand-tuned values.
macro_rules! empty_default {
    ($($record:ident { $($field:ident),+ $(,)? }),+ $(,)?) => {
        $(
            impl Default for $record {
                fn default() -> Self {
                    Self {
                        $($field: Default::default()),+
                    }
                }
            }
        )+
    };
}

empty_default! {
    AuthPrimeResponse { status, before, after, touched, message },
    AuthResetCreditConsumeRequest { provider_context, redeem_request_id, credit_id },
    AuthResetCreditConsumeResponse { status, provider_code, windows_reset, message, after, usage_after, debug },
    AuthResetCreditSnapshot { credit_id, reset_type, status, granted_at, expires_at, title, description },
    AuthUsageMeterSnapshot { meter_id, meter_name, windows },
    AuthUsageWindowRef { meter_id, window_id },
    AuthUsageWindowSnapshot { window_id, window_duration_secs, resets_at_unix, used_percent, used_amount, limit_amount, observed_at_unix, source },
    ModelCatalogSupportHint { provider, auth_mode, api_surface, integration },
    NativeWebSearchResponse { provider, results, partial, message },
    NativeWebSearchResult { title, url, snippet, published, source },
    ProviderAuthCredential { value, source },
    ProviderAuthStorageRef { backend, profile, key, vault },
    ProviderRetryRule { id, enabled, provider_plugin_id, provider_plugin_id_contains, model_id, model_id_contains, retry_forever, max_retries, initial_delay_ms, max_delay_ms, use_provider_retry_hint, r#match },
}

impl Default for ProviderContextFormat {
    fn default() -> Self {
        Self {
            version: 1,
            compatibility_key: String::new(),
        }
    }
}

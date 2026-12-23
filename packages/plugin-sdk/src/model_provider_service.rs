//! What a plugin serving the generated `model-provider/v1` contract
//! ([`bcode_model::contract::v1::ModelProvider`]) answers for the operations it does not support.

/// The refusal of an operation a provider does not implement.
#[must_use]
pub fn unsupported() -> bmux_plugin_sdk::author::Error {
    bmux_plugin_sdk::author::Error::service(
        "unsupported_operation",
        "unsupported model provider operation",
    )
}

/// The types [`unsupported_model_operations`](crate::unsupported_model_operations) names.
#[doc(hidden)]
pub mod operations {
    pub use bcode_model::{
        AuthPrimeRequest, AuthPrimeResponse, AuthResetCreditConsumeRequest,
        AuthResetCreditConsumeResponse, AuthResetCreditsRequest, AuthResetCreditsResponse,
        AuthUsageRequest, AuthUsageResponse, CompactContextRequest, CompactContextResponse,
        ContextManagementCapabilities, ContextManagementCapabilitiesRequest, HistoryCapabilities,
        HistoryCapabilitiesRequest, ListHistoryPageRequest, ListHistoryPageResponse,
        LoadHistorySnapshotRequest, NativeWebSearchRequest, NativeWebSearchResponse, OriginalUsage,
        StartupModelChoicesResponse, StartupReadinessRequest, StartupReadinessResponse,
        StartupRecommendationRequest, StartupRecommendationResponse, TokenUsage,
        VerifyImageUploadRequest, VerifyImageUploadResponse, VerifyModelRequest,
        VerifyModelResponse,
    };
    pub use bcode_session_import::ImportableHistorySnapshot;
    pub use bmux_plugin_sdk::author::{Call, Error, Result};

    /// The refusal of an optional operation a provider does not implement.
    pub fn unsupported<T>() -> std::future::Ready<Result<T>> {
        std::future::ready(Err(super::unsupported()))
    }
}

/// Answer the named optional `model-provider/v1` operations with `unsupported_operation`.
///
/// For the operations a plugin's `ModelProvider` implementation does not support, written once
/// inside its `impl` block.
#[macro_export]
macro_rules! unsupported_model_operations {
    (@operation startup_readiness) => {
        $crate::unsupported_model_operations!(@answer startup_readiness, StartupReadinessRequest, StartupReadinessResponse);
    };
    (@operation startup_recommendation) => {
        $crate::unsupported_model_operations!(@answer startup_recommendation, StartupRecommendationRequest, StartupRecommendationResponse);
    };
    (@operation startup_model_choices) => {
        $crate::unsupported_model_operations!(@answer startup_model_choices, StartupRecommendationRequest, StartupModelChoicesResponse);
    };
    (@operation history_capabilities) => {
        $crate::unsupported_model_operations!(@answer history_capabilities, HistoryCapabilitiesRequest, HistoryCapabilities);
    };
    (@operation list_history_page) => {
        $crate::unsupported_model_operations!(@answer list_history_page, ListHistoryPageRequest, ListHistoryPageResponse);
    };
    (@operation load_history_snapshot) => {
        $crate::unsupported_model_operations!(@answer load_history_snapshot, LoadHistorySnapshotRequest, ImportableHistorySnapshot);
    };
    (@operation context_management_capabilities) => {
        $crate::unsupported_model_operations!(@answer context_management_capabilities, ContextManagementCapabilitiesRequest, ContextManagementCapabilities);
    };
    (@operation compact_context) => {
        $crate::unsupported_model_operations!(@answer compact_context, CompactContextRequest, CompactContextResponse);
    };
    (@operation verify_image_upload) => {
        $crate::unsupported_model_operations!(@answer verify_image_upload, VerifyImageUploadRequest, VerifyImageUploadResponse);
    };
    (@operation verify_model) => {
        $crate::unsupported_model_operations!(@answer verify_model, VerifyModelRequest, VerifyModelResponse);
    };
    (@operation native_web_search) => {
        $crate::unsupported_model_operations!(@answer native_web_search, NativeWebSearchRequest, NativeWebSearchResponse);
    };
    (@operation auth_usage) => {
        $crate::unsupported_model_operations!(@answer auth_usage, AuthUsageRequest, AuthUsageResponse);
    };
    (@operation auth_prime) => {
        $crate::unsupported_model_operations!(@answer auth_prime, AuthPrimeRequest, AuthPrimeResponse);
    };
    (@operation auth_reset_credits) => {
        $crate::unsupported_model_operations!(@answer auth_reset_credits, AuthResetCreditsRequest, AuthResetCreditsResponse);
    };
    (@operation auth_reset_credit_consume) => {
        $crate::unsupported_model_operations!(@answer auth_reset_credit_consume, AuthResetCreditConsumeRequest, AuthResetCreditConsumeResponse);
    };
    (@operation normalize_usage) => {
        $crate::unsupported_model_operations!(@answer normalize_usage, OriginalUsage, TokenUsage);
    };
    (@answer $name:ident, $request:ident, $response:ident) => {
        fn $name(
            &self,
            _cx: &$crate::model_provider_service::operations::Call,
            _request: $crate::model_provider_service::operations::$request,
        ) -> impl ::std::future::Future<
            Output = $crate::model_provider_service::operations::Result<
                $crate::model_provider_service::operations::$response,
            >,
        > + Send {
            $crate::model_provider_service::operations::unsupported()
        }
    };
    ($($name:ident),+ $(,)?) => {
        $($crate::unsupported_model_operations!(@operation $name);)+
    };
}

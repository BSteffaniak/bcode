//! Serving the generated `model-provider/v1` contract from a product plugin.
//!
//! A provider implements [`ModelProvider`] with typed handlers and answers every
//! model-provider request with [`serve`]. Requests and responses cross as the generated
//! client's checked frames, and `run_turn` events as the contract's typed event frames. A
//! failure to run an operation is the call's error (a [`ServiceResponse`] error); optional
//! operations a provider does not implement answer `unsupported_operation`.

use bcode_model::contract::client::{
    AuthPrimeEndpoint, AuthResetCreditConsumeEndpoint, AuthResetCreditsEndpoint, AuthUsageEndpoint,
    CapabilitiesEndpoint, CompactContextEndpoint, ContextManagementCapabilitiesEndpoint,
    HistoryCapabilitiesEndpoint, ListHistoryPageEndpoint, LoadHistorySnapshotEndpoint,
    ModelsEndpoint, NativeWebSearchEndpoint, NormalizeUsageEndpoint, RunTurnEndpoint,
    StartupModelChoicesEndpoint, StartupReadinessEndpoint, StartupRecommendationEndpoint,
    ValidateConfigEndpoint, VerifyImageUploadEndpoint, VerifyModelEndpoint,
};
use bcode_model::{
    AuthPrimeRequest, AuthPrimeResponse, AuthResetCreditConsumeRequest,
    AuthResetCreditConsumeResponse, AuthResetCreditsRequest, AuthResetCreditsResponse,
    AuthUsageRequest, AuthUsageResponse, CompactContextRequest, CompactContextResponse,
    ContextManagementCapabilities, ContextManagementCapabilitiesRequest, HistoryCapabilities,
    HistoryCapabilitiesRequest, ListHistoryPageRequest, ListHistoryPageResponse,
    LoadHistorySnapshotRequest, ModelList, ModelListRequest, ModelTurnRequest,
    NativeWebSearchRequest, NativeWebSearchResponse, OriginalUsage, ProviderCapabilities,
    ProviderCapabilitiesRequest, ProviderTurnEvent, RunTurnResponse, StartupModelChoicesResponse,
    StartupReadinessRequest, StartupReadinessResponse, StartupRecommendationRequest,
    StartupRecommendationResponse, TokenUsage, ValidateConfigRequest, ValidateConfigResponse,
    VerifyImageUploadRequest, VerifyImageUploadResponse, VerifyModelRequest, VerifyModelResponse,
};
use bcode_session_import::ImportableHistorySnapshot;

use crate::{
    NativeServiceContext, ServiceEventEmitter, ServiceRequest, ServiceResponse,
    decode_endpoint_request, endpoint_response,
};

/// The outcome of one typed operation: its response, or the service error to answer with.
pub type Answer<T> = Result<T, ServiceResponse>;

/// Whether `request` is addressed to the model-provider contract.
#[must_use]
pub fn is_model_provider_request(request: &ServiceRequest) -> bool {
    request.interface_id == bcode_model::contract::INTERFACE_ID.as_str()
}

/// The answer to an optional operation a provider does not implement.
#[must_use]
pub fn unsupported() -> ServiceResponse {
    ServiceResponse::error(
        "unsupported_operation",
        "unsupported model provider operation",
    )
}

/// The `run_turn` event stream of one turn.
///
/// Each event crosses as the contract's typed event frame. Emitting waits for the
/// consumer's credit, so a provider produces no faster than its consumer takes events.
#[derive(Debug, Clone, Copy)]
pub struct TurnEvents<'a> {
    emitter: &'a ServiceEventEmitter,
}

impl<'a> TurnEvents<'a> {
    /// The turn event stream carried by `emitter`.
    #[must_use]
    pub const fn new(emitter: &'a ServiceEventEmitter) -> Self {
        Self { emitter }
    }

    /// Emit one event once the consumer holds credit for it.
    ///
    /// # Errors
    ///
    /// Returns an error when the event cannot be encoded or the stream ended (the call was
    /// cancelled or its consumer went away); the provider then stops the turn.
    pub fn emit(&self, event: &ProviderTurnEvent) -> Result<(), String> {
        let payload = bcode_model::encode_turn_event(event)?;
        self.emitter.try_emit(&payload)
    }
}

/// Typed handlers for every model-provider operation.
///
/// `capabilities`, `models`, `validate_config` and `run_turn` are required; every other
/// operation is optional and answers `unsupported_operation` unless implemented. Handlers
/// receive the invocation context for configuration, credentials, the bridge and
/// cancellation.
pub trait ModelProvider {
    /// Stable provider identity and truthful capability declarations.
    ///
    /// # Errors
    ///
    /// Returns the service error to answer with.
    fn capabilities(
        &self,
        context: &NativeServiceContext,
        request: ProviderCapabilitiesRequest,
    ) -> Answer<ProviderCapabilities>;

    /// Unique model ids and truthful per-model capabilities.
    ///
    /// # Errors
    ///
    /// Returns the service error to answer with.
    fn models(
        &self,
        context: &NativeServiceContext,
        request: ModelListRequest,
    ) -> Answer<ModelList>;

    /// Validate configuration, reporting problems as typed data.
    ///
    /// # Errors
    ///
    /// Returns the service error to answer with.
    fn validate_config(
        &self,
        context: &NativeServiceContext,
        request: ValidateConfigRequest,
    ) -> Answer<ValidateConfigResponse>;

    /// Serve one turn, emitting its ordered events, and return the terminal outcome.
    ///
    /// # Errors
    ///
    /// Returns the service error to answer with.
    fn run_turn(
        &self,
        context: &NativeServiceContext,
        request: ModelTurnRequest,
        events: TurnEvents<'_>,
    ) -> Answer<RunTurnResponse>;

    /// Offline readiness of one exact model.
    ///
    /// # Errors
    ///
    /// Returns the service error to answer with; `unsupported_operation` by default.
    fn startup_readiness(
        &self,
        _context: &NativeServiceContext,
        _request: StartupReadinessRequest,
    ) -> Answer<StartupReadinessResponse> {
        Err(unsupported())
    }

    /// Offline coding model recommendation.
    ///
    /// # Errors
    ///
    /// Returns the service error to answer with; `unsupported_operation` by default.
    fn startup_recommendation(
        &self,
        _context: &NativeServiceContext,
        _request: StartupRecommendationRequest,
    ) -> Answer<StartupRecommendationResponse> {
        Err(unsupported())
    }

    /// Offline local model choices.
    ///
    /// # Errors
    ///
    /// Returns the service error to answer with; `unsupported_operation` by default.
    fn startup_model_choices(
        &self,
        _context: &NativeServiceContext,
        _request: StartupRecommendationRequest,
    ) -> Answer<StartupModelChoicesResponse> {
        Err(unsupported())
    }

    /// Static history support.
    ///
    /// # Errors
    ///
    /// Returns the service error to answer with; `unsupported_operation` by default.
    fn history_capabilities(
        &self,
        _context: &NativeServiceContext,
        _request: HistoryCapabilitiesRequest,
    ) -> Answer<HistoryCapabilities> {
        Err(unsupported())
    }

    /// One bounded page of remote history.
    ///
    /// # Errors
    ///
    /// Returns the service error to answer with; `unsupported_operation` by default.
    fn list_history_page(
        &self,
        _context: &NativeServiceContext,
        _request: ListHistoryPageRequest,
    ) -> Answer<ListHistoryPageResponse> {
        Err(unsupported())
    }

    /// One complete selected-branch history snapshot.
    ///
    /// # Errors
    ///
    /// Returns the service error to answer with; `unsupported_operation` by default.
    fn load_history_snapshot(
        &self,
        _context: &NativeServiceContext,
        _request: LoadHistorySnapshotRequest,
    ) -> Answer<ImportableHistorySnapshot> {
        Err(unsupported())
    }

    /// Context behavior of the active provider surface.
    ///
    /// # Errors
    ///
    /// Returns the service error to answer with; `unsupported_operation` by default.
    fn context_management_capabilities(
        &self,
        _context: &NativeServiceContext,
        _request: ContextManagementCapabilitiesRequest,
    ) -> Answer<ContextManagementCapabilities> {
        Err(unsupported())
    }

    /// Provider-native context compaction.
    ///
    /// # Errors
    ///
    /// Returns the service error to answer with; `unsupported_operation` by default.
    fn compact_context(
        &self,
        _context: &NativeServiceContext,
        _request: CompactContextRequest,
    ) -> Answer<CompactContextResponse> {
        Err(unsupported())
    }

    /// Authorized bounded image upload verification.
    ///
    /// # Errors
    ///
    /// Returns the service error to answer with; `unsupported_operation` by default.
    fn verify_image_upload(
        &self,
        _context: &NativeServiceContext,
        _request: VerifyImageUploadRequest,
    ) -> Answer<VerifyImageUploadResponse> {
        Err(unsupported())
    }

    /// Bounded model probe.
    ///
    /// # Errors
    ///
    /// Returns the service error to answer with; `unsupported_operation` by default.
    fn verify_model(
        &self,
        _context: &NativeServiceContext,
        _request: VerifyModelRequest,
    ) -> Answer<VerifyModelResponse> {
        Err(unsupported())
    }

    /// Provider-native web search.
    ///
    /// # Errors
    ///
    /// Returns the service error to answer with; `unsupported_operation` by default.
    fn native_web_search(
        &self,
        _context: &NativeServiceContext,
        _request: NativeWebSearchRequest,
    ) -> Answer<NativeWebSearchResponse> {
        Err(unsupported())
    }

    /// Auth-backed usage snapshots.
    ///
    /// # Errors
    ///
    /// Returns the service error to answer with; `unsupported_operation` by default.
    fn auth_usage(
        &self,
        _context: &NativeServiceContext,
        _request: AuthUsageRequest,
    ) -> Answer<AuthUsageResponse> {
        Err(unsupported())
    }

    /// Prime auth state without a model turn.
    ///
    /// # Errors
    ///
    /// Returns the service error to answer with; `unsupported_operation` by default.
    fn auth_prime(
        &self,
        _context: &NativeServiceContext,
        _request: AuthPrimeRequest,
    ) -> Answer<AuthPrimeResponse> {
        Err(unsupported())
    }

    /// Auth reset-credit state.
    ///
    /// # Errors
    ///
    /// Returns the service error to answer with; `unsupported_operation` by default.
    fn auth_reset_credits(
        &self,
        _context: &NativeServiceContext,
        _request: AuthResetCreditsRequest,
    ) -> Answer<AuthResetCreditsResponse> {
        Err(unsupported())
    }

    /// Consume one reset credit.
    ///
    /// # Errors
    ///
    /// Returns the service error to answer with; `unsupported_operation` by default.
    fn auth_reset_credit_consume(
        &self,
        _context: &NativeServiceContext,
        _request: AuthResetCreditConsumeRequest,
    ) -> Answer<AuthResetCreditConsumeResponse> {
        Err(unsupported())
    }

    /// Offline normalization of retained billing evidence.
    ///
    /// # Errors
    ///
    /// Returns the service error to answer with; `unsupported_operation` by default.
    fn normalize_usage(
        &self,
        _context: &NativeServiceContext,
        _original: OriginalUsage,
    ) -> Answer<TokenUsage> {
        Err(unsupported())
    }
}

/// Answer one model-provider request with `provider`'s typed handler.
///
/// A handler runs only for its own operation, after its request decoded; an undecodable
/// request, another interface or an unknown operation is answered without calling one.
#[must_use]
pub fn serve(provider: &impl ModelProvider, context: &NativeServiceContext) -> ServiceResponse {
    use bcode_model::contract as model;
    let request = &context.request;
    if !is_model_provider_request(request) {
        return ServiceResponse::error(
            "unsupported_interface",
            "unsupported model provider service interface",
        );
    }
    macro_rules! answer {
        ($endpoint:ty, |$decoded:ident| $handle:expr) => {
            decode_endpoint_request::<$endpoint>(request)
                .and_then(|$decoded| $handle)
                .map(|value| endpoint_response::<$endpoint>(&value))
        };
    }
    let operation = request.operation.as_str();
    let answer = if operation == model::OP_CAPABILITIES.as_str() {
        answer!(CapabilitiesEndpoint, |r| provider
            .capabilities(context, r.request))
    } else if operation == model::OP_MODELS.as_str() {
        answer!(ModelsEndpoint, |r| provider.models(context, r.request))
    } else if operation == model::OP_VALIDATE_CONFIG.as_str() {
        answer!(ValidateConfigEndpoint, |r| provider
            .validate_config(context, r.request))
    } else if operation == model::OP_RUN_TURN.as_str() {
        answer!(RunTurnEndpoint, |r| provider.run_turn(
            context,
            r.request,
            TurnEvents::new(&context.events)
        ))
    } else if operation == model::OP_STARTUP_READINESS.as_str() {
        answer!(StartupReadinessEndpoint, |r| provider
            .startup_readiness(context, r.request))
    } else if operation == model::OP_STARTUP_RECOMMENDATION.as_str() {
        answer!(StartupRecommendationEndpoint, |r| provider
            .startup_recommendation(context, r.request))
    } else if operation == model::OP_STARTUP_MODEL_CHOICES.as_str() {
        answer!(StartupModelChoicesEndpoint, |r| provider
            .startup_model_choices(context, r.request))
    } else if operation == model::OP_HISTORY_CAPABILITIES.as_str() {
        answer!(HistoryCapabilitiesEndpoint, |r| provider
            .history_capabilities(context, r.request))
    } else if operation == model::OP_LIST_HISTORY_PAGE.as_str() {
        answer!(ListHistoryPageEndpoint, |r| provider
            .list_history_page(context, r.request))
    } else if operation == model::OP_LOAD_HISTORY_SNAPSHOT.as_str() {
        answer!(LoadHistorySnapshotEndpoint, |r| provider
            .load_history_snapshot(context, r.request))
    } else if operation == model::OP_CONTEXT_MANAGEMENT_CAPABILITIES.as_str() {
        answer!(ContextManagementCapabilitiesEndpoint, |r| provider
            .context_management_capabilities(context, r.request))
    } else if operation == model::OP_COMPACT_CONTEXT.as_str() {
        answer!(CompactContextEndpoint, |r| provider
            .compact_context(context, r.request))
    } else if operation == model::OP_VERIFY_IMAGE_UPLOAD.as_str() {
        answer!(VerifyImageUploadEndpoint, |r| provider
            .verify_image_upload(context, r.request))
    } else if operation == model::OP_VERIFY_MODEL.as_str() {
        answer!(VerifyModelEndpoint, |r| provider
            .verify_model(context, r.request))
    } else if operation == model::OP_NATIVE_WEB_SEARCH.as_str() {
        answer!(NativeWebSearchEndpoint, |r| provider
            .native_web_search(context, r.request))
    } else if operation == model::OP_AUTH_USAGE.as_str() {
        answer!(AuthUsageEndpoint, |r| provider
            .auth_usage(context, r.request))
    } else if operation == model::OP_AUTH_PRIME.as_str() {
        answer!(AuthPrimeEndpoint, |r| provider
            .auth_prime(context, r.request))
    } else if operation == model::OP_AUTH_RESET_CREDITS.as_str() {
        answer!(AuthResetCreditsEndpoint, |r| provider
            .auth_reset_credits(context, r.request))
    } else if operation == model::OP_AUTH_RESET_CREDIT_CONSUME.as_str() {
        answer!(AuthResetCreditConsumeEndpoint, |r| provider
            .auth_reset_credit_consume(context, r.request))
    } else if operation == model::OP_NORMALIZE_USAGE.as_str() {
        answer!(NormalizeUsageEndpoint, |r| provider
            .normalize_usage(context, r.original))
    } else {
        Err(unsupported())
    };
    answer.unwrap_or_else(|response| response)
}

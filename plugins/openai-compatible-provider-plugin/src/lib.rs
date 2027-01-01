#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! OpenAI-compatible model provider plugin for Bcode.
//!
//! `OpenAI` Responses context items are opaque provider data. Explicit and provider-managed
//! compaction preserve each raw item as JSON and attach one provider-owned format identity used by
//! the host to decide whether the item may be replayed. Unknown item fields must survive an exact
//! deserialize/persist/replay round trip.

/// Credential documents owned by other coding agents, usable in place after consent.
pub mod external_auth;

mod broker_offers;
mod diagnostics;
mod discovery;
/// Provider-owned conversion of external conversation history.
pub mod history;
mod model_availability;
mod model_observation;
mod opencode_go;
mod refresh;
mod startup;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bcode_config::AuthMode;
use bcode_model::contract::v1::ModelProvider;
use bcode_model::{
    CompactContextRequest, CompactContextResponse, ContentBlock, ContextManagementCapabilities,
    ContextManagementCapabilitiesRequest, MessageRole, ModelCapability, ModelCatalogHints,
    ModelCatalogPolicy, ModelCatalogSupportHint, ModelInfo, ModelList, ModelListAuthority,
    ModelListRequest, ModelMessage, ModelMetadataSource, ModelPricingInfo, ModelPricingSource,
    ModelPricingUnit, ModelReasoningCapabilitySource, ModelTokenPrice, ModelTurnRequest,
    NativeWebSearchRequest, NativeWebSearchResponse, NativeWebSearchResult, ProviderAuthCandidate,
    ProviderCapabilities, ProviderCapability, ProviderContextFormat, ProviderError,
    ProviderErrorCategory, ProviderErrorSource, ProviderRequestContext, ProviderRequestProjection,
    ProviderRetryRule, ProviderRetryRuleMatch, ProviderTurnEvent, RunTurnResponse, StopReason,
    TokenUsage, ToolCall, ValidateConfigResponse,
};
use bcode_model_provider_runtime::{
    ProviderRuntime, ProviderRuntimeError, RetainedRuntime, forward_turn,
    retry_hint_from_json_value, retry_hint_from_response_parts, sanitize_provider_diagnostic,
    wire_tool_name,
};
#[cfg(test)]
use bcode_openai_responses::usage::OpenAiUsage;
use bcode_openai_responses::usage::OpenAiUsageContext;
use bcode_openai_responses::{
    ReasoningItemAccumulator, ResponsesContextManagement, ResponsesEventSink, ResponsesInputItem,
    ResponsesNativeSearchBody, ResponsesReasoningOptions, ResponsesReasoningSummary,
    ResponsesRequest, ResponsesRequestCapabilities, ResponsesStreamLine, ResponsesTextFormat,
    ResponsesTextOptions, ResponsesTool, StreamLineDecoder, StreamOutcome, ToolCallAccumulator,
    classify_responses_stream_line, ensure_reasoning_activity_started, image_data_url,
    joined_text_content, parse_tool_arguments, process_responses_function_arguments_delta,
    process_responses_function_arguments_done, process_responses_output_item,
    process_responses_reasoning_delta, process_responses_reasoning_done,
    process_responses_reasoning_output_item, reasoning_output_index, response_instruction_bundle,
    responses_event_type, responses_incomplete_reason, responses_output_item_is_refusal,
    responses_output_item_text, responses_text_delta, stream_decode_failed, stream_line_data,
};
use bcode_plugin_sdk::path::display_from_current_dir;
use bcode_plugin_sdk::{InvocationHostPort, NestedServiceError, activation};
use bcode_provider_auth::auth_pool_state;
use bcode_provider_auth_models::{
    AUTH_FLOW_SCHEMA_VERSION, AUTH_PROVIDER_CONTRIBUTION_SCHEMA_VERSION, AuthCredentialStorage,
    AuthDiagnostic, AuthDiagnosticSeverity, AuthFlowEffect, AuthFlowOperation, AuthFlowRequest,
    AuthFlowResponse, AuthFlowStatus, AuthMethodContribution, AuthProviderContribution,
    AuthSecretField, AuthSecretValidation, auth_contract,
};
use bmux_plugin_sdk::ServiceCancellation;
use bmux_plugin_sdk::author::{self, Call, Deactivation, Declarations, Plugin};
use bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink;
use chat_reasoning::{ReasoningReplay, ReasoningStream, ReplayRecorder};
use rand::TryRngCore as _;
use rand::rngs::OsRng;
use reqwest::Client;
use reqwest::header::HeaderMap;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::cmp::Ordering as CmpOrdering;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

mod chat_reasoning;
mod chatgpt_app;
mod context_compaction;
mod image_upload;
mod machine_sign_in;
mod request_compression;
mod turn_routing;

type TurnEvents = TypedServiceEventSink<ProviderTurnEvent>;

const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
const DEFAULT_XAI_BASE_URL: &str = "https://api.x.ai/v1";
const PROVIDER_ID: &str = "bcode.openai-compatible";
const OPENAI_CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const OPENAI_CODEX_AUTHORIZE_URL: &str = "https://auth.openai.com/oauth/authorize";
const OPENAI_CODEX_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
const OPENAI_CODEX_DEVICE_USER_CODE_URL: &str =
    "https://auth.openai.com/api/accounts/deviceauth/usercode";
const OPENAI_CODEX_DEVICE_TOKEN_URL: &str = "https://auth.openai.com/api/accounts/deviceauth/token";
const OPENAI_CODEX_DEVICE_VERIFICATION_URL: &str = "https://auth.openai.com/codex/device";
const OPENAI_CODEX_DEVICE_REDIRECT_URI: &str = "https://auth.openai.com/deviceauth/callback";
const OPENAI_CODEX_SCOPE: &str = "openid profile email offline_access";
const OPENAI_CODEX_OAUTH_PORT: u16 = 1455;
const OPENAI_BROWSER_PROMPT_ID: &str = "callback_url";
const OPENAI_BROWSER_WAIT_MILLIS: u64 = 500;
const OPENAI_BROWSER_MAX_POLLS: u16 = 1_200;
const OPENAI_AUTH_MAX_POLLS: u16 = 300;
const OPENAI_CODEX_API_ENDPOINT: &str = "https://chatgpt.com/backend-api/codex/responses";
const OPENAI_DIALECT_SETTING: &str = "dialect";
const OPENAI_NAMESPACED_DIALECT_SETTING: &str = "openai.dialect";

/// Typed provider-native options for the `OpenAI` Responses API.
///
/// These fields are intentionally separate from provider-neutral model parameters. The Chat
/// Completions dialect rejects them before network work instead of silently ignoring them.
/// Responses dialects send the set fields to the endpoint, which decides whether it supports them.
/// Explicit context compaction and native web search ignore these fields.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenAiResponsesRequestOptions {
    /// Provider service tier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<OpenAiServiceTier>,
    /// Provider truncation policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncation: Option<OpenAiTruncation>,
    /// Stable end-user identifier used by provider abuse monitoring. An empty value is rejected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub safety_identifier: Option<String>,
    /// Provider-specific prompt cache retention policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache_retention: Option<OpenAiPromptCacheRetention>,
}

/// `OpenAI` request service tier.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenAiServiceTier {
    /// Let `OpenAI` select the tier from project configuration.
    Auto,
    /// Use standard default processing.
    Default,
    /// Use lower-cost flex processing.
    Flex,
    /// Use priority processing, which `OpenAI` also calls Fast mode.
    Priority,
    /// Use Ultrafast processing on the models that support it.
    Ultrafast,
}

/// `OpenAI` Responses input truncation policy.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenAiTruncation {
    /// Let the provider truncate when necessary.
    Auto,
    /// Reject requests that exceed the model context.
    Disabled,
}

/// `OpenAI` prompt-cache retention policy.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenAiPromptCacheRetention {
    /// Use in-memory cache retention.
    InMemory,
    /// Retain eligible cache data for 24 hours.
    #[serde(rename = "24h")]
    TwentyFourHours,
}

impl bcode_model::ProviderRequestExtension for OpenAiResponsesRequestOptions {
    const PROVIDER_ID: &'static str = PROVIDER_ID;
}

/// OpenAI-compatible model provider plugin.
#[derive(Default)]
pub struct OpenAiCompatibleProviderPlugin {
    state: Arc<Mutex<OpenAiCompatibleProviderState>>,
    app_sign_ins: Arc<Mutex<chatgpt_app::SignIns>>,
    runtime: RetainedRuntime,
    refresh_backoff: Arc<refresh::RefreshBackoff>,
}

#[derive(Debug, Default)]
struct OpenAiCompatibleProviderState {
    next_turn: u64,
    routing: turn_routing::TurnRouting,
    /// Turns whose `run_turn` call is still streaming, so deactivation can cancel them.
    turns: BTreeMap<u64, TurnState>,
    auth_flows: BTreeMap<String, OpenAiAuthFlowState>,
}

struct PushTurnCleanup<'a> {
    state: &'a Mutex<OpenAiCompatibleProviderState>,
    id: u64,
    turn: TurnState,
}

impl Drop for PushTurnCleanup<'_> {
    fn drop(&mut self) {
        self.turn.cancel();
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .turns
            .remove(&self.id);
    }
}

mod attempt_timing;

/// One turn: the queue its stream forwards, and what its worker records on the way there.
#[derive(Debug, Clone)]
struct TurnState {
    queue: bcode_model_provider_runtime::TurnState,
    timing: Arc<Mutex<attempt_timing::Recorder>>,
    routing: turn_routing::TurnRouting,
    usage_recorder: Arc<Mutex<Option<bcode_model_provider_runtime::UsageRecorder<'static>>>>,
    semantic_output_started: Arc<AtomicBool>,
    structured_output: Arc<Mutex<Option<bcode_model_provider_runtime::StructuredOutputCapture>>>,
    tool_calls: Arc<Mutex<Option<bcode_model_provider_runtime::ToolCallDecoder>>>,
}

#[derive(Debug)]
enum OpenAiAuthFlowState {
    Browser {
        profile: String,
        oauth_state: String,
        verifier: String,
        redirect_uri: String,
        listeners: Vec<TcpListener>,
        polls: u16,
    },
    Device {
        profile: String,
        device_auth_id: String,
        user_code: String,
        interval_millis: u64,
        polls: u16,
    },
}

#[derive(Debug, Deserialize)]
struct OpenAiDeviceUserCodeResponse {
    device_auth_id: String,
    user_code: String,
    interval: String,
}

#[derive(Debug, Deserialize)]
struct OpenAiDeviceTokenResponse {
    authorization_code: String,
    code_verifier: String,
}

#[derive(Deserialize)]
struct OpenAiAuthTokenResponse {
    access_token: String,
    #[serde(default)]
    id_token: Option<String>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
}

impl Default for TurnState {
    fn default() -> Self {
        let queue = bcode_model_provider_runtime::TurnState::default();
        // The recorders below decide from the request whether they report anything.
        queue.enable_original_usage();
        queue.enable_attempt_timing();
        Self {
            queue,
            timing: Arc::default(),
            routing: turn_routing::TurnRouting::default(),
            usage_recorder: Arc::default(),
            semantic_output_started: Arc::default(),
            structured_output: Arc::default(),
            tool_calls: Arc::default(),
        }
    }
}

/// Lock turn state. A worker that panicked holding it still publishes how its turn ended.
fn lock<T>(state: &Mutex<T>) -> MutexGuard<'_, T> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

impl TurnState {
    /// Hold text deltas until the turn ends and publish them decoded through `encoding`.
    fn capture_structured_output(
        &self,
        encoding: bcode_model_provider_runtime::StructuredOutputWireEncoding,
    ) {
        *lock(&self.structured_output) = Some(
            bcode_model_provider_runtime::StructuredOutputCapture::new(encoding),
        );
    }

    /// Decode tool calls for `request`'s strict tool schemas before publishing them.
    fn install_tool_schemas(&self, request: &ModelTurnRequest) {
        if let Some(schemas) = strict_tool_wire_schemas(request)
            && schemas.is_adapted()
        {
            *lock(&self.tool_calls) =
                Some(bcode_model_provider_runtime::ToolCallDecoder::new(schemas));
        }
    }

    /// Withhold wire-form argument deltas of adapted tools and decode their finished calls.
    fn decode_tool_call(&self, event: ProviderTurnEvent) -> Option<ProviderTurnEvent> {
        match lock(&self.tool_calls).as_mut() {
            Some(decoder) => decoder.filter(event),
            None => Some(event),
        }
    }

    /// Route `event` through an installed structured-output capture, returning the events to
    /// publish instead.
    fn captured(&self, event: &ProviderTurnEvent) -> Option<Vec<ProviderTurnEvent>> {
        let mut capture = lock(&self.structured_output);
        match event {
            ProviderTurnEvent::TextDelta { text } => {
                capture.as_mut()?.absorb(text);
                Some(Vec::new())
            }
            event if bcode_model_provider_runtime::StructuredOutputCapture::ends_with(event) => {
                Some(capture.take()?.finish(event.clone()))
            }
            _ => None,
        }
    }

    fn push(&self, event: ProviderTurnEvent) {
        if let Some(events) = self.captured(&event) {
            for event in events {
                self.push(event);
            }
            return;
        }
        let Some(event) = self.decode_tool_call(event) else {
            return;
        };
        diagnostics::event(&event);
        if matches!(
            &event,
            ProviderTurnEvent::TextDelta { .. }
                | ProviderTurnEvent::ReasoningDelta { .. }
                | ProviderTurnEvent::ReasoningActivity { .. }
                | ProviderTurnEvent::ToolCallStarted { .. }
                | ProviderTurnEvent::ToolCallDelta { .. }
                | ProviderTurnEvent::ToolCallFinished { .. }
                | ProviderTurnEvent::Output { .. }
        ) {
            self.semantic_output_started.store(true, Ordering::Release);
        }
        lock(&self.timing).observe(&event);
        if matches!(
            event,
            ProviderTurnEvent::TurnFinished { .. } | ProviderTurnEvent::Cancelled
        ) {
            let mut recorder = lock(&self.usage_recorder);
            if let Some(recorder) = recorder.as_mut() {
                recorder.finish(false, |event| self.push(event));
            }
        }
        self.queue.push(event);
    }

    fn configure_original_usage(
        &self,
        request: &ModelTurnRequest,
        dialect: OpenAiCompatibleDialect,
        model_id: &str,
    ) {
        let decoder: &'static dyn bcode_model::UsageDecoder = match dialect {
            OpenAiCompatibleDialect::ChatCompletions => {
                &bcode_openai_responses::ResponsesUsageDialect::ChatCompletions
            }
            _ => &bcode_openai_responses::ResponsesUsageDialect::OpenAi,
        };
        let context = openai_usage_context(request);
        let mut billing = BTreeMap::from([("model".into(), model_id.to_owned())]);
        if let Some(retention) = context.prompt_cache_retention {
            billing.insert("prompt_cache_retention".into(), retention);
        }
        if let Ok(Some(options)) = request
            .provider_context
            .extension::<OpenAiResponsesRequestOptions>()
            && let Some(tier) = options.service_tier
        {
            billing.insert(
                "service_tier".into(),
                match tier {
                    OpenAiServiceTier::Auto => "auto",
                    OpenAiServiceTier::Default => "default",
                    OpenAiServiceTier::Flex => "flex",
                    OpenAiServiceTier::Priority => "priority",
                    OpenAiServiceTier::Ultrafast => "ultrafast",
                }
                .into(),
            );
        }
        *lock(&self.usage_recorder) =
            Some(bcode_model_provider_runtime::UsageRecorder::for_request(
                PROVIDER_ID,
                decoder,
                request,
                billing,
            ));
    }

    fn observe_usage(&self, json: &str) {
        let mut recorder = lock(&self.usage_recorder);
        if let Some(recorder) = recorder.as_mut() {
            recorder.observe_json(json);
        }
    }

    fn finish_usage(&self, complete: bool) -> Option<TokenUsage> {
        let mut recorder = lock(&self.usage_recorder);
        recorder
            .as_mut()
            .filter(|recorder| complete || recorder.is_complete())
            .and_then(|recorder| recorder.finish(complete, |event| self.push(event)))
    }

    #[cfg(test)]
    fn drain(&self) -> Vec<ProviderTurnEvent> {
        self.queue.drain()
    }

    fn cancel(&self) {
        self.queue.cancel();
    }

    async fn cancelled(&self) {
        self.queue.cancelled().await;
    }

    fn is_cancelled(&self) -> bool {
        self.queue.is_cancelled()
    }
}

/// Publishes how a turn ended when its worker does not: a panic, an abort or a worker the
/// runtime refused. The call serving the turn waits for that end.
struct TurnCompletion {
    turn: TurnState,
    completed: bool,
}

impl Drop for TurnCompletion {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        if self.turn.is_cancelled() && !std::thread::panicking() {
            self.turn.push(ProviderTurnEvent::Cancelled);
            self.turn.push(ProviderTurnEvent::TurnFinished {
                stop_reason: StopReason::Cancelled,
            });
        } else {
            push_runtime_error(
                &self.turn,
                "provider worker ended before completing the turn",
            );
        }
    }
}

impl Plugin for OpenAiCompatibleProviderPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn ModelProvider>()
            .provide::<dyn auth_contract::v1::Auth>()
            .provide::<dyn bcode_broker_models::offers::v1::BrokerOffers>()
            .provide::<dyn bcode_broker_models::refusals::v1::BrokerRefusals>()
            .provide::<dyn bcode_machine_models::agent::v1::AgentSignIn>()
            .extend::<activation::point::Point>();
    }

    async fn deactivate(&self, _cx: &mut Deactivation) -> author::Result<()> {
        self.release().await
    }
}

/// The providers' authentication, contributed when the plugin activates.
impl activation::point::Behavior for OpenAiCompatibleProviderPlugin {
    fn contributions(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<activation::ActivationContributions>> + Send {
        std::future::ready(activation::contributions(
            &[],
            &auth_provider_contributions(),
        ))
    }
}

impl auth_contract::v1::Auth for OpenAiCompatibleProviderPlugin {
    async fn flow(&self, _cx: &Call, request: AuthFlowRequest) -> author::Result<AuthFlowResponse> {
        request
            .validate()
            .map_err(|error| author::Error::service("invalid_auth_flow", error.to_string()))?;
        let app = chatgpt_app::is_method(&request.provider_id, &request.method_id);
        if !app
            && (request.provider_id != "openai"
                || !matches!(request.method_id.as_str(), "chatgpt" | "device"))
        {
            return Err(author::Error::service(
                "unsupported_auth_method",
                "unsupported OpenAI authentication provider or method",
            ));
        }
        let runtime = self.runtime.get().map_err(|error| {
            author::Error::service(
                "auth_runtime_unavailable",
                format!("OpenAI authentication runtime unavailable: {error}"),
            )
        })?;
        let state = Arc::clone(&self.state);
        let app_sign_ins = Arc::clone(&self.app_sign_ins);
        runtime
            .execute(async move {
                if app {
                    let endpoints = chatgpt_app::Endpoints::default();
                    Ok(chatgpt_app::flow(request, &endpoints, &app_sign_ins).await)
                } else if request.method_id == "chatgpt" {
                    Self::openai_browser_auth_flow(state, request).await
                } else {
                    Self::openai_device_auth_flow(state, request).await
                }
            })
            .await
            .map(|flow| flow.unwrap_or_else(|error| auth_flow_failure(&error)))
            .map_err(|error| author::Error::service("auth_runtime_failed", error.to_string()))
    }

    async fn renew(
        &self,
        _cx: &Call,
        request: bcode_provider_auth_models::AuthRenewRequest,
    ) -> author::Result<bcode_provider_auth_models::AuthRenewResponse> {
        if !chatgpt_app::is_method(&request.provider_id, &request.method_id) {
            return Err(author::Error::service(
                "unsupported_auth_method",
                "this sign-in is not renewed separately",
            ));
        }
        self.runtime
            .get()
            .map_err(|error| runtime_error(&error))?
            .execute(async move {
                chatgpt_app::renew(&request, &chatgpt_app::Endpoints::default()).await
            })
            .await
            .map_err(|error| runtime_error(&error))
    }

    fn pool_compatibility(
        &self,
        _cx: &Call,
        request: bcode_provider_auth_models::AuthPoolCompatibilityRequest,
    ) -> impl Future<Output = author::Result<bcode_provider_auth_models::AuthPoolCompatibility>> + Send
    {
        std::future::ready(
            if request.validate().is_err() || request.provider_id != "openai" {
                Err(author::Error::service(
                    "unsupported_provider",
                    "unsupported pool compatibility request",
                ))
            } else {
                Ok(bcode_provider_auth_models::AuthPoolCompatibility {
                    schema_version: 1,
                    provider_id: "openai".to_owned(),
                    group: "subscription".to_owned(),
                    methods: vec!["chatgpt".to_owned(), "device".to_owned()],
                })
            },
        )
    }
}

/// The live cancellation of the operation `cx` serves.
fn cancellation(cx: &Call) -> ServiceCancellation {
    cx.cancellation().cloned().unwrap_or_default()
}

impl ModelProvider for OpenAiCompatibleProviderPlugin {
    fn capabilities(
        &self,
        _cx: &Call,
        request: bcode_model::ProviderCapabilitiesRequest,
    ) -> impl Future<Output = author::Result<ProviderCapabilities>> + Send {
        std::future::ready(Ok(capabilities_for_settings(&settings_for_context(
            &request.provider_context,
        ))))
    }

    async fn models(&self, _cx: &Call, request: ModelListRequest) -> author::Result<ModelList> {
        Ok(self.model_list(&request).await)
    }

    fn validate_config(
        &self,
        _cx: &Call,
        request: bcode_model::ValidateConfigRequest,
    ) -> impl Future<Output = author::Result<ValidateConfigResponse>> + Send {
        std::future::ready(Ok(Self::validate_provider_context(
            &request.provider_context,
        )))
    }

    async fn run_turn(
        &self,
        cx: &Call,
        request: ModelTurnRequest,
        events: TurnEvents,
        cancellation: ServiceCancellation,
    ) -> author::Result<RunTurnResponse> {
        // Without a host there is no credential custody, and expired credentials are refused.
        let host = bcode_plugin_sdk::definition::product_invocation(cx)
            .map_or_default(|invocation| invocation.host);
        self.serve_turn(host, &request, &events, &cancellation)
            .await
    }

    fn startup_readiness(
        &self,
        _cx: &Call,
        request: bcode_model::StartupReadinessRequest,
    ) -> impl Future<Output = author::Result<bcode_model::StartupReadinessResponse>> + Send {
        std::future::ready(Ok(startup::readiness_response(&request)))
    }

    fn startup_recommendation(
        &self,
        _cx: &Call,
        request: bcode_model::StartupRecommendationRequest,
    ) -> impl Future<Output = author::Result<bcode_model::StartupRecommendationResponse>> + Send
    {
        std::future::ready(Ok(startup::response(&request)))
    }

    fn startup_model_choices(
        &self,
        _cx: &Call,
        request: bcode_model::StartupRecommendationRequest,
    ) -> impl Future<Output = author::Result<bcode_model::StartupModelChoicesResponse>> + Send {
        std::future::ready(Ok(startup::choices_response(&request)))
    }

    fn history_capabilities(
        &self,
        cx: &Call,
        request: bcode_model::HistoryCapabilitiesRequest,
    ) -> impl Future<Output = author::Result<bcode_model::HistoryCapabilities>> + Send {
        std::future::ready(history::service::capabilities(&request, &cancellation(cx)))
    }

    async fn list_history_page(
        &self,
        cx: &Call,
        request: bcode_model::ListHistoryPageRequest,
    ) -> author::Result<bcode_model::ListHistoryPageResponse> {
        self.history(history::service::list(request, cancellation(cx)))
            .await
    }

    async fn load_history_snapshot(
        &self,
        cx: &Call,
        request: bcode_model::LoadHistorySnapshotRequest,
    ) -> author::Result<bcode_session_import::ImportableHistorySnapshot> {
        self.history(history::service::load(request, cancellation(cx)))
            .await
    }

    fn context_management_capabilities(
        &self,
        _cx: &Call,
        request: ContextManagementCapabilitiesRequest,
    ) -> impl Future<Output = author::Result<ContextManagementCapabilities>> + Send {
        let settings = settings_for_context(&request.provider_context);
        let opted_in =
            context_compaction::openai_context_compaction_opted_in(&request.provider_context);
        let supported = context_compaction::supports_openai_context_compaction(
            settings.dialect,
            &settings.base_url,
            opted_in,
        );
        std::future::ready(Ok(ContextManagementCapabilities {
            provider_managed: supported,
            native_compaction: supported,
            context_format: supported.then(|| context_compaction::openai_context_format(&settings)),
        }))
    }

    async fn compact_context(
        &self,
        _cx: &Call,
        request: CompactContextRequest,
    ) -> author::Result<CompactContextResponse> {
        self.execute(context_compaction::compact_context_inner(request))
            .await
    }

    async fn verify_image_upload(
        &self,
        cx: &Call,
        request: bcode_model::VerifyImageUploadRequest,
    ) -> author::Result<bcode_model::VerifyImageUploadResponse> {
        let runtime = self.runtime.get().map_err(|_| {
            author::Error::service(
                "image_upload_runtime_unavailable",
                "image upload verification runtime unavailable",
            )
        })?;
        // Runs to its end even if this call is abandoned, so the uploaded file is deleted.
        let verified = match runtime.try_spawn(image_upload::verify(request, cancellation(cx))) {
            Ok(task) => task.await,
            Err(error) => Err(error),
        }
        .map_err(|_| {
            author::Error::service(
                "image_upload_runtime_failed",
                "image upload verification runtime failed",
            )
        })?;
        Ok(verified.unwrap_or_else(image_upload::failure_report))
    }

    async fn verify_model(
        &self,
        _cx: &Call,
        request: bcode_model::VerifyModelRequest,
    ) -> author::Result<bcode_model::VerifyModelResponse> {
        let runtime = self.runtime.get().map_err(|error| runtime_error(&error))?;
        let verified = runtime
            .execute(verify_model_inner(request))
            .await
            .map_err(|error| runtime_error(&error))?;
        Ok(verified.unwrap_or_else(|error| verify_response_from_provider_error(&error)))
    }

    async fn native_web_search(
        &self,
        _cx: &Call,
        request: NativeWebSearchRequest,
    ) -> author::Result<NativeWebSearchResponse> {
        self.execute(native_web_search_inner(request)).await
    }

    async fn auth_usage(
        &self,
        _cx: &Call,
        request: bcode_model::AuthUsageRequest,
    ) -> author::Result<bcode_model::AuthUsageResponse> {
        self.execute(auth_usage_inner(request)).await
    }

    async fn auth_prime(
        &self,
        _cx: &Call,
        request: bcode_model::AuthPrimeRequest,
    ) -> author::Result<bcode_model::AuthPrimeResponse> {
        self.execute(auth_prime_inner(request)).await
    }

    async fn auth_reset_credits(
        &self,
        _cx: &Call,
        request: bcode_model::AuthResetCreditsRequest,
    ) -> author::Result<bcode_model::AuthResetCreditsResponse> {
        self.execute(auth_reset_credits_inner(request)).await
    }

    async fn auth_reset_credit_consume(
        &self,
        _cx: &Call,
        request: bcode_model::AuthResetCreditConsumeRequest,
    ) -> author::Result<bcode_model::AuthResetCreditConsumeResponse> {
        self.execute(auth_reset_credit_consume_inner(request)).await
    }

    fn normalize_usage(
        &self,
        _cx: &Call,
        original: bcode_model::OriginalUsage,
    ) -> impl Future<Output = author::Result<TokenUsage>> + Send {
        std::future::ready(bcode_model_provider_runtime::normalize_usage_service(
            PROVIDER_ID,
            usage_decoders(),
            &original,
        ))
    }
}

fn runtime_error(error: &ProviderRuntimeError) -> author::Error {
    author::Error::service("runtime_error", error.to_string())
}

fn auth_provider_contributions() -> [AuthProviderContribution; 5] {
    [
        chatgpt_app::contribution(),
        AuthProviderContribution {
            purpose: bcode_provider_auth_models::AuthProviderPurpose::Bcode,
            external_sources: Vec::new(),
            schema_version: AUTH_PROVIDER_CONTRIBUTION_SCHEMA_VERSION,
            provider_id: "opencode-go".to_owned(),
            display_name: "OpenCode Go".to_owned(),
            methods: vec![api_key_auth_method(
                "BCODE_OPENCODE_GO_API_KEY",
                "OpenCode Console API key",
            )],
        },
        AuthProviderContribution {
            purpose: bcode_provider_auth_models::AuthProviderPurpose::Bcode,
            external_sources: external_auth::external_sources("openai"),
            schema_version: AUTH_PROVIDER_CONTRIBUTION_SCHEMA_VERSION,
            provider_id: "openai".to_owned(),
            display_name: "OpenAI".to_owned(),
            methods: vec![
                api_key_auth_method("BCODE_OPENAI_API_KEY", "OpenAI API key"),
                openai_browser_auth_method(),
                openai_device_auth_method(),
            ],
        },
        AuthProviderContribution {
            purpose: bcode_provider_auth_models::AuthProviderPurpose::Bcode,
            external_sources: external_auth::external_sources("openrouter"),
            schema_version: AUTH_PROVIDER_CONTRIBUTION_SCHEMA_VERSION,
            provider_id: "openrouter".to_owned(),
            display_name: "OpenRouter".to_owned(),
            methods: vec![api_key_auth_method(
                "BCODE_OPENROUTER_API_KEY",
                "OpenRouter API key",
            )],
        },
        AuthProviderContribution {
            purpose: bcode_provider_auth_models::AuthProviderPurpose::Bcode,
            external_sources: external_auth::external_sources("xai"),
            schema_version: AUTH_PROVIDER_CONTRIBUTION_SCHEMA_VERSION,
            provider_id: "xai".to_owned(),
            display_name: "xAI".to_owned(),
            methods: vec![api_key_auth_method("BCODE_XAI_API_KEY", "xAI API key")],
        },
    ]
}

fn api_key_discovery_sources(
    storage_key: &str,
) -> Vec<bcode_provider_auth_models::AuthCredentialSource> {
    use bcode_provider_auth_models::AuthCredentialSource;
    let (name, provider) = match storage_key {
        "BCODE_OPENCODE_GO_API_KEY" => ("OPENCODE_GO_API_KEY", "opencode-go"),
        "BCODE_OPENAI_API_KEY" => ("OPENAI_API_KEY", "openai"),
        "BCODE_OPENROUTER_API_KEY" => ("OPENROUTER_API_KEY", "openrouter"),
        "BCODE_XAI_API_KEY" => ("XAI_API_KEY", "xai"),
        _ => return Vec::new(),
    };
    let mut sources = vec![
        AuthCredentialSource::Environment {
            name: name.to_owned(),
        },
        AuthCredentialSource::JsonFile {
            application: "OpenCode".to_owned(),
            relative_path: ".local/share/opencode/auth.json".to_owned(),
            pointer: format!("/{provider}/key"),
            discriminator: Some((format!("/{provider}/type"), "api".to_owned())),
        },
    ];
    if provider == "openai" {
        sources.push(AuthCredentialSource::JsonFile {
            application: "Codex (API key only)".to_owned(),
            relative_path: ".codex/auth.json".to_owned(),
            pointer: "/OPENAI_API_KEY".to_owned(),
            discriminator: None,
        });
    }
    sources
}

fn api_key_invocation_env(storage_key: &str) -> Vec<String> {
    let conventional = match storage_key {
        "BCODE_OPENCODE_GO_API_KEY" => "OPENCODE_GO_API_KEY",
        "BCODE_OPENAI_API_KEY" => "OPENAI_API_KEY",
        "BCODE_OPENROUTER_API_KEY" => "OPENROUTER_API_KEY",
        "BCODE_XAI_API_KEY" => "XAI_API_KEY",
        _ => return vec![storage_key.to_owned()],
    };
    vec![storage_key.to_owned(), conventional.to_owned()]
}

fn declared_api_key_env_value(
    context: &ProviderRequestContext,
    storage_key: &str,
) -> Option<(String, String)> {
    let AuthMethodContribution::SecretFields { fields, .. } =
        api_key_auth_method(storage_key, "API key")
    else {
        return None;
    };
    fields[0].first_invocation_env_value(|name| context_auth_env_value(context, name))
}

fn api_key_auth_method(storage_key: &str, prompt: &str) -> AuthMethodContribution {
    AuthMethodContribution::SecretFields {
        method_id: "api_key".to_owned(),
        display_name: "API key".to_owned(),
        fields: vec![AuthSecretField {
            invocation_env: api_key_invocation_env(storage_key),
            discovery_sources: api_key_discovery_sources(storage_key),
            credential_id: "api_key".to_owned(),
            storage_key: storage_key.to_owned(),
            prompt: prompt.to_owned(),
            optional: false,
            validation: AuthSecretValidation {
                min_bytes: Some(1),
                max_bytes: Some(512),
                required_prefix: None,
            },
        }],
        supports_verification: false,
        supports_revocation: false,
    }
}

fn openai_browser_auth_method() -> AuthMethodContribution {
    AuthMethodContribution::Interactive {
        method_id: "chatgpt".to_owned(),
        display_name: "ChatGPT browser OAuth".to_owned(),
        credentials: openai_oauth_credential_storage(),
        supports_revocation: false,
    }
}

fn openai_device_auth_method() -> AuthMethodContribution {
    AuthMethodContribution::Interactive {
        method_id: "device".to_owned(),
        display_name: "ChatGPT device code".to_owned(),
        credentials: openai_oauth_credential_storage(),
        supports_revocation: false,
    }
}

fn openai_oauth_credential_storage() -> Vec<AuthCredentialStorage> {
    [
        ("access_token", "BCODE_OPENAI_CODEX_ACCESS_TOKEN"),
        ("refresh_token", "BCODE_OPENAI_CODEX_REFRESH_TOKEN"),
        ("id_token", "BCODE_OPENAI_CODEX_ID_TOKEN"),
        ("expires_at", "BCODE_OPENAI_CODEX_EXPIRES_AT"),
        ("account_id", "BCODE_OPENAI_CODEX_ACCOUNT_ID"),
        ("auth_mode", "BCODE_OPENAI_AUTH_MODE"),
    ]
    .into_iter()
    .map(|(credential_id, storage_key)| AuthCredentialStorage {
        credential_id: credential_id.to_owned(),
        storage_key: storage_key.to_owned(),
    })
    .collect()
}

const fn cancelled_auth_flow_response() -> AuthFlowResponse {
    AuthFlowResponse {
        schema_version: AUTH_FLOW_SCHEMA_VERSION,
        status: AuthFlowStatus::Cancelled,
        state: None,
        effects: Vec::new(),
        credentials: BTreeMap::new(),
        diagnostics: Vec::new(),
    }
}

/// Pending browser sign-in: leading effects, then the cross-device paste offer and a poll wait.
fn browser_pending_response(
    state_id: String,
    mut effects: Vec<AuthFlowEffect>,
) -> AuthFlowResponse {
    effects.push(AuthFlowEffect::PasteInput {
        prompt_id: OPENAI_BROWSER_PROMPT_ID.to_owned(),
        message: format!(
            "Signing in from another computer? Approve there, then copy the address of the page it lands on (it starts with http://localhost:{OPENAI_CODEX_OAUTH_PORT}/auth/callback and will not load) and paste it here. Or retry with `bcode auth login openai --method device`."
        ),
    });
    effects.push(AuthFlowEffect::Wait {
        millis: OPENAI_BROWSER_WAIT_MILLIS,
    });
    AuthFlowResponse {
        schema_version: AUTH_FLOW_SCHEMA_VERSION,
        status: AuthFlowStatus::Pending,
        state: Some(state_id),
        effects,
        credentials: BTreeMap::new(),
        diagnostics: Vec::new(),
    }
}

fn open_oauth_listeners(port: u16) -> Result<Vec<TcpListener>, String> {
    let mut listeners = Vec::new();
    let mut errors = Vec::new();
    for address in ["127.0.0.1", "::1"] {
        match TcpListener::bind((address, port)) {
            Ok(listener) => {
                listener.set_nonblocking(true).map_err(|error| {
                    format!("failed to configure OAuth callback listener: {error}")
                })?;
                listeners.push(listener);
            }
            Err(error) => errors.push(format!("{address}: {error}")),
        }
    }
    if listeners.is_empty() {
        return Err(format!(
            "failed to bind OpenAI OAuth callback server on localhost:{port}: {}",
            errors.join("; ")
        ));
    }
    Ok(listeners)
}

fn poll_oauth_listeners(
    listeners: &[TcpListener],
    expected_state: &str,
) -> Result<Option<BTreeMap<String, String>>, String> {
    for listener in listeners {
        match listener.accept() {
            Ok((mut stream, _)) => {
                return handle_oauth_callback_stream(&mut stream, expected_state);
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(format!("OpenAI OAuth callback failed: {error}")),
        }
    }
    Ok(None)
}

fn handle_oauth_callback_stream(
    stream: &mut TcpStream,
    expected_state: &str,
) -> Result<Option<BTreeMap<String, String>>, String> {
    stream
        .set_nonblocking(false)
        .and_then(|()| stream.set_read_timeout(Some(Duration::from_secs(2))))
        .and_then(|()| stream.set_write_timeout(Some(Duration::from_secs(2))))
        .map_err(|error| format!("OpenAI OAuth callback setup failed: {error}"))?;
    let mut request = [0_u8; 8 * 1024];
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let mut size = 0;
    while !request[..size].contains(&b'\n') {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Err("OpenAI OAuth callback request timed out".into());
        }
        stream
            .set_read_timeout(Some(remaining))
            .map_err(|error| format!("OpenAI OAuth callback setup failed: {error}"))?;
        if size == request.len() {
            return Err("OpenAI OAuth callback request exceeds its bounded size".into());
        }
        let read = stream
            .read(&mut request[size..])
            .map_err(|error| format!("OpenAI OAuth callback read failed: {error}"))?;
        if read == 0 {
            return Err("OpenAI OAuth callback closed before its request line".into());
        }
        size += read;
    }
    let first_line = String::from_utf8_lossy(&request[..size])
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned();
    let result = parse_oauth_callback_values(&first_line, expected_state);
    let success = result.is_ok();
    let body = if success {
        "Bcode received OpenAI authorization. Return to Bcode to finish sign-in. You can close this tab."
    } else {
        "Bcode OpenAI login did not complete. Return to your terminal."
    };
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    stream
        .write_all(response.as_bytes())
        .map_err(|error| format!("OpenAI OAuth callback response failed: {error}"))?;
    result.map(Some)
}

fn parse_oauth_callback(input: &str, expected_state: &str) -> Result<String, String> {
    parse_oauth_callback_values(input, expected_state).map(|mut values| {
        // Present, or parsing would have failed.
        values.remove("code").unwrap_or_default()
    })
}

/// Every parameter of a successful callback for `expected_state`, which includes `code`.
fn parse_oauth_callback_values(
    input: &str,
    expected_state: &str,
) -> Result<BTreeMap<String, String>, String> {
    let candidate = if input.starts_with("GET ") || input.starts_with("POST ") {
        input
            .split_whitespace()
            .nth(1)
            .ok_or("OpenAI OAuth callback request was invalid")?
    } else {
        input.trim()
    };
    let path = if candidate.starts_with("/auth/callback") {
        candidate
    } else {
        let (_, without_scheme) = candidate
            .split_once("://")
            .ok_or("paste the full OpenAI localhost callback URL")?;
        let path_start = without_scheme
            .find('/')
            .ok_or("OpenAI OAuth callback URL has no path")?;
        &without_scheme[path_start..]
    };
    let query = path
        .split_once('?')
        .map(|(_, query)| query)
        .ok_or("OpenAI OAuth callback URL has no query")?;
    let values = query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(key, value)| (pct_decode(key), pct_decode(value)))
        .collect::<BTreeMap<_, _>>();
    if let Some(error) = values
        .get("error_description")
        .or_else(|| values.get("error"))
    {
        return Err(format!("OpenAI OAuth failed: {error}"));
    }
    let state = values
        .get("state")
        .ok_or("OpenAI OAuth callback has no state")?;
    if state != expected_state {
        return Err("OpenAI OAuth callback state did not match".to_owned());
    }
    if !values.contains_key("code") {
        return Err("OpenAI OAuth callback has no authorization code".to_owned());
    }
    Ok(values)
}

fn openai_codex_authorize_url(redirect_uri: &str, state: &str, challenge: &str) -> String {
    let params = [
        ("response_type", "code"),
        ("client_id", OPENAI_CODEX_CLIENT_ID),
        ("redirect_uri", redirect_uri),
        ("scope", OPENAI_CODEX_SCOPE),
        ("code_challenge", challenge),
        ("code_challenge_method", "S256"),
        ("id_token_add_organizations", "true"),
        ("codex_cli_simplified_flow", "true"),
        ("state", state),
        ("originator", "bcode"),
    ];
    let query = params
        .into_iter()
        .map(|(key, value)| format!("{}={}", pct_encode(key), pct_encode(value)))
        .collect::<Vec<_>>()
        .join("&");
    format!("{OPENAI_CODEX_AUTHORIZE_URL}?{query}")
}

fn pct_encode(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(char::from(byte));
            }
            _ => {
                use std::fmt::Write as _;
                let _ = write!(encoded, "%{byte:02X}");
            }
        }
    }
    encoded
}

fn pct_decode(value: &str) -> String {
    let mut decoded = Vec::new();
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) =
                (hex_digit(bytes[index + 1]), hex_digit(bytes[index + 2]))
        {
            decoded.push((high << 4) | low);
            index += 3;
        } else {
            decoded.push(if bytes[index] == b'+' {
                b' '
            } else {
                bytes[index]
            });
            index += 1;
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

const fn hex_digit(value: u8) -> Option<u8> {
    match value {
        b'0'..=b'9' => Some(value - b'0'),
        b'a'..=b'f' => Some(value - b'a' + 10),
        b'A'..=b'F' => Some(value - b'A' + 10),
        _ => None,
    }
}

fn random_urlsafe(bytes: usize) -> Result<String, String> {
    let mut random = vec![0_u8; bytes];
    OsRng
        .try_fill_bytes(&mut random)
        .map_err(|error| format!("secure random generation failed: {error}"))?;
    Ok(URL_SAFE_NO_PAD.encode(random))
}

fn auth_flow_failure(message: &str) -> AuthFlowResponse {
    AuthFlowResponse {
        schema_version: AUTH_FLOW_SCHEMA_VERSION,
        status: AuthFlowStatus::Failed,
        state: None,
        effects: Vec::new(),
        credentials: BTreeMap::new(),
        diagnostics: vec![AuthDiagnostic {
            code: "openai_auth_failed".to_owned(),
            severity: AuthDiagnosticSeverity::Error,
            message: sanitize_provider_diagnostic(message),
            remediation: Some("Retry `bcode auth login openai --method device`.".to_owned()),
        }],
    }
}

fn auth_flow_success(token: OpenAiAuthTokenResponse, _profile: &str) -> AuthFlowResponse {
    // Subscription enrollment must produce usable durable custody, not a transient access-only
    // login. Optional ID-token/account fields remain provider-owned; missing refresh authority
    // cannot be repaired by reusing another enrollment's credential record.
    if token.access_token.is_empty() || token.refresh_token.as_deref().is_none_or(str::is_empty) {
        return auth_flow_failure(
            "Subscription enrollment returned incomplete credentials; reconnect required",
        );
    }
    let expires_at =
        unix_timestamp_secs().saturating_add(token.expires_in.unwrap_or(3_600).saturating_sub(60));
    let account_id = token
        .id_token
        .as_deref()
        .and_then(chatgpt_account_id_from_access_token)
        .or_else(|| chatgpt_account_id_from_access_token(&token.access_token));
    let mut credentials = BTreeMap::from([
        ("access_token".to_owned(), token.access_token),
        ("expires_at".to_owned(), expires_at.to_string()),
        ("auth_mode".to_owned(), "chatgpt".to_owned()),
    ]);
    if let Some(refresh_token) = token.refresh_token {
        credentials.insert("refresh_token".to_owned(), refresh_token);
    }
    if let Some(id_token) = token.id_token {
        credentials.insert("id_token".to_owned(), id_token);
    }
    if let Some(account_id) = account_id {
        credentials.insert("account_id".to_owned(), account_id);
    }
    AuthFlowResponse {
        schema_version: AUTH_FLOW_SCHEMA_VERSION,
        status: AuthFlowStatus::Succeeded,
        state: None,
        effects: vec![AuthFlowEffect::Message {
            message: "OpenAI ChatGPT authentication completed.".to_owned(),
        }],
        credentials,
        diagnostics: Vec::new(),
    }
}

fn unix_timestamp_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

async fn start_openai_device_auth_at(
    endpoint: &str,
) -> Result<OpenAiDeviceUserCodeResponse, String> {
    let response = Client::new()
        .post(endpoint)
        .header("User-Agent", format!("bcode/{}", env!("CARGO_PKG_VERSION")))
        .json(&serde_json::json!({ "client_id": OPENAI_CODEX_CLIENT_ID }))
        .send()
        .await
        .map_err(|error| format!("OpenAI device authorization request failed: {error}"))?;
    decode_openai_auth_response(response, "device authorization").await
}

async fn poll_openai_device_auth_at(
    endpoint: &str,
    device_auth_id: &str,
    user_code: &str,
) -> Result<Option<OpenAiDeviceTokenResponse>, String> {
    let response = Client::new()
        .post(endpoint)
        .header("User-Agent", format!("bcode/{}", env!("CARGO_PKG_VERSION")))
        .json(&serde_json::json!({
            "device_auth_id": device_auth_id,
            "user_code": user_code,
        }))
        .send()
        .await
        .map_err(|error| format!("OpenAI device authorization polling failed: {error}"))?;
    if matches!(response.status().as_u16(), 403 | 404) {
        return Ok(None);
    }
    decode_openai_auth_response(response, "device authorization polling")
        .await
        .map(Some)
}

async fn exchange_openai_code_at(
    endpoint: &str,
    redirect_uri: &str,
    verifier: &str,
    code: &str,
) -> Result<OpenAiAuthTokenResponse, String> {
    let response = Client::new()
        .post(endpoint)
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", OPENAI_CODEX_CLIENT_ID),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("code_verifier", verifier),
        ])
        .send()
        .await
        .map_err(|error| format!("OpenAI OAuth token exchange failed: {error}"))?;
    decode_openai_auth_response(response, "OAuth token exchange").await
}

async fn decode_openai_auth_response<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
    operation: &str,
) -> Result<T, String> {
    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|error| format!("OpenAI {operation} response failed: {error}"))?;
    if !status.is_success() {
        return Err(format!("OpenAI {operation} failed with HTTP {status}"));
    }
    serde_json::from_str(&body)
        .map_err(|error| format!("OpenAI {operation} response was invalid: {error}"))
}

fn openai_request_projection(
    settings: &Settings,
    request: &ModelTurnRequest,
    serialized_body_bytes: u64,
    item_count: usize,
) -> ProviderRequestProjection {
    let serialized_body_bytes = Some(serialized_body_bytes);
    match settings.dialect {
        OpenAiCompatibleDialect::ChatCompletions => ProviderRequestProjection {
            context_representation: None,
            provider: Some("bcode.openai-compatible".to_string()),
            serialized_body_bytes,
            api_shape: Some("chat_completions".to_string()),
            message_count: u64::try_from(item_count).ok(),
            original_message_count: u64::try_from(request.messages.len()).ok(),
            sent_message_count: u64::try_from(request.messages.len()).ok(),
            omitted_message_count: Some(0),
            cache_point_count: u64::try_from(prompt_cache_point_count(request)).ok(),
            emitted_cache_point_count: Some(0),
            dropped_cache_point_count: u64::try_from(prompt_cache_point_count(request)).ok(),
            detail: Some("explicit cache points are not supported by this API shape".to_string()),
            ..ProviderRequestProjection::default()
        },
        dialect => {
            let previous_response_id = responses_previous_response_id(settings, request);
            let project_reused_history =
                dialect.projects_reused_history() && previous_response_id.is_some();
            let had_provider_reasoning_state = has_provider_reasoning_state(dialect, request);
            let sent = responses_projected_message_count(request, project_reused_history);
            ProviderRequestProjection {
                context_representation: None,
                provider: Some("bcode.openai-compatible".to_string()),
                serialized_body_bytes,
                api_shape: Some("responses".to_string()),
                input_item_count: u64::try_from(item_count).ok(),
                original_message_count: u64::try_from(request.messages.len()).ok(),
                sent_message_count: u64::try_from(sent).ok(),
                omitted_message_count: u64::try_from(request.messages.len().saturating_sub(sent))
                    .ok(),
                cache_point_count: u64::try_from(prompt_cache_point_count(request)).ok(),
                emitted_cache_point_count: Some(0),
                dropped_cache_point_count: u64::try_from(prompt_cache_point_count(request)).ok(),
                used_previous_response_id: previous_response_id.is_some(),
                detail: Some(format!(
                    "explicit cache points are not supported by this API shape; prompt_cache_key={}; reasoning_context={}; provider_reasoning_state={}",
                    dialect.uses_codex_request_shape() && request.prompt_cache.mode.is_enabled(),
                    dialect.uses_codex_request_shape(),
                    had_provider_reasoning_state
                )),
                ..ProviderRequestProjection::default()
            }
        }
    }
}

/// Serialize once: these exact bytes are used for both observation and HTTP transmission.
fn encode_request_body(value: &impl Serialize) -> Result<Vec<u8>, ProviderError> {
    serde_json::to_vec(value).map_err(|_| {
        provider_error(
            "request_encoding_failed",
            ProviderErrorCategory::InvalidRequest,
            "provider request could not be encoded as JSON",
        )
    })
}

fn responses_projected_message_count(
    request: &ModelTurnRequest,
    project_reused_history: bool,
) -> usize {
    let start = project_reused_history
        .then(|| {
            request
                .conversation_reuse
                .previous_provider_response_id
                .as_ref()
                .and_then(|_| new_messages_start(request))
        })
        .flatten()
        .unwrap_or_default();
    request
        .messages
        .len()
        .saturating_sub(start.min(request.messages.len()))
}

/// The first message index the provider's previous response does not cover, when known.
fn new_messages_start(request: &ModelTurnRequest) -> Option<usize> {
    request
        .conversation_reuse
        .new_messages_start_index
        .and_then(|start| usize::try_from(start).ok())
}

fn prompt_cache_point_count(request: &ModelTurnRequest) -> usize {
    request
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter(|block| matches!(block, ContentBlock::CachePoint { .. }))
        .count()
}

impl OpenAiCompatibleProviderPlugin {
    async fn openai_browser_auth_flow(
        state: Arc<Mutex<OpenAiCompatibleProviderState>>,
        request: AuthFlowRequest,
    ) -> Result<AuthFlowResponse, String> {
        match request.operation {
            AuthFlowOperation::Begin => Self::begin_openai_browser_auth(&state, request.profile),
            AuthFlowOperation::Continue => {
                let state_id = request.state.ok_or("missing browser flow state")?;
                match Self::continue_openai_browser_auth(
                    Arc::clone(&state),
                    state_id.clone(),
                    request.input,
                    OPENAI_CODEX_TOKEN_URL.to_owned(),
                )
                .await
                {
                    Ok(response) => Ok(response),
                    Err(error) => {
                        Self::remove_auth_flow(&state, &state_id)?;
                        Err(error)
                    }
                }
            }
            AuthFlowOperation::Cancel => {
                let state_id = request.state.ok_or("missing browser flow state")?;
                Self::remove_auth_flow(&state, &state_id)?;
                Ok(cancelled_auth_flow_response())
            }
        }
    }

    fn begin_openai_browser_auth(
        state: &Arc<Mutex<OpenAiCompatibleProviderState>>,
        profile: String,
    ) -> Result<AuthFlowResponse, String> {
        // The pasted callback still completes sign-in when the local port is unavailable,
        // so a busy port degrades to paste-only rather than failing.
        let (listeners, listener_notice) = open_oauth_listeners(OPENAI_CODEX_OAUTH_PORT)
            .map_or_else(
                |_| {
                    (
                        Vec::new(),
                        Some(AuthFlowEffect::Message {
                            message: format!(
                                "Port {OPENAI_CODEX_OAUTH_PORT} is busy, so this computer cannot receive the browser redirect itself. Paste the redirected address below to finish."
                            ),
                        }),
                    )
                },
                |listeners| (listeners, None),
            );
        let redirect_uri = format!("http://localhost:{OPENAI_CODEX_OAUTH_PORT}/auth/callback");
        let oauth_state = random_urlsafe(32)?;
        let verifier = random_urlsafe(32)?;
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let authorize_url = openai_codex_authorize_url(&redirect_uri, &oauth_state, &challenge);
        let state_id = random_urlsafe(24)?;
        state
            .lock()
            .map_err(|_| "OpenAI auth state is unavailable".to_owned())?
            .auth_flows
            .insert(
                state_id.clone(),
                OpenAiAuthFlowState::Browser {
                    profile,
                    oauth_state,
                    verifier,
                    redirect_uri,
                    listeners,
                    polls: 0,
                },
            );
        let mut effects = vec![AuthFlowEffect::OpenBrowser { url: authorize_url }];
        effects.extend(listener_notice);
        Ok(browser_pending_response(state_id, effects))
    }

    async fn continue_openai_browser_auth(
        state: Arc<Mutex<OpenAiCompatibleProviderState>>,
        state_id: String,
        input: Option<bcode_provider_auth_models::AuthFlowInput>,
        token_endpoint: String,
    ) -> Result<AuthFlowResponse, String> {
        let completion = {
            let mut auth_state = state
                .lock()
                .map_err(|_| "OpenAI auth state is unavailable".to_owned())?;
            let Some(OpenAiAuthFlowState::Browser {
                profile,
                oauth_state,
                verifier,
                redirect_uri,
                listeners,
                polls,
                ..
            }) = auth_state.auth_flows.get_mut(&state_id)
            else {
                return Err("OpenAI browser flow state is missing or expired".to_owned());
            };
            *polls = polls.saturating_add(1);
            if *polls > OPENAI_BROWSER_MAX_POLLS {
                return Err("OpenAI browser authorization timed out".to_owned());
            }
            let manual = input
                .as_ref()
                .filter(|input| input.prompt_id == OPENAI_BROWSER_PROMPT_ID)
                .map(|input| input.value.trim())
                .filter(|value| !value.is_empty());
            // A mistaken paste must not end a sign-in that can still complete; report it and
            // keep waiting. Parse errors describe the problem without echoing the input.
            let (pasted, rejected_paste) =
                match manual.map(|value| parse_oauth_callback(value, oauth_state)) {
                    Some(Ok(code)) => (Some(code), None),
                    Some(Err(error)) => (None, Some(error)),
                    None => (None, None),
                };
            let code = match pasted {
                Some(code) => Some(code),
                None => poll_oauth_listeners(listeners, oauth_state)?
                    .and_then(|mut values| values.remove("code")),
            };
            let result = code.map(|code| {
                (
                    code,
                    verifier.clone(),
                    redirect_uri.clone(),
                    profile.clone(),
                )
            });
            drop(auth_state);
            if result.is_none()
                && let Some(error) = rejected_paste
            {
                return Ok(browser_pending_response(
                    state_id,
                    vec![AuthFlowEffect::Message {
                        message: format!(
                            "That address did not complete sign-in ({error}). Paste the full address from the browser's address bar after approving."
                        ),
                    }],
                ));
            }
            result
        };
        if let Some((code, verifier, redirect_uri, profile)) = completion {
            let token =
                exchange_openai_code_at(&token_endpoint, &redirect_uri, &verifier, &code).await?;
            Self::remove_auth_flow(&state, &state_id)?;
            return Ok(auth_flow_success(token, &profile));
        }
        Ok(browser_pending_response(state_id, Vec::new()))
    }

    async fn openai_device_auth_flow(
        state: Arc<Mutex<OpenAiCompatibleProviderState>>,
        request: AuthFlowRequest,
    ) -> Result<AuthFlowResponse, String> {
        match request.operation {
            AuthFlowOperation::Begin => {
                Self::begin_openai_device_auth_at(
                    Arc::clone(&state),
                    request.profile,
                    OPENAI_CODEX_DEVICE_USER_CODE_URL.to_owned(),
                )
                .await
            }
            AuthFlowOperation::Continue => {
                let state_id = request.state.clone().ok_or("missing device flow state")?;
                match Self::continue_openai_device_auth_at(
                    Arc::clone(&state),
                    state_id.clone(),
                    OPENAI_CODEX_DEVICE_TOKEN_URL.to_owned(),
                    OPENAI_CODEX_TOKEN_URL.to_owned(),
                )
                .await
                {
                    Ok(response) => Ok(response),
                    Err(error) => {
                        Self::remove_auth_flow(&state, &state_id)?;
                        Err(error)
                    }
                }
            }
            AuthFlowOperation::Cancel => {
                let state_id = request
                    .state
                    .as_deref()
                    .ok_or("missing device flow state")?;
                state
                    .lock()
                    .map_err(|_| "OpenAI auth state is unavailable".to_owned())?
                    .auth_flows
                    .remove(state_id);
                Ok(AuthFlowResponse {
                    schema_version: AUTH_FLOW_SCHEMA_VERSION,
                    status: AuthFlowStatus::Cancelled,
                    state: None,
                    effects: Vec::new(),
                    credentials: BTreeMap::new(),
                    diagnostics: Vec::new(),
                })
            }
        }
    }

    async fn begin_openai_device_auth_at(
        state: Arc<Mutex<OpenAiCompatibleProviderState>>,
        profile: String,
        endpoint: String,
    ) -> Result<AuthFlowResponse, String> {
        let device = start_openai_device_auth_at(&endpoint).await?;
        let interval_millis = device
            .interval
            .parse::<u64>()
            .unwrap_or(5)
            .max(1)
            .saturating_add(3)
            .saturating_mul(1_000)
            .min(bcode_provider_auth_models::MAX_AUTH_WAIT_MILLIS);
        let state_id = random_urlsafe(24)?;
        state
            .lock()
            .map_err(|_| "OpenAI auth state is unavailable".to_owned())?
            .auth_flows
            .insert(
                state_id.clone(),
                OpenAiAuthFlowState::Device {
                    profile,
                    device_auth_id: device.device_auth_id,
                    user_code: device.user_code.clone(),
                    interval_millis,
                    polls: 0,
                },
            );
        Ok(AuthFlowResponse {
            schema_version: AUTH_FLOW_SCHEMA_VERSION,
            status: AuthFlowStatus::Pending,
            state: Some(state_id),
            effects: vec![
                AuthFlowEffect::DisplayDeviceCode {
                    verification_url: OPENAI_CODEX_DEVICE_VERIFICATION_URL.to_owned(),
                    user_code: device.user_code,
                    expires_in_seconds: None,
                },
                AuthFlowEffect::Wait {
                    millis: interval_millis,
                },
            ],
            credentials: BTreeMap::new(),
            diagnostics: Vec::new(),
        })
    }

    async fn continue_openai_device_auth_at(
        state: Arc<Mutex<OpenAiCompatibleProviderState>>,
        state_id: String,
        poll_endpoint: String,
        token_endpoint: String,
    ) -> Result<AuthFlowResponse, String> {
        let (profile, device_auth_id, user_code, interval_millis, polls) = {
            let mut auth_state = state
                .lock()
                .map_err(|_| "OpenAI auth state is unavailable".to_owned())?;
            let Some(OpenAiAuthFlowState::Device {
                profile,
                device_auth_id,
                user_code,
                interval_millis,
                polls,
            }) = auth_state.auth_flows.get_mut(&state_id)
            else {
                return Err("OpenAI device flow state is missing or expired".to_owned());
            };
            *polls = polls.saturating_add(1);
            let result = (
                profile.clone(),
                device_auth_id.clone(),
                user_code.clone(),
                *interval_millis,
                *polls,
            );
            drop(auth_state);
            result
        };
        if polls > OPENAI_AUTH_MAX_POLLS {
            Self::remove_auth_flow(&state, &state_id)?;
            return Err("OpenAI device authorization timed out".to_owned());
        }
        match poll_openai_device_auth_at(&poll_endpoint, &device_auth_id, &user_code).await? {
            Some(code) => {
                let token = exchange_openai_code_at(
                    &token_endpoint,
                    OPENAI_CODEX_DEVICE_REDIRECT_URI,
                    &code.code_verifier,
                    &code.authorization_code,
                )
                .await?;
                Self::remove_auth_flow(&state, &state_id)?;
                Ok(auth_flow_success(token, &profile))
            }
            None => Ok(AuthFlowResponse {
                schema_version: AUTH_FLOW_SCHEMA_VERSION,
                status: AuthFlowStatus::Pending,
                state: Some(state_id.clone()),
                effects: vec![AuthFlowEffect::Wait {
                    millis: interval_millis,
                }],
                credentials: BTreeMap::new(),
                diagnostics: Vec::new(),
            }),
        }
    }

    fn remove_auth_flow(
        state: &Arc<Mutex<OpenAiCompatibleProviderState>>,
        state_id: &str,
    ) -> Result<(), String> {
        state
            .lock()
            .map_err(|_| "OpenAI auth state is unavailable".to_owned())?
            .auth_flows
            .remove(state_id);
        Ok(())
    }

    fn state(&self) -> author::Result<MutexGuard<'_, OpenAiCompatibleProviderState>> {
        self.state
            .lock()
            .map_err(|_| author::Error::failed("provider state is unavailable"))
    }

    /// Cancel every turn, await the runtime's workers and forget the turns and auth flows.
    async fn release(&self) -> author::Result<()> {
        for turn in self.state()?.turns.values() {
            turn.cancel();
        }
        self.runtime
            .release(Duration::from_secs(5))
            .await
            .map_err(|error| author::Error::failed(error.to_string()))?;
        let mut state = self.state()?;
        for turn in state.turns.values() {
            turn.cancel();
        }
        state.turns.clear();
        state.auth_flows.clear();
        drop(state);
        self.app_sign_ins
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        Ok(())
    }

    /// Run one provider operation on this instance's runtime.
    async fn execute<T: Send + 'static>(
        &self,
        operation: impl Future<Output = Result<T, ProviderError>> + Send + 'static,
    ) -> author::Result<T> {
        let runtime = self.runtime.get().map_err(|error| runtime_error(&error))?;
        runtime
            .execute(operation)
            .await
            .map_err(|error| runtime_error(&error))?
            .map_err(|error| author::Error::service(error.code, error.message))
    }

    /// Run one history retrieval on this instance's runtime.
    async fn history<T: Send + 'static>(
        &self,
        retrieval: impl Future<Output = author::Result<T>> + Send + 'static,
    ) -> author::Result<T> {
        let runtime = self.runtime.get().map_err(|_| {
            author::Error::service("history_runtime_unavailable", "history runtime unavailable")
        })?;
        runtime.execute(retrieval).await.map_err(|_| {
            author::Error::service("history_runtime_failed", "history runtime failed")
        })?
    }

    /// Refresh `settings`' expired credentials in the custody of `host`.
    ///
    /// The exchange runs to its end even if this call is abandoned: once the provider rotated
    /// a credential, the host must store it.
    async fn refresh_credentials(
        &self,
        runtime: &ProviderRuntime,
        host: InvocationHostPort,
        settings: Settings,
        request: &ModelTurnRequest,
        cancellation: ServiceCancellation,
    ) -> Result<Result<refresh::Refreshed, ProviderError>, ProviderRuntimeError> {
        let provider_context = request.provider_context.clone();
        let backoff = Arc::clone(&self.refresh_backoff);
        runtime
            .try_spawn(async move {
                refresh::refresh(
                    settings,
                    &provider_context,
                    &cancellation,
                    &backoff,
                    &host,
                    |mut settings, gate| async move {
                        let rotated = refresh_chatgpt_auth_if_needed_at(
                            &mut settings,
                            &codex_token_url(),
                            gate,
                        )
                        .await?;
                        Ok((settings, rotated))
                    },
                )
                .await
            })?
            .await
    }

    /// Serve one complete turn over a push event stream.
    ///
    /// Prepares credentials, starts the provider request, then forwards produced events to the
    /// host until the turn finishes. Turn state is released as this call unwinds.
    async fn serve_turn(
        &self,
        host: InvocationHostPort,
        request: &ModelTurnRequest,
        events: &TurnEvents,
        cancellation: &ServiceCancellation,
    ) -> author::Result<RunTurnResponse> {
        let mut request = match prepare_session_request(request) {
            Ok(request) => request,
            Err(error) => return Err(startup_error(events, error).await),
        };
        let mut settings = settings_for_context(&request.provider_context);
        if !host.is_available()
            && let Err(error) = Self::validate_chatgpt_refresh(&settings)
        {
            return Err(startup_error(events, error).await);
        }
        let runtime = self.runtime.get().map_err(|error| runtime_error(&error))?;
        let refreshed = self
            .refresh_credentials(
                runtime,
                host,
                settings.clone(),
                &request,
                cancellation.clone(),
            )
            .await
            .map_err(|error| runtime_error(&error))?;
        match refreshed {
            Ok((refreshed_settings, Some(credentials))) => {
                settings = refreshed_settings;
                apply_settings_auth_to_context(&settings, &mut request.provider_context);
                if let Some(auth) = request.provider_context.auth.as_mut() {
                    for (id, value) in credentials {
                        if let Some(value) = value {
                            auth.credentials.insert(
                                id,
                                bcode_model::ProviderAuthCredential {
                                    value,
                                    source: None,
                                },
                            );
                        } else {
                            auth.credentials.remove(&id);
                        }
                    }
                }
            }
            Ok((_, None)) => {}
            Err(error) => return Err(startup_error(events, error).await),
        }
        if cancellation.is_cancelled() {
            return Err(author::Error::service(
                "token_refresh_cancelled",
                "turn startup was cancelled",
            ));
        }
        let (turn_key, turn) = {
            let mut state = self.state()?;
            state.next_turn += 1;
            let turn_key = state.next_turn;
            let turn = TurnState {
                routing: state.routing.clone(),
                ..TurnState::default()
            };
            turn.push(ProviderTurnEvent::TurnStarted);
            state.turns.insert(turn_key, turn.clone());
            drop(state);
            (turn_key, turn)
        };
        let cleanup = PushTurnCleanup {
            state: &self.state,
            id: turn_key,
            turn: turn.clone(),
        };
        start_chat_completion(runtime, request, &turn);
        // The worker records its events as it produces them.
        let outcome = forward_turn(&turn.queue, cancellation, events, |_| {}).await;
        drop(cleanup);
        Ok(outcome)
    }
}

#[derive(Debug, Clone)]
struct Settings {
    auth: AuthSettings,
    auth_diagnostics: AuthDiagnostics,
    dialect: OpenAiCompatibleDialect,
    /// How `dialect` was chosen; recorded so a dialect-gated rejection can explain itself.
    dialect_source: DialectSource,
    base_url: String,
    default_model: Option<String>,
    fallback_model: String,
    model_ids: Vec<String>,
    model_ids_are_explicit: bool,
    catalog_provider_id: Option<String>,
    request_timeout: Option<Duration>,
    /// When true, live model discovery is disabled even for discoverable providers.
    /// Sourced from declarative provider config via context.settings.
    live_discovery_disabled: bool,
    /// How reasoning goes back to a Chat Completions server.
    reasoning_replay: ReasoningReplay,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenAiCompatibleDialect {
    ChatCompletions,
    ResponsesApi,
    ChatGptCodex,
}

/// Why a request resolved to its dialect. Diagnostic only; never affects request shaping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DialectSource {
    /// ChatGPT/Codex subscription auth forces the Codex dialect.
    ChatGptAuth,
    /// A configured xAI model id forces the Responses API, except on the `OpenCode` Go endpoint.
    XaiModel,
    /// Explicit `dialect` / `openai.dialect` provider setting.
    ProviderSetting,
    /// Explicit `BCODE_OPENAI_DIALECT` / `OPENAI_DIALECT` environment variable.
    Environment,
    /// A dialect value was configured but did not parse; the default applied.
    UnrecognizedSetting,
    /// Nothing selected a dialect; the plugin default applied.
    Default,
}

impl DialectSource {
    const fn as_str(self) -> &'static str {
        match self {
            Self::ChatGptAuth => "chatgpt_auth",
            Self::XaiModel => "xai_model",
            Self::ProviderSetting => "provider_setting",
            Self::Environment => "environment",
            Self::UnrecognizedSetting => "unrecognized_setting_default",
            Self::Default => "default",
        }
    }
}

impl OpenAiCompatibleDialect {
    const fn supports_provider_state_reuse(self) -> bool {
        matches!(self, Self::ChatGptCodex)
    }

    const fn supports_native_conversation_reuse(self) -> bool {
        matches!(self, Self::ResponsesApi) || self.supports_provider_state_reuse()
    }

    const fn supports_previous_response_id(self) -> bool {
        matches!(self, Self::ResponsesApi)
    }

    const fn projects_reused_history(self) -> bool {
        self.supports_previous_response_id()
    }

    const fn supports_parallel_tool_policy(self) -> bool {
        matches!(
            self,
            Self::ChatCompletions | Self::ResponsesApi | Self::ChatGptCodex
        )
    }

    const fn uses_codex_request_shape(self) -> bool {
        matches!(self, Self::ChatGptCodex)
    }

    const fn allows_missing_stream_content_type(self) -> bool {
        matches!(self, Self::ChatGptCodex)
    }

    /// Resolve this dialect into the neutral Responses request-shape description.
    ///
    /// Each field mirrors the behavior this dialect previously expressed inline, so the shared
    /// wire-format crate never needs to know which dialect produced the request.
    const fn responses_request_capabilities(self) -> ResponsesRequestCapabilities {
        let codex = self.uses_codex_request_shape();
        ResponsesRequestCapabilities {
            supports_previous_response_id: self.supports_previous_response_id(),
            accepts_instructions_with_previous_response_id: self.supports_previous_response_id(),
            supports_parallel_tool_calls: self.supports_parallel_tool_policy(),
            // Codex partitions the prompt cache by session id; other deployments do not send a key.
            supports_prompt_cache_key: codex,
            // Codex rejects an explicit output ceiling.
            supports_max_output_tokens: !codex,
            supports_text_verbosity: codex,
            supports_reasoning_context: codex,
            // Codex omits `strict` on tool definitions; other deployments send `strict: false`.
            requires_explicit_tool_strictness: !codex,
            replays_provider_reasoning_items: codex,
            projects_reused_history: self.projects_reused_history(),
        }
    }

    const fn metadata_value(self) -> &'static str {
        match self {
            Self::ChatCompletions => "chat_completions",
            Self::ResponsesApi => "responses_api",
            Self::ChatGptCodex => "chatgpt_codex",
        }
    }
}

/// The request shape the endpoint of `settings` accepts.
fn responses_request_capabilities(settings: &Settings) -> ResponsesRequestCapabilities {
    let mut capabilities = settings.dialect.responses_request_capabilities();
    // xAI speaks the public dialect but refuses `instructions` next to `previous_response_id`.
    // The endpoint decides, whatever catalog its models are looked up in.
    if discovery::is_xai_provider(Some(&settings.base_url), None)
        || catalog_provider_id(settings) == Some("xai")
    {
        capabilities.accepts_instructions_with_previous_response_id = false;
    }
    capabilities
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReasoningRequestShape {
    supports_reasoning_object: bool,
    include_state: &'static [&'static str],
    include_summary: &'static [&'static str],
    /// Summary mode requested when the turn carries no explicit or catalog summary.
    ///
    /// Without a `reasoning.summary` request the Responses API returns only opaque reasoning
    /// state, so a dialect that always reasons supplies a default instead of silently dropping
    /// readable reasoning for models whose catalog metadata omits summary support.
    default_summary: Option<&'static str>,
}

impl OpenAiCompatibleDialect {
    const fn reasoning_request_shape(self) -> ReasoningRequestShape {
        match self {
            Self::ChatCompletions => ReasoningRequestShape {
                supports_reasoning_object: false,
                include_state: &[],
                include_summary: &[],
                default_summary: None,
            },
            Self::ResponsesApi => ReasoningRequestShape {
                supports_reasoning_object: true,
                include_state: &[],
                include_summary: &["reasoning.summary"],
                default_summary: None,
            },
            Self::ChatGptCodex => ReasoningRequestShape {
                supports_reasoning_object: true,
                include_state: &["reasoning.encrypted_content"],
                include_summary: &[],
                default_summary: Some("auto"),
            },
        }
    }
}

const fn default_reasoning_request_shape() -> ReasoningRequestShape {
    OpenAiCompatibleDialect::ChatGptCodex.reasoning_request_shape()
}

#[derive(Debug, Clone)]
struct AuthDiagnostics {
    source: String,
    mode: String,
    detail: String,
}

#[derive(Clone)]
enum AuthSettings {
    Missing,
    ApiKey(String),
    ChatGpt {
        access_token: String,
        refresh_token: Option<String>,
        expires_at: Option<u64>,
        account_id: Option<String>,
        profile: Option<String>,
    },
}

impl AuthSettings {
    fn active_secrets(&self) -> Vec<&str> {
        let mut secrets = Vec::new();
        match self {
            Self::Missing => {}
            Self::ApiKey(key) => {
                if !key.trim().is_empty() {
                    secrets.push(key.as_str());
                }
            }
            Self::ChatGpt {
                access_token,
                refresh_token,
                ..
            } => {
                if !access_token.trim().is_empty() {
                    secrets.push(access_token.as_str());
                }
                if let Some(refresh) = refresh_token.as_deref()
                    && !refresh.trim().is_empty()
                {
                    secrets.push(refresh);
                }
            }
        }
        secrets
    }
}

/// Names the kind of sign-in only; the rest is secret or personal.
impl std::fmt::Debug for AuthSettings {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Missing => "Missing",
            Self::ApiKey(_) => "ApiKey([REDACTED])",
            Self::ChatGpt { .. } => "ChatGpt([REDACTED])",
        })
    }
}

impl AuthSettings {
    const fn is_configured(&self) -> bool {
        !matches!(self, Self::Missing)
    }

    fn token(&self) -> Option<&str> {
        match self {
            Self::Missing => None,
            Self::ApiKey(token)
            | Self::ChatGpt {
                access_token: token,
                ..
            } => Some(token),
        }
    }
}

fn auth_trace_metadata(settings: &Settings, context: &ProviderRequestContext) -> String {
    let auth = context.auth.as_ref();
    serde_json::json!({
        "auth_source": settings.auth_diagnostics.source,
        "auth_mode": settings.auth_diagnostics.mode,
        "auth_detail": settings.auth_diagnostics.detail,
        "auth_configured": settings.auth.is_configured(),
        "auth_credential_fingerprint": auth_credential_fingerprint(&settings.auth),
        "context_auth_profile": auth.and_then(|auth| auth.profile.as_deref()),
        "context_auth_backend": auth.and_then(|auth| auth.backend.as_deref()),
        "context_auth_scheme": auth.and_then(|auth| auth.scheme.as_deref()),
        "context_auth_provider": auth.and_then(|auth| auth.attributes.get("provider").map(String::as_str)),
        "context_auth_credential_sources": context_auth_credential_sources(auth),
        "base_url": settings.base_url,
        "dialect": settings.dialect.metadata_value(),
        "dialect_source": settings.dialect_source.as_str(),
    })
    .to_string()
}

fn context_auth_credential_sources(auth: Option<&bcode_model::ProviderAuthContext>) -> Vec<String> {
    auth.map_or_else(Vec::new, |auth| {
        auth.credentials
            .iter()
            .map(|(name, credential)| {
                credential
                    .source
                    .as_ref()
                    .map_or_else(|| name.clone(), |source| format!("{name}:{source}"))
            })
            .collect()
    })
}

fn auth_credential_fingerprint(auth: &AuthSettings) -> Option<String> {
    let secret = match auth {
        AuthSettings::ApiKey(api_key) => api_key.as_str(),
        AuthSettings::ChatGpt { access_token, .. } => access_token.as_str(),
        AuthSettings::Missing => return None,
    };
    Some(sha256_prefix(secret.as_bytes(), 12))
}

fn sha256_prefix(bytes: &[u8], len: usize) -> String {
    let hash = Sha256::digest(bytes);
    let mut encoded = String::with_capacity(hash.len() * 2);
    for byte in hash {
        use std::fmt::Write as _;
        write!(encoded, "{byte:02x}").expect("writing to string should not fail");
    }
    encoded.chars().take(len).collect()
}

#[derive(Debug, Serialize)]
struct ChatCompletionRequest {
    #[serde(skip)]
    context_representation: Option<bcode_model::RequestContextRepresentation>,
    model: String,
    messages: Vec<ChatMessage>,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<ChatStreamOptions>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<ChatTool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parallel_tool_calls: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_format: Option<ChatResponseFormat>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<f32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    stop: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<String>,
}

#[derive(Debug, Serialize)]
struct ChatResponseFormat {
    r#type: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    json_schema: Option<ChatResponseJsonSchema>,
}

#[derive(Debug, Serialize)]
struct ChatResponseJsonSchema {
    name: String,
    schema: serde_json::Value,
    strict: bool,
}

#[derive(Debug, Serialize)]
struct ChatStreamOptions {
    include_usage: bool,
}

#[derive(Debug, Serialize)]
struct ChatTool {
    r#type: &'static str,
    function: ChatToolFunction,
}

#[derive(Debug, Serialize)]
struct ChatToolFunction {
    name: String,
    description: String,
    parameters: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    strict: Option<bool>,
}

#[derive(Debug, Serialize)]
struct ChatMessage {
    role: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<ChatMessageContent>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    tool_calls: Vec<ChatMessageToolCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
    /// Reasoning of an assistant message, in the form of vLLM and `OpenRouter`.
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<String>,
    /// Reasoning of an assistant message, in the form of `DeepSeek` and most others.
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_content: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum ChatMessageContent {
    Text(String),
    Parts(Vec<ChatMessageContentPart>),
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ChatMessageContentPart {
    Text { text: String },
    ImageUrl { image_url: ChatImageUrl },
}

#[derive(Debug, Serialize)]
struct ChatImageUrl {
    url: String,
}

#[derive(Debug, Serialize)]
struct ChatMessageToolCall {
    id: String,
    r#type: &'static str,
    function: ChatMessageToolCallFunction,
}

#[derive(Debug, Serialize)]
struct ChatMessageToolCallFunction {
    name: String,
    arguments: String,
}

// Compatible servers leave out fields, or send `null`, where OpenAI always sends a value.
#[derive(Debug, Deserialize)]
struct ChatCompletionChunk {
    #[serde(default)]
    choices: Option<Vec<ChatChunkChoice>>,
}

#[derive(Debug, Deserialize)]
struct ChatChunkChoice {
    #[serde(default)]
    delta: Option<ChatChunkDelta>,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ChatChunkDelta {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    refusal: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<ChatDeltaToolCall>>,
    #[serde(default, deserialize_with = "text_or_none")]
    reasoning_content: Option<String>,
    #[serde(default, deserialize_with = "text_or_none")]
    reasoning: Option<String>,
    /// Structured form of `OpenRouter`, usually beside `reasoning` with the same text.
    #[serde(default)]
    reasoning_details: serde_json::Value,
}

impl ChatChunkDelta {
    /// The readable reasoning of this delta. Servers that fill several fields repeat the text.
    fn take_reasoning(&mut self) -> Option<String> {
        [self.reasoning_content.take(), self.reasoning.take()]
            .into_iter()
            .flatten()
            .find(|text| !text.is_empty())
            .or_else(|| {
                let text = self
                    .reasoning_details
                    .as_array()?
                    .iter()
                    .filter_map(|detail| detail.get("text").or_else(|| detail.get("summary")))
                    .filter_map(serde_json::Value::as_str)
                    .collect::<String>();
                (!text.is_empty()).then_some(text)
            })
    }
}

/// The text of a field that has no common definition; any other form counts as absent.
fn text_or_none<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    Ok(match serde_json::Value::deserialize(deserializer)? {
        serde_json::Value::String(text) => Some(text),
        _ => None,
    })
}

#[derive(Debug, Deserialize)]
struct ChatDeltaToolCall {
    #[serde(default)]
    index: Option<u32>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    function: Option<ChatDeltaToolCallFunction>,
}

#[derive(Debug, Deserialize)]
struct ChatDeltaToolCallFunction {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ModelsResponseBody {
    data: Vec<ModelResponseItem>,
}

#[derive(Debug, Deserialize)]
struct ModelResponseItem {
    id: String,
    #[serde(default)]
    created: Option<i64>,
    #[serde(flatten)]
    metadata: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug)]
struct ParsedHttpError {
    message: String,
    code: Option<String>,
    error_type: Option<String>,
}

/// Adapter letting the shared Responses decoder report events into the provider turn runtime.
///
/// Output-position allocation and cancellation stay in the runtime crate; this newtype exposes
/// only event emission to the wire-format layer.
#[derive(Debug, Clone, Copy)]
struct TurnEventSink<'a>(&'a TurnState);

impl ResponsesEventSink for TurnEventSink<'_> {
    fn push(&self, event: ProviderTurnEvent) {
        self.0.push(event);
    }
}

fn push_runtime_error(turn: &TurnState, error: &str) {
    turn.push(ProviderTurnEvent::Error {
        error: provider_error(
            "runtime_unavailable",
            ProviderErrorCategory::ProviderInternal,
            error.to_string(),
        ),
    });
    turn.push(ProviderTurnEvent::TurnFinished {
        stop_reason: StopReason::Error,
    });
}

/// Report a turn startup failure as a typed error event and a service error.
async fn startup_error(events: &TurnEvents, error: ProviderError) -> author::Error {
    let failure = author::Error::service(error.code.clone(), error.message.clone());
    // The stream may already have ended; the service error reports the failure either way.
    let _ended = events.emit(ProviderTurnEvent::Error { error }).await;
    failure
}

async fn native_web_search_inner(
    request: NativeWebSearchRequest,
) -> Result<NativeWebSearchResponse, ProviderError> {
    let settings = settings_for_context(&request.provider_context);
    OpenAiCompatibleProviderPlugin::validate_chatgpt_refresh(&settings)?;
    let AuthSettings::ApiKey(api_key) = &settings.auth else {
        return Ok(native_search_unavailable(
            "OpenAI Responses API native web search currently requires API-key auth",
        ));
    };
    if !matches!(settings.dialect, OpenAiCompatibleDialect::ResponsesApi) {
        return Ok(native_search_unavailable(
            "OpenAI native web search requires the responses_api dialect",
        ));
    }
    let client = Client::builder()
        .timeout(Duration::from_secs(45))
        .build()
        .map_err(|error| {
            provider_error(
                "client_build_failed",
                ProviderErrorCategory::ProviderInternal,
                error.to_string(),
            )
        })?;
    let model_id = native_search_model_id(&settings);
    let body = build_native_web_search_body(&request, &model_id);
    let response = client
        .post(responses_endpoint(&settings))
        .bearer_auth(api_key)
        .header("originator", "bcode")
        .header("User-Agent", "bcode/0.0.1")
        .json(&body)
        .send()
        .await
        .map_err(|error| reqwest_provider_error("request_failed", &error))?;
    let status = response.status();
    let headers = response.headers().clone();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(error_from_status_and_headers_with_secrets(
            status.as_u16(),
            Some(&headers),
            &text,
            &settings.auth.active_secrets(),
        ));
    }
    Ok(native_web_search_response(&request.query, &text))
}

fn native_search_unavailable(message: &str) -> NativeWebSearchResponse {
    NativeWebSearchResponse {
        provider: PROVIDER_ID.to_string(),
        results: Vec::new(),
        partial: true,
        message: Some(message.to_string()),
    }
}

fn native_search_model_id(settings: &Settings) -> String {
    settings
        .default_model
        .clone()
        .unwrap_or_else(|| settings.fallback_model.clone())
}

fn build_native_web_search_body(
    request: &NativeWebSearchRequest,
    model_id: &str,
) -> serde_json::Value {
    let mut query = request.query.clone();
    if let Some(site) = request
        .site
        .as_deref()
        .filter(|site| !site.trim().is_empty())
    {
        query = format!("site:{} {}", site.trim(), query);
    }
    let mut prompt = format!(
        "Search the web for this query and return concise results with titles, URLs, and snippets.\n\nQuery: {query}"
    );
    if let Some(freshness) = request.freshness.as_deref() {
        prompt.push_str("\nFreshness: ");
        prompt.push_str(freshness);
    }
    if let Some(region) = request.region.as_deref() {
        prompt.push_str("\nRegion: ");
        prompt.push_str(region);
    }
    if let Some(safe_search) = request.safe_search.as_deref() {
        prompt.push_str("\nSafe search: ");
        prompt.push_str(safe_search);
    }
    if let Some(max_results) = request.max_results {
        prompt.push_str("\nMaximum results: ");
        prompt.push_str(&max_results.to_string());
    }
    serde_json::json!({
        "model": model_id,
        "input": prompt,
        "stream": false,
        "store": false,
        "tools": [{ "type": "web_search_preview" }]
    })
}

fn native_web_search_response(query: &str, body: &str) -> NativeWebSearchResponse {
    let Ok(decoded) = serde_json::from_str::<ResponsesNativeSearchBody>(body) else {
        return NativeWebSearchResponse {
            provider: PROVIDER_ID.to_string(),
            results: vec![NativeWebSearchResult {
                title: format!("Search response for {query}"),
                url: String::new(),
                snippet: body.to_string(),
                published: None,
                source: Some("openai_responses_api".to_string()),
            }],
            partial: true,
            message: Some(
                "provider response did not match expected Responses API shape".to_string(),
            ),
        };
    };
    let mut results = Vec::new();
    let mut fallback_text = String::new();
    for output in decoded.output {
        for content in output.content {
            if let Some(text) = content.text {
                append_text_with_space(&mut fallback_text, &text);
            }
            for annotation in content.annotations {
                if annotation.r#type == "url_citation"
                    && let Some(url) = annotation.url
                    && !url.is_empty()
                {
                    results.push(NativeWebSearchResult {
                        title: annotation.title.unwrap_or_else(|| url.clone()),
                        url,
                        snippet: String::new(),
                        published: None,
                        source: Some("openai_responses_api".to_string()),
                    });
                }
            }
        }
    }
    if results.is_empty() && !fallback_text.trim().is_empty() {
        results.push(NativeWebSearchResult {
            title: format!("Search response for {query}"),
            url: String::new(),
            snippet: fallback_text.trim().to_string(),
            published: None,
            source: Some("openai_responses_api".to_string()),
        });
    } else if !fallback_text.trim().is_empty() {
        for result in &mut results {
            result.snippet = fallback_text.trim().to_string();
        }
    }
    NativeWebSearchResponse {
        provider: PROVIDER_ID.to_string(),
        partial: results.is_empty(),
        message: results
            .is_empty()
            .then(|| "provider returned no web search results".to_string()),
        results,
    }
}

fn append_text_with_space(buffer: &mut String, text: &str) {
    if !buffer.is_empty() {
        buffer.push(' ');
    }
    buffer.push_str(text.trim());
}

#[derive(Debug, Deserialize)]
struct CodexUsagePayload {
    #[serde(default)]
    rate_limit: Option<CodexRateLimitStatusDetails>,
    #[serde(default)]
    additional_rate_limits: Option<Vec<CodexAdditionalRateLimitDetails>>,
    #[serde(default)]
    rate_limit_reset_credits: Option<CodexRateLimitResetCreditsSummary>,
}

#[derive(Debug, Deserialize)]
struct CodexRateLimitResetCreditsSummary {
    available_count: i64,
}

#[derive(Debug, Deserialize)]
struct CodexRateLimitResetCreditsPayload {
    #[serde(default)]
    credits: Vec<CodexRateLimitResetCreditDetails>,
    available_count: i64,
}

#[derive(Debug, Deserialize)]
struct CodexRateLimitResetCreditDetails {
    id: String,
    reset_type: String,
    status: String,
    granted_at: String,
    #[serde(default)]
    expires_at: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    description: Option<String>,
}

#[derive(Debug, Serialize)]
struct CodexRateLimitResetCreditConsumeRequest<'a> {
    redeem_request_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    credit_id: Option<&'a str>,
}

#[derive(Debug, Deserialize)]
struct CodexRateLimitResetCreditConsumePayload {
    code: CodexRateLimitResetCreditConsumeCode,
    #[serde(default)]
    windows_reset: i64,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CodexRateLimitResetCreditConsumeCode {
    Reset,
    NothingToReset,
    NoCredit,
    AlreadyRedeemed,
}

#[derive(Debug, Deserialize)]
struct CodexAdditionalRateLimitDetails {
    #[serde(default)]
    limit_id: Option<String>,
    #[serde(default)]
    metered_feature: Option<String>,
    #[serde(default)]
    limit_name: Option<String>,
    #[serde(default)]
    rate_limit: Option<CodexRateLimitStatusDetails>,
}

#[derive(Debug, Deserialize)]
struct CodexRateLimitStatusDetails {
    #[serde(default)]
    primary_window: Option<CodexRateLimitWindowSnapshot>,
    #[serde(default)]
    secondary_window: Option<CodexRateLimitWindowSnapshot>,
}

#[derive(Debug, Deserialize)]
struct CodexRateLimitWindowSnapshot {
    used_percent: i32,
    #[serde(default)]
    limit_window_seconds: Option<i64>,
    #[serde(default)]
    reset_at: Option<i64>,
}

async fn auth_usage_inner(
    request: bcode_model::AuthUsageRequest,
) -> Result<bcode_model::AuthUsageResponse, ProviderError> {
    let settings = settings_for_context(&request.provider_context);
    OpenAiCompatibleProviderPlugin::validate_chatgpt_refresh(&settings)?;
    if !settings.dialect.uses_codex_request_shape() {
        return Ok(bcode_model::AuthUsageResponse {
            supported: false,
            priming_windows: None,
            degraded_reason: Some(
                "provider usage windows are currently implemented for ChatGPT Codex auth only"
                    .to_string(),
            ),
            debug: BTreeMap::from([(
                "dialect".to_string(),
                settings.dialect.metadata_value().to_string(),
            )]),
            capabilities: bcode_model::AuthUsageCapabilities::default(),
            meters: Vec::new(),
            reset_credits: None,
        });
    }
    let AuthSettings::ChatGpt { access_token, .. } = &settings.auth else {
        return Ok(bcode_model::AuthUsageResponse {
            supported: false,
            priming_windows: None,
            degraded_reason: Some("ChatGPT auth is required for Codex usage windows".to_string()),
            debug: BTreeMap::from([(
                "auth_mode".to_string(),
                settings.auth_diagnostics.mode.clone(),
            )]),
            capabilities: bcode_model::AuthUsageCapabilities::default(),
            meters: Vec::new(),
            reset_credits: None,
        });
    };
    let client = Client::new();
    let url = codex_usage_endpoint(&settings);
    let endpoint_style = codex_usage_endpoint_style(&settings);
    let account_id_present = chatgpt_account_id(&settings).is_some();
    let response = send_codex_usage_request(&client, &settings, &url, access_token).await?;
    let status = response.status();
    let headers = response.headers().clone();
    let body = response
        .text()
        .await
        .map_err(|error| reqwest_provider_error("auth_usage_response_read_failed", &error))?;
    if !status.is_success() {
        return Err(error_from_status_and_headers_with_secrets(
            status.as_u16(),
            Some(&headers),
            &body,
            &settings.auth.active_secrets(),
        ));
    }
    let payload = serde_json::from_str::<CodexUsagePayload>(&body).map_err(|error| {
        provider_error(
            "auth_usage_response_decode_failed",
            ProviderErrorCategory::ProviderInternal,
            error.to_string(),
        )
    })?;
    let meters = codex_usage_meters(&payload, unix_timestamp());
    Ok(bcode_model::AuthUsageResponse {
        supported: true,
        degraded_reason: meters
            .is_empty()
            .then(|| "Codex usage endpoint returned no usage windows".to_string()),
        debug: BTreeMap::from([
            ("endpoint".to_string(), url),
            ("endpoint_style".to_string(), endpoint_style.to_string()),
            (
                "chatgpt_account_id_present".to_string(),
                account_id_present.to_string(),
            ),
            ("http_status".to_string(), status.as_u16().to_string()),
            ("response_body_bytes".to_string(), body.len().to_string()),
            ("response_body_json".to_string(), body),
        ]),
        capabilities: bcode_model::AuthUsageCapabilities {
            features: bcode_model::sorted_set([
                bcode_model::AuthUsageCapability::Refresh,
                bcode_model::AuthUsageCapability::WindowReset,
                bcode_model::AuthUsageCapability::UsedPercent,
                bcode_model::AuthUsageCapability::Priming,
                bcode_model::AuthUsageCapability::ResetCredits,
            ]),
        },
        priming_windows: Some(codex_priming_windows(&meters)),
        meters,
        reset_credits: payload
            .rate_limit_reset_credits
            .as_ref()
            .and_then(codex_reset_credits_summary),
    })
}

fn codex_priming_windows(
    meters: &[bcode_model::AuthUsageMeterSnapshot],
) -> BTreeMap<String, Vec<String>> {
    meters
        .iter()
        .filter(|meter| meter.meter_id == "codex")
        .map(|meter| {
            (
                meter.meter_id.clone(),
                meter
                    .windows
                    .iter()
                    .map(|window| window.window_id.clone())
                    .collect(),
            )
        })
        .collect()
}

async fn send_codex_usage_request(
    client: &Client,
    settings: &Settings,
    url: &str,
    access_token: &str,
) -> Result<reqwest::Response, ProviderError> {
    let builder = codex_authenticated_request(client.get(url), settings, access_token);
    builder
        .send()
        .await
        .map_err(|error| reqwest_provider_error("auth_usage_request_failed", &error))
}

fn codex_authenticated_request(
    builder: reqwest::RequestBuilder,
    settings: &Settings,
    access_token: &str,
) -> reqwest::RequestBuilder {
    let mut builder = builder
        .bearer_auth(access_token)
        .header("Accept", "application/json")
        .header("Origin", "https://chatgpt.com")
        .header("Referer", "https://chatgpt.com/codex")
        .header("originator", "bcode")
        .header("User-Agent", "bcode/0.0.1");
    if let Some(account_id) = chatgpt_account_id(settings) {
        builder = builder.header("ChatGPT-Account-Id", account_id);
    }
    builder
}

fn chatgpt_account_id(settings: &Settings) -> Option<&str> {
    match &settings.auth {
        AuthSettings::ChatGpt { account_id, .. } => account_id.as_deref(),
        AuthSettings::Missing | AuthSettings::ApiKey(_) => None,
    }
}

#[derive(Debug, Clone, Copy)]
enum CodexBackendPathStyle {
    CodexApi,
    ChatGptApi,
}

impl CodexBackendPathStyle {
    const fn label(self) -> &'static str {
        match self {
            Self::CodexApi => "codex_api",
            Self::ChatGptApi => "chatgpt_wham",
        }
    }
}

fn codex_backend_base_and_style(settings: &Settings) -> (String, CodexBackendPathStyle) {
    let trimmed = settings.base_url.trim_end_matches('/');
    if let Some(base) = trimmed.strip_suffix("/codex/responses") {
        return (
            base.trim_end_matches('/').to_string(),
            CodexBackendPathStyle::CodexApi,
        );
    }
    if let Some(base) = trimmed.strip_suffix("/api/codex/responses") {
        return (
            base.trim_end_matches('/').to_string(),
            CodexBackendPathStyle::CodexApi,
        );
    }
    if let Some(base) = trimmed.strip_suffix("/backend-api/codex/responses") {
        return (
            format!("{base}/backend-api"),
            CodexBackendPathStyle::CodexApi,
        );
    }
    if let Some(base) = trimmed.strip_suffix("/backend-api/codex") {
        return (
            format!("{base}/backend-api"),
            CodexBackendPathStyle::CodexApi,
        );
    }
    if trimmed.ends_with("/backend-api") {
        (trimmed.to_string(), CodexBackendPathStyle::ChatGptApi)
    } else {
        (
            "https://chatgpt.com/backend-api".to_string(),
            CodexBackendPathStyle::ChatGptApi,
        )
    }
}

fn codex_usage_endpoint_style(settings: &Settings) -> &'static str {
    let (_, style) = codex_backend_base_and_style(settings);
    style.label()
}

fn codex_usage_endpoint(settings: &Settings) -> String {
    let (base, style) = codex_backend_base_and_style(settings);
    match style {
        CodexBackendPathStyle::CodexApi => format!("{base}/api/codex/usage"),
        CodexBackendPathStyle::ChatGptApi => format!("{base}/wham/usage"),
    }
}

fn codex_reset_credits_endpoint(settings: &Settings) -> String {
    let (base, style) = codex_backend_base_and_style(settings);
    match style {
        CodexBackendPathStyle::CodexApi => format!("{base}/api/codex/rate-limit-reset-credits"),
        CodexBackendPathStyle::ChatGptApi => format!("{base}/wham/rate-limit-reset-credits"),
    }
}

fn codex_reset_credit_consume_endpoint(settings: &Settings) -> String {
    let (base, style) = codex_backend_base_and_style(settings);
    match style {
        CodexBackendPathStyle::CodexApi => {
            format!("{base}/api/codex/rate-limit-reset-credits/consume")
        }
        CodexBackendPathStyle::ChatGptApi => {
            format!("{base}/wham/rate-limit-reset-credits/consume")
        }
    }
}

async fn auth_reset_credits_inner(
    request: bcode_model::AuthResetCreditsRequest,
) -> Result<bcode_model::AuthResetCreditsResponse, ProviderError> {
    let settings = settings_for_context(&request.provider_context);
    OpenAiCompatibleProviderPlugin::validate_chatgpt_refresh(&settings)?;
    if !settings.dialect.uses_codex_request_shape() {
        return Ok(bcode_model::AuthResetCreditsResponse {
            supported: false,
            degraded_reason: Some(
                "rate-limit reset credits are currently implemented for ChatGPT Codex auth only"
                    .to_string(),
            ),
            debug: BTreeMap::from([(
                "dialect".to_string(),
                settings.dialect.metadata_value().to_string(),
            )]),
            ..bcode_model::AuthResetCreditsResponse::default()
        });
    }
    let AuthSettings::ChatGpt { access_token, .. } = &settings.auth else {
        return Ok(bcode_model::AuthResetCreditsResponse {
            supported: false,
            degraded_reason: Some(
                "ChatGPT auth is required for Codex rate-limit reset credits".to_string(),
            ),
            debug: BTreeMap::from([(
                "auth_mode".to_string(),
                settings.auth_diagnostics.mode.clone(),
            )]),
            ..bcode_model::AuthResetCreditsResponse::default()
        });
    };
    let client = Client::new();
    let url = codex_reset_credits_endpoint(&settings);
    let endpoint_style = codex_usage_endpoint_style(&settings);
    let account_id_present = chatgpt_account_id(&settings).is_some();
    let response = codex_authenticated_request(client.get(&url), &settings, access_token)
        .send()
        .await
        .map_err(|error| reqwest_provider_error("auth_reset_credits_request_failed", &error))?;
    let status = response.status();
    let headers = response.headers().clone();
    let body = response.text().await.map_err(|error| {
        reqwest_provider_error("auth_reset_credits_response_read_failed", &error)
    })?;
    if !status.is_success() {
        return Err(error_from_status_and_headers_with_secrets(
            status.as_u16(),
            Some(&headers),
            &body,
            &settings.auth.active_secrets(),
        ));
    }
    let payload =
        serde_json::from_str::<CodexRateLimitResetCreditsPayload>(&body).map_err(|error| {
            provider_error(
                "auth_reset_credits_response_decode_failed",
                ProviderErrorCategory::ProviderInternal,
                error.to_string(),
            )
        })?;
    let mut response = codex_reset_credits_response(payload);
    response.debug = BTreeMap::from([
        ("endpoint".to_string(), url),
        ("endpoint_style".to_string(), endpoint_style.to_string()),
        (
            "chatgpt_account_id_present".to_string(),
            account_id_present.to_string(),
        ),
        ("http_status".to_string(), status.as_u16().to_string()),
        ("response_body_bytes".to_string(), body.len().to_string()),
    ]);
    Ok(response)
}

async fn auth_reset_credit_consume_inner(
    request: bcode_model::AuthResetCreditConsumeRequest,
) -> Result<bcode_model::AuthResetCreditConsumeResponse, ProviderError> {
    if request.redeem_request_id.is_empty() {
        return Ok(bcode_model::AuthResetCreditConsumeResponse {
            status: bcode_model::AuthResetCreditConsumeStatus::Failed,
            message: Some("redeem_request_id must not be empty".to_string()),
            ..bcode_model::AuthResetCreditConsumeResponse::default()
        });
    }
    if request.credit_id.as_deref().is_some_and(str::is_empty) {
        return Ok(bcode_model::AuthResetCreditConsumeResponse {
            status: bcode_model::AuthResetCreditConsumeStatus::Failed,
            message: Some("credit_id must not be empty".to_string()),
            ..bcode_model::AuthResetCreditConsumeResponse::default()
        });
    }
    let settings = settings_for_context(&request.provider_context);
    OpenAiCompatibleProviderPlugin::validate_chatgpt_refresh(&settings)?;
    if !settings.dialect.uses_codex_request_shape() {
        return Ok(bcode_model::AuthResetCreditConsumeResponse {
            status: bcode_model::AuthResetCreditConsumeStatus::Unsupported,
            message: Some(
                "rate-limit reset credits are currently implemented for ChatGPT Codex auth only"
                    .to_string(),
            ),
            ..bcode_model::AuthResetCreditConsumeResponse::default()
        });
    }
    let AuthSettings::ChatGpt { access_token, .. } = &settings.auth else {
        return Ok(bcode_model::AuthResetCreditConsumeResponse {
            status: bcode_model::AuthResetCreditConsumeStatus::Unsupported,
            message: Some(
                "ChatGPT auth is required for Codex rate-limit reset credits".to_string(),
            ),
            ..bcode_model::AuthResetCreditConsumeResponse::default()
        });
    };
    let client = Client::new();
    let url = codex_reset_credit_consume_endpoint(&settings);
    let account_id_present = chatgpt_account_id(&settings).is_some();
    let response = codex_authenticated_request(client.post(&url), &settings, access_token)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .json(&CodexRateLimitResetCreditConsumeRequest {
            redeem_request_id: &request.redeem_request_id,
            credit_id: request.credit_id.as_deref(),
        })
        .send()
        .await
        .map_err(|error| {
            reqwest_provider_error("auth_reset_credit_consume_request_failed", &error)
        })?;
    let status = response.status();
    let headers = response.headers().clone();
    let body = response.text().await.map_err(|error| {
        reqwest_provider_error("auth_reset_credit_consume_response_read_failed", &error)
    })?;
    if !status.is_success() {
        return Err(error_from_status_and_headers_with_secrets(
            status.as_u16(),
            Some(&headers),
            &body,
            &settings.auth.active_secrets(),
        ));
    }
    let payload = serde_json::from_str::<CodexRateLimitResetCreditConsumePayload>(&body).map_err(
        |error| {
            provider_error(
                "auth_reset_credit_consume_response_decode_failed",
                ProviderErrorCategory::ProviderInternal,
                error.to_string(),
            )
        },
    )?;
    let mut response = codex_reset_credit_consume_response(&payload);
    response.debug = BTreeMap::from([
        ("endpoint".to_string(), url),
        (
            "endpoint_style".to_string(),
            codex_usage_endpoint_style(&settings).to_string(),
        ),
        (
            "chatgpt_account_id_present".to_string(),
            account_id_present.to_string(),
        ),
        ("http_status".to_string(), status.as_u16().to_string()),
        ("response_body_bytes".to_string(), body.len().to_string()),
    ]);
    Ok(response)
}

fn codex_reset_credits_summary(
    summary: &CodexRateLimitResetCreditsSummary,
) -> Option<bcode_model::AuthResetCreditsSummary> {
    Some(bcode_model::AuthResetCreditsSummary {
        available_count: u32::try_from(summary.available_count).ok()?,
    })
}

fn codex_reset_credits_response(
    payload: CodexRateLimitResetCreditsPayload,
) -> bcode_model::AuthResetCreditsResponse {
    bcode_model::AuthResetCreditsResponse {
        supported: true,
        degraded_reason: None,
        available_count: u32::try_from(payload.available_count).unwrap_or_default(),
        credits: payload
            .credits
            .into_iter()
            .map(|credit| bcode_model::AuthResetCreditSnapshot {
                credit_id: credit.id,
                reset_type: credit.reset_type,
                status: credit.status,
                granted_at: credit.granted_at,
                expires_at: credit.expires_at,
                title: credit.title,
                description: credit.description,
            })
            .collect(),
        debug: BTreeMap::new(),
    }
}

fn codex_reset_credit_consume_response(
    payload: &CodexRateLimitResetCreditConsumePayload,
) -> bcode_model::AuthResetCreditConsumeResponse {
    let (status, provider_code, message) = match payload.code {
        CodexRateLimitResetCreditConsumeCode::Reset => (
            bcode_model::AuthResetCreditConsumeStatus::Reset,
            "reset",
            Some("rate-limit reset credit consumed".to_string()),
        ),
        CodexRateLimitResetCreditConsumeCode::NothingToReset => (
            bcode_model::AuthResetCreditConsumeStatus::NothingToReset,
            "nothing_to_reset",
            Some("no current rate-limit window is eligible for reset".to_string()),
        ),
        CodexRateLimitResetCreditConsumeCode::NoCredit => (
            bcode_model::AuthResetCreditConsumeStatus::NoCredit,
            "no_credit",
            Some("no earned reset credits are available".to_string()),
        ),
        CodexRateLimitResetCreditConsumeCode::AlreadyRedeemed => (
            bcode_model::AuthResetCreditConsumeStatus::AlreadyRedeemed,
            "already_redeemed",
            Some("this reset request already completed successfully".to_string()),
        ),
    };
    bcode_model::AuthResetCreditConsumeResponse {
        status,
        provider_code: Some(provider_code.to_string()),
        windows_reset: u32::try_from(payload.windows_reset).ok(),
        message,
        after: None,
        usage_after: None,
        debug: BTreeMap::new(),
    }
}

fn codex_usage_meters(
    payload: &CodexUsagePayload,
    observed_at_unix: u64,
) -> Vec<bcode_model::AuthUsageMeterSnapshot> {
    let mut meters = Vec::new();
    if let Some(rate_limit) = &payload.rate_limit {
        meters.push(codex_usage_meter(
            "codex".to_string(),
            None,
            rate_limit,
            observed_at_unix,
        ));
    }
    for additional in payload
        .additional_rate_limits
        .as_deref()
        .unwrap_or_default()
    {
        if let Some(rate_limit) = &additional.rate_limit {
            let meter_id = additional
                .limit_id
                .clone()
                .or_else(|| additional.metered_feature.clone())
                .unwrap_or_else(|| "codex".to_string());
            meters.push(codex_usage_meter(
                meter_id,
                additional.limit_name.clone(),
                rate_limit,
                observed_at_unix,
            ));
        }
    }
    meters
        .into_iter()
        .filter(|meter| !meter.windows.is_empty())
        .collect()
}

fn codex_usage_meter(
    meter_id: String,
    meter_name: Option<String>,
    rate_limit: &CodexRateLimitStatusDetails,
    observed_at_unix: u64,
) -> bcode_model::AuthUsageMeterSnapshot {
    let windows = [
        ("primary", rate_limit.primary_window.as_ref()),
        ("secondary", rate_limit.secondary_window.as_ref()),
    ]
    .into_iter()
    .filter_map(|(window_id, window)| {
        window.map(|window| bcode_model::AuthUsageWindowSnapshot {
            window_id: window_id.to_string(),
            window_duration_secs: window
                .limit_window_seconds
                .and_then(|seconds| u64::try_from(seconds).ok()),
            resets_at_unix: window
                .reset_at
                .and_then(|reset_at| u64::try_from(reset_at).ok()),
            used_percent: u32::try_from(window.used_percent).ok(),
            used_amount: None,
            limit_amount: None,
            observed_at_unix,
            source: Some("openai_codex_usage_api".to_string()),
        })
    })
    .collect();
    bcode_model::AuthUsageMeterSnapshot {
        meter_id,
        meter_name,
        windows,
    }
}

async fn auth_prime_inner(
    request: bcode_model::AuthPrimeRequest,
) -> Result<bcode_model::AuthPrimeResponse, ProviderError> {
    let before = auth_usage_inner(bcode_model::AuthUsageRequest {
        provider_context: request.provider_context.clone(),
        meter_ids: request.required_windows.keys().cloned().collect(),
    })
    .await?;
    if !before.supported {
        return Ok(bcode_model::AuthPrimeResponse {
            status: bcode_model::AuthPrimeStatus::Unsupported,
            before: Some(before),
            after: None,
            touched: Vec::new(),
            message: Some("provider does not support auth usage windows".to_string()),
        });
    }
    if !request.force
        && usage_response_satisfies_required_windows(&before, &request.required_windows)
    {
        return Ok(bcode_model::AuthPrimeResponse {
            status: bcode_model::AuthPrimeStatus::AlreadyPrimed,
            before: Some(before),
            after: None,
            touched: Vec::new(),
            message: Some("all required usage windows are already active".to_string()),
        });
    }

    let Some(model_id) = request
        .model_id
        .clone()
        .filter(|model_id| !model_id.is_empty())
    else {
        return Err(provider_error(
            "missing_model_id",
            ProviderErrorCategory::InvalidRequest,
            "auth prime requires a concrete model ID",
        ));
    };
    let verify_request = bcode_model::VerifyModelRequest {
        model_id,
        prompt: "Reply with exactly: ok".to_string(),
        timeout_seconds: request.timeout_seconds.or(Some(20)),
        provider_context: request.provider_context.clone(),
        metadata: BTreeMap::from([("bcode_request_kind".to_string(), "auth_prime".to_string())]),
    };
    let verify_response = verify_model_inner(verify_request).await?;
    if verify_response.status != bcode_model::VerifyModelStatus::Working {
        return Ok(bcode_model::AuthPrimeResponse {
            status: bcode_model::AuthPrimeStatus::Failed,
            before: Some(before),
            after: None,
            touched: Vec::new(),
            message: verify_response.message,
        });
    }
    let after = auth_usage_inner(bcode_model::AuthUsageRequest {
        provider_context: request.provider_context,
        meter_ids: request.required_windows.keys().cloned().collect(),
    })
    .await?;
    let touched = usage_window_refs(&request.required_windows, &after);
    if !usage_response_satisfies_required_windows(&after, &request.required_windows) {
        return Ok(bcode_model::AuthPrimeResponse {
            status: bcode_model::AuthPrimeStatus::Failed,
            before: Some(before),
            after: Some(after),
            touched,
            message: Some(
                "priming request completed, but provider usage windows are still inactive"
                    .to_string(),
            ),
        });
    }
    Ok(bcode_model::AuthPrimeResponse {
        status: bcode_model::AuthPrimeStatus::Primed,
        before: Some(before),
        after: Some(after),
        touched,
        message: Some("priming request completed".to_string()),
    })
}

fn usage_response_satisfies_required_windows(
    response: &bcode_model::AuthUsageResponse,
    required_windows: &BTreeMap<String, Vec<String>>,
) -> bool {
    let now = unix_timestamp();
    let targets = usage_window_refs(required_windows, response);
    !targets.is_empty()
        && targets.iter().all(|target| {
            response.meters.iter().any(|meter| {
                meter.meter_id == target.meter_id
                    && meter.windows.iter().any(|window| {
                        window.window_id == target.window_id
                            && window
                                .resets_at_unix
                                .is_some_and(|resets_at| resets_at > now)
                            && window.used_percent.is_some_and(|percent| percent > 0)
                    })
            })
        })
}

fn usage_window_refs(
    required_windows: &BTreeMap<String, Vec<String>>,
    response: &bcode_model::AuthUsageResponse,
) -> Vec<bcode_model::AuthUsageWindowRef> {
    let required_windows = if required_windows.is_empty() {
        response
            .priming_windows
            .as_ref()
            .unwrap_or(required_windows)
    } else {
        required_windows
    };
    if !required_windows.is_empty() {
        return required_windows
            .iter()
            .flat_map(|(meter_id, windows)| {
                windows
                    .iter()
                    .map(|window_id| bcode_model::AuthUsageWindowRef {
                        meter_id: meter_id.clone(),
                        window_id: window_id.clone(),
                    })
            })
            .collect();
    }
    if required_windows.is_empty() && response.priming_windows.is_some() {
        return Vec::new();
    }
    response
        .meters
        .iter()
        .flat_map(|meter| {
            meter
                .windows
                .iter()
                .map(|window| bcode_model::AuthUsageWindowRef {
                    meter_id: meter.meter_id.clone(),
                    window_id: window.window_id.clone(),
                })
        })
        .collect()
}

fn start_chat_completion(runtime: &ProviderRuntime, request: ModelTurnRequest, turn: &TurnState) {
    turn.install_tool_schemas(&request);
    let mut completion = TurnCompletion {
        turn: turn.clone(),
        completed: false,
    };
    // A refused worker is dropped unpolled, and its completion ends the turn.
    let _refused = runtime.try_spawn(diagnostics::scope(async move {
        stream_chat_completion(&request, &completion.turn).await;
        completion.completed = true;
        drop(completion);
    }));
}

async fn stream_chat_completion(request: &ModelTurnRequest, turn: &TurnState) {
    let outcome = stream_encoded_completion(request, turn).await;
    match outcome {
        Ok(StreamOutcome::Finished) => turn.push(ProviderTurnEvent::TurnFinished {
            stop_reason: StopReason::EndTurn,
        }),
        Ok(StreamOutcome::ToolCall) => turn.push(ProviderTurnEvent::TurnFinished {
            stop_reason: StopReason::ToolCall,
        }),
        Ok(StreamOutcome::MaxTokens) => turn.push(ProviderTurnEvent::TurnFinished {
            stop_reason: StopReason::MaxTokens,
        }),
        Ok(StreamOutcome::Refusal) => turn.push(ProviderTurnEvent::TurnFinished {
            stop_reason: StopReason::Refusal,
        }),
        Ok(StreamOutcome::Cancelled) => {
            turn.push(ProviderTurnEvent::Cancelled);
            turn.push(ProviderTurnEvent::TurnFinished {
                stop_reason: StopReason::Cancelled,
            });
        }
        Err(error) => {
            turn.push(ProviderTurnEvent::Error { error });
            turn.push(ProviderTurnEvent::TurnFinished {
                stop_reason: StopReason::Error,
            });
        }
    }
}

/// Strict structured output whose wire representation differs from the canonical schema is
/// requested with the wire schema and decoded before the host sees it.
///
/// `OpenAI` requires an object root even when the canonical result is a scalar or array, cannot
/// express dynamic maps in strict objects, and lets optional properties be `null`.
async fn stream_encoded_completion(
    request: &ModelTurnRequest,
    turn: &TurnState,
) -> Result<StreamOutcome, ProviderError> {
    let encoding = request
        .structured_output
        .as_ref()
        .filter(|output| output.strict)
        .map(|output| {
            bcode_model_provider_runtime::StructuredOutputWireEncoding::compile(
                &output.schema,
                true,
            )
        })
        .transpose()?;
    let Some(encoding) =
        encoding.filter(bcode_model_provider_runtime::StructuredOutputWireEncoding::is_adapted)
    else {
        return stream_chat_completion_with_failover(request, turn).await;
    };
    strict_openai_schema(encoding.schema())?;
    let mut wire = request.clone();
    wire.structured_output
        .as_mut()
        .expect("structured request")
        .schema = encoding.schema().clone();
    wire.messages.push(bcode_model::ModelMessage {
        role: bcode_model::MessageRole::System,
        content: vec![bcode_model::ContentBlock::Text {
            text: bcode_model_provider_runtime::STRUCTURED_OUTPUT_WIRE_INSTRUCTION.into(),
        }],
    });
    turn.capture_structured_output(encoding);
    stream_chat_completion_with_failover(&wire, turn).await
}

async fn stream_chat_completion_with_failover(
    request: &ModelTurnRequest,
    turn: &TurnState,
) -> Result<StreamOutcome, ProviderError> {
    if turn.is_cancelled() {
        return Ok(StreamOutcome::Cancelled);
    }
    let session_request = prepare_session_request(request)?;
    let request = &session_request;
    if request.provider_context.auth_candidates.is_empty() {
        return stream_chat_completion_inner(request, turn).await;
    }
    if request.provider_context.auth_profile.is_some() {
        let outcome = stream_chat_completion_inner(request, turn).await;
        return match outcome {
            Ok(StreamOutcome::Cancelled) => Ok(StreamOutcome::Cancelled),
            Ok(outcome) => {
                record_selected_auth_profile_success(request);
                refresh_priming_auth_profile_usage(request, turn).await;
                Ok(outcome)
            }
            Err(error) if is_subscription_quota_error(&error) => {
                record_selected_auth_profile_quota_error(request, turn, &error);
                if !safe_to_switch(turn) {
                    return Err(error);
                }
                try_auth_candidates_after_selected_failure(request, turn, error).await
            }
            Err(error) if can_failover_auth_error(&error, turn) => {
                bcode_provider_auth::session_routing::record_auth_failure(
                    &request.session_id.to_string(),
                    &request.provider_context,
                );
                try_auth_candidates_after_selected_failure(request, turn, error).await
            }
            outcome => outcome,
        };
    }
    loop {
        match try_auth_candidates_once(request, turn).await? {
            CandidateAttemptOutcome::Finished(outcome) => return Ok(outcome),
            CandidateAttemptOutcome::Exhausted {
                error,
                retry_at_unix,
            } => {
                let Some(retry_at_unix) = retry_at_unix else {
                    return Err(*error);
                };
                let now = unix_timestamp();
                if retry_at_unix <= now {
                    return Err(*error);
                }
                let wait_seconds = retry_at_unix.saturating_sub(now);
                turn.push(ProviderTurnEvent::RetryScheduled {
                    message: "All configured OpenAI subscriptions are quota-limited".to_string(),
                    retry_at_unix,
                });
                turn.push(ProviderTurnEvent::Warning {
                    message: format!(
                        "All configured OpenAI subscriptions are quota-limited. Retrying in {}. Press Esc to cancel.",
                        format_duration(wait_seconds)
                    ),
                });
                if wait_for_retry_or_cancel(turn, wait_seconds).await {
                    return Ok(StreamOutcome::Cancelled);
                }
            }
        }
    }
}

async fn try_auth_candidates_after_selected_failure(
    request: &ModelTurnRequest,
    turn: &TurnState,
    selected_error: ProviderError,
) -> Result<StreamOutcome, ProviderError> {
    let selected_profile = request.provider_context.auth_profile.as_deref();
    let mut fallback_request = request.clone();
    fallback_request.provider_context.auth_candidates = request
        .provider_context
        .auth_candidates
        .iter()
        .filter(|candidate| candidate.profile.as_deref() != selected_profile)
        .cloned()
        .collect();
    if fallback_request.provider_context.auth_candidates.is_empty() {
        turn.push(ProviderTurnEvent::Warning {
            message: format!(
                "Auth pool '{}' has no alternative profiles after '{}' failed ({}).",
                request
                    .provider_context
                    .auth_pool
                    .as_deref()
                    .unwrap_or("unnamed"),
                selected_profile.unwrap_or("unknown"),
                selected_error.code
            ),
        });
        return Err(selected_error);
    }
    turn.push(ProviderTurnEvent::Warning {
        message: format!(
            "Auth pool '{}': '{}' failed ({}); trying configured alternatives: {}.",
            request
                .provider_context
                .auth_pool
                .as_deref()
                .unwrap_or("unnamed"),
            selected_profile.unwrap_or("unknown"),
            selected_error.code,
            fallback_request
                .provider_context
                .auth_candidates
                .iter()
                .filter_map(|candidate| candidate.profile.as_deref())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    });
    match try_auth_candidates_once(&fallback_request, turn).await? {
        CandidateAttemptOutcome::Finished(outcome) => Ok(outcome),
        CandidateAttemptOutcome::Exhausted { error, .. } => Err(*error),
    }
}

fn record_selected_auth_profile_success(request: &ModelTurnRequest) {
    let Some(profile) = request.provider_context.auth_profile.as_deref() else {
        return;
    };
    let pool = request.provider_context.auth_pool.as_deref();
    auth_pool_state::clear_profile_quota_limited(pool, Some(profile));
    if request
        .provider_context
        .auth_pool_selection_reason
        .as_deref()
        == Some("priming")
    {
        if !request
            .provider_context
            .auth_pool_routing
            .priming_provider_windows
        {
            auth_pool_state::mark_profile_primed(pool, Some(profile));
        }
    } else {
        auth_pool_state::mark_pool_selected(pool, Some(profile));
        auth_pool_state::mark_profile_success(pool, Some(profile));
    }
}

async fn refresh_priming_auth_profile_usage(request: &ModelTurnRequest, turn: &TurnState) {
    if turn.is_cancelled() {
        return;
    }
    if request
        .provider_context
        .auth_pool_selection_reason
        .as_deref()
        != Some("priming")
    {
        return;
    }
    let Some(profile) = request.provider_context.auth_profile.as_deref() else {
        return;
    };
    let usage_request = bcode_model::AuthUsageRequest {
        provider_context: request.provider_context.clone(),
        meter_ids: request
            .provider_context
            .auth_pool_routing
            .priming_required_windows
            .keys()
            .cloned()
            .collect(),
    };
    let usage_result = tokio::select! {
        biased;
        () = turn.cancelled() => return,
        result = auth_usage_inner(usage_request) => result,
    };
    let Ok(usage) = usage_result else {
        return;
    };
    auth_pool_state::record_profile_priming_windows(
        request.provider_context.auth_pool.as_deref(),
        Some(profile),
        usage.priming_windows.as_ref(),
    );
    auth_pool_state::record_profile_usage_windows(
        request.provider_context.auth_pool.as_deref(),
        Some(profile),
        &usage.meters,
    );
}

fn record_selected_auth_profile_quota_error(
    request: &ModelTurnRequest,
    turn: &TurnState,
    error: &ProviderError,
) -> Option<u64> {
    let candidate = request
        .provider_context
        .auth_candidates
        .iter()
        .find(|candidate| candidate.profile == request.provider_context.auth_profile)?;
    record_auth_candidate_quota_error(request, turn, candidate, error)
}

#[derive(Debug)]
enum CandidateAttemptOutcome {
    Finished(StreamOutcome),
    Exhausted {
        error: Box<ProviderError>,
        retry_at_unix: Option<u64>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuthPoolStrategy {
    Failover,
    RoundRobin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CandidateSelectionReason {
    Priming,
    Strategy,
}

#[derive(Debug, Clone, Copy)]
struct CandidateSelection<'a> {
    candidate: &'a ProviderAuthCandidate,
    reason: CandidateSelectionReason,
}

async fn try_auth_candidates_once(
    request: &ModelTurnRequest,
    turn: &TurnState,
) -> Result<CandidateAttemptOutcome, ProviderError> {
    if turn.is_cancelled() {
        return Ok(CandidateAttemptOutcome::Finished(StreamOutcome::Cancelled));
    }
    let (available_candidates, cooldown_candidates, skipped_profiles) =
        partition_auth_candidates(request);
    let selections =
        order_candidate_selections(request, &available_candidates, &cooldown_candidates);

    let mut attempt_state = CandidateAttemptState::default();
    for selection in selections {
        if turn.is_cancelled() {
            return Ok(CandidateAttemptOutcome::Finished(StreamOutcome::Cancelled));
        }
        warn_if_probing_cooldown_candidate(
            turn,
            selection.candidate,
            &skipped_profiles,
            &mut attempt_state.warned_cooldown_profiles,
        );
        match try_auth_candidate(request, turn, selection).await? {
            CandidateTryOutcome::Finished(outcome) => {
                return Ok(CandidateAttemptOutcome::Finished(outcome));
            }
            CandidateTryOutcome::Unavailable {
                error,
                retry_at_unix,
            } => {
                attempt_state.last_error = Some(*error);
                attempt_state.earliest_retry_at_unix = attempt_state
                    .earliest_retry_at_unix
                    .into_iter()
                    .chain(retry_at_unix)
                    .min();
            }
        }
    }
    let error = attempt_state.last_error.unwrap_or_else(|| {
        provider_error(
            "openai_auth_pool_exhausted",
            ProviderErrorCategory::RateLimit,
            all_subscriptions_exhausted_message(&skipped_profiles),
        )
    });
    Ok(CandidateAttemptOutcome::Exhausted {
        error: Box::new(error),
        retry_at_unix: attempt_state.earliest_retry_at_unix,
    })
}

#[derive(Debug, Default)]
struct CandidateAttemptState {
    last_error: Option<ProviderError>,
    earliest_retry_at_unix: Option<u64>,
    warned_cooldown_profiles: BTreeSet<String>,
}

#[derive(Debug)]
enum CandidateTryOutcome {
    Finished(StreamOutcome),
    Unavailable {
        error: Box<ProviderError>,
        retry_at_unix: Option<u64>,
    },
}

async fn try_auth_candidate(
    request: &ModelTurnRequest,
    turn: &TurnState,
    selection: CandidateSelection<'_>,
) -> Result<CandidateTryOutcome, ProviderError> {
    if turn.is_cancelled() {
        return Ok(CandidateTryOutcome::Finished(StreamOutcome::Cancelled));
    }
    let candidate = selection.candidate;
    turn.push(ProviderTurnEvent::Warning {
        message: format!(
            "Auth pool '{}': attempting profile '{}'.",
            request
                .provider_context
                .auth_pool
                .as_deref()
                .unwrap_or("unnamed"),
            candidate.profile.as_deref().unwrap_or("unknown")
        ),
    });
    let mut candidate_request = auth_candidate_request(request, candidate);
    if selection.reason == CandidateSelectionReason::Priming {
        candidate_request
            .provider_context
            .auth_pool_selection_reason = Some("priming".to_string());
    }
    match stream_chat_completion_inner(&candidate_request, turn).await {
        Ok(StreamOutcome::Cancelled) => Ok(CandidateTryOutcome::Finished(StreamOutcome::Cancelled)),
        Ok(outcome) => {
            record_auth_candidate_success(request, candidate, selection.reason);
            if selection.reason == CandidateSelectionReason::Priming {
                refresh_priming_auth_profile_usage(&candidate_request, turn).await;
            }
            Ok(CandidateTryOutcome::Finished(outcome))
        }
        Err(error) if is_subscription_quota_error(&error) => {
            let retry_at_unix = record_auth_candidate_quota_error(request, turn, candidate, &error);
            if !safe_to_switch(turn) {
                return Err(error);
            }
            Ok(CandidateTryOutcome::Unavailable {
                error: Box::new(error),
                retry_at_unix,
            })
        }
        Err(error) if can_failover_auth_error(&error, turn) => {
            bcode_provider_auth::session_routing::record_auth_failure(
                &request.session_id.to_string(),
                &candidate_request.provider_context,
            );
            warn_auth_profile_failure(turn, candidate.profile.as_deref());
            Ok(CandidateTryOutcome::Unavailable {
                error: Box::new(error),
                retry_at_unix: None,
            })
        }
        Err(error) => Err(error),
    }
}

fn prepare_session_request(request: &ModelTurnRequest) -> Result<ModelTurnRequest, ProviderError> {
    let mut prepared = request.clone();
    prepared.enforce_prompt_cache_mode();
    bcode_provider_auth::session_routing::prepare_session_auth_pool(
        &request.session_id.to_string(),
        &mut prepared.provider_context,
    )
    .map_err(|message| {
        provider_error(
            "session_auth_pool_exhausted",
            ProviderErrorCategory::Auth,
            message,
        )
    })?;
    if prepared.provider_context.auth_profile != request.provider_context.auth_profile {
        clear_cross_profile_reuse(&mut prepared);
    }
    Ok(prepared)
}

fn clear_cross_profile_reuse(request: &mut ModelTurnRequest) {
    request.conversation_reuse.previous_provider_response_id = None;
    request.conversation_reuse.new_messages_start_index = None;
    request.conversation_reuse.provider_state = None;
    request.metadata.insert(
        "suppress_provider_reuse_state".into(),
        "auth_profile_changed".into(),
    );
}

fn auth_candidate_request(
    request: &ModelTurnRequest,
    candidate: &ProviderAuthCandidate,
) -> ModelTurnRequest {
    let mut candidate_request = request.clone();
    candidate_request
        .provider_context
        .auth_profile
        .clone_from(&candidate.profile);
    candidate_request.provider_context.auth = Some(candidate.auth.clone());
    candidate_request.provider_context.env = candidate.env.clone();
    if candidate.profile != request.provider_context.auth_profile {
        clear_cross_profile_reuse(&mut candidate_request);
    }
    candidate_request
}

fn record_auth_candidate_success(
    request: &ModelTurnRequest,
    candidate: &ProviderAuthCandidate,
    reason: CandidateSelectionReason,
) {
    let Some(profile) = candidate.profile.as_deref() else {
        return;
    };
    let pool = request.provider_context.auth_pool.as_deref();
    auth_pool_state::clear_profile_quota_limited(pool, Some(profile));
    match reason {
        CandidateSelectionReason::Priming => {
            if !request
                .provider_context
                .auth_pool_routing
                .priming_provider_windows
            {
                auth_pool_state::mark_profile_primed(pool, Some(profile));
            }
        }
        CandidateSelectionReason::Strategy => {
            auth_pool_state::mark_pool_selected(pool, Some(profile));
            auth_pool_state::mark_profile_success(pool, Some(profile));
        }
    }
}

fn record_auth_candidate_quota_error(
    request: &ModelTurnRequest,
    turn: &TurnState,
    candidate: &ProviderAuthCandidate,
    error: &ProviderError,
) -> Option<u64> {
    let profile = candidate.profile.as_deref()?;
    let (retry_at_unix, ignored_setting) =
        quota_error_retry_at_unix(error, &request.provider_context.auth_pool_routing);
    if let Some(message) = ignored_setting {
        turn.push(ProviderTurnEvent::Warning { message });
    }
    auth_pool_state::mark_profile_quota_limited_until(
        request.provider_context.auth_pool.as_deref(),
        Some(profile),
        quota_error_reason(error),
        &error.message,
        retry_at_unix,
        error.retry.as_ref().and_then(|hint| hint.source.as_deref()),
    );
    turn.push(ProviderTurnEvent::Warning {
        message: format!("OpenAI subscription auth profile '{profile}' appears quota-limited."),
    });
    Some(retry_at_unix)
}

fn warn_if_probing_cooldown_candidate(
    turn: &TurnState,
    candidate: &ProviderAuthCandidate,
    skipped_profiles: &[String],
    warned_cooldown_profiles: &mut BTreeSet<String>,
) {
    if skipped_profiles
        .iter()
        .any(|profile| Some(profile) == candidate.profile.as_ref())
        && let Some(profile) = &candidate.profile
        && !warned_cooldown_profiles.contains(profile)
    {
        warned_cooldown_profiles.insert(profile.clone());
        turn.push(ProviderTurnEvent::Warning {
            message: format!(
                "OpenAI subscription auth profile '{profile}' is on cooldown; probing it because no earlier subscription completed the request."
            ),
        });
    }
}

fn partition_auth_candidates(
    request: &ModelTurnRequest,
) -> (
    Vec<&ProviderAuthCandidate>,
    Vec<&ProviderAuthCandidate>,
    Vec<String>,
) {
    let mut skipped_profiles = Vec::new();
    let mut available_candidates = Vec::new();
    let mut cooldown_candidates = Vec::new();
    for candidate in &request.provider_context.auth_candidates {
        if auth_pool_state::is_profile_available(
            request.provider_context.auth_pool.as_deref(),
            candidate.profile.as_deref(),
        ) {
            available_candidates.push(candidate);
        } else {
            if let Some(profile) = &candidate.profile {
                skipped_profiles.push(profile.clone());
            }
            cooldown_candidates.push(candidate);
        }
    }
    (available_candidates, cooldown_candidates, skipped_profiles)
}

fn order_candidate_selections<'a>(
    request: &ModelTurnRequest,
    available_candidates: &[&'a ProviderAuthCandidate],
    cooldown_candidates: &[&'a ProviderAuthCandidate],
) -> Vec<CandidateSelection<'a>> {
    order_candidate_selections_by(
        request,
        available_candidates,
        cooldown_candidates,
        |candidate| candidate_needs_priming(request, candidate),
    )
}

fn order_candidate_selections_by<'a>(
    request: &ModelTurnRequest,
    available_candidates: &[&'a ProviderAuthCandidate],
    cooldown_candidates: &[&'a ProviderAuthCandidate],
    mut needs_priming: impl FnMut(&ProviderAuthCandidate) -> bool,
) -> Vec<CandidateSelection<'a>> {
    if request.provider_context.account_routing_frozen
        && request
            .provider_context
            .auth_pool_selection_reason
            .as_deref()
            == Some("explicit_account_route")
    {
        let mut candidates = available_candidates
            .iter()
            .chain(cooldown_candidates)
            .copied()
            .collect::<Vec<_>>();
        candidates.sort_by_key(|candidate| {
            request
                .provider_context
                .auth_candidates
                .iter()
                .position(|entry| entry.profile == candidate.profile)
        });
        return candidates
            .into_iter()
            .map(|candidate| CandidateSelection {
                candidate,
                reason: CandidateSelectionReason::Strategy,
            })
            .collect();
    }
    let priming_candidate = available_candidates
        .iter()
        .copied()
        .find(|candidate| needs_priming(candidate));
    let mut selections = Vec::new();
    if let Some(candidate) = priming_candidate {
        selections.push(CandidateSelection {
            candidate,
            reason: CandidateSelectionReason::Priming,
        });
    }
    selections.extend(
        strategy_ordered_candidates(request, available_candidates)
            .into_iter()
            .filter(|candidate| {
                priming_candidate.is_none_or(|priming| !std::ptr::eq(*candidate, priming))
            })
            .map(|candidate| CandidateSelection {
                candidate,
                reason: CandidateSelectionReason::Strategy,
            }),
    );
    selections.extend(
        cooldown_candidates
            .iter()
            .map(|candidate| CandidateSelection {
                candidate,
                reason: CandidateSelectionReason::Strategy,
            }),
    );
    selections
}

fn candidate_needs_priming(request: &ModelTurnRequest, candidate: &ProviderAuthCandidate) -> bool {
    let routing = &request.provider_context.auth_pool_routing;
    if !routing.priming_enabled {
        return false;
    }
    let primary = request
        .provider_context
        .auth_candidates
        .first()
        .and_then(|candidate| candidate.profile.as_deref());
    if !routing.priming_include_primary && candidate.profile.as_deref() == primary {
        return false;
    }
    let reprime_after = routing
        .priming_reprime_after
        .as_deref()
        .or(routing.priming_fallback_reprime_after.as_deref())
        .and_then(parse_duration);
    if routing.priming_provider_windows {
        return auth_pool_state::profile_needs_priming_with_windows(
            request.provider_context.auth_pool.as_deref(),
            candidate.profile.as_deref(),
            &routing.priming_required_windows,
            reprime_after,
        );
    }
    auth_pool_state::profile_needs_priming(
        request.provider_context.auth_pool.as_deref(),
        candidate.profile.as_deref(),
        reprime_after,
    )
}

fn strategy_ordered_candidates<'a>(
    request: &ModelTurnRequest,
    available_candidates: &[&'a ProviderAuthCandidate],
) -> Vec<&'a ProviderAuthCandidate> {
    match auth_pool_strategy(request) {
        AuthPoolStrategy::Failover => available_candidates.to_vec(),
        AuthPoolStrategy::RoundRobin => {
            round_robin_ordered_candidates(request, available_candidates)
        }
    }
}

fn auth_pool_strategy(request: &ModelTurnRequest) -> AuthPoolStrategy {
    match request
        .provider_context
        .auth_pool_routing
        .strategy
        .as_deref()
    {
        Some("round_robin") => AuthPoolStrategy::RoundRobin,
        _ => AuthPoolStrategy::Failover,
    }
}

fn round_robin_ordered_candidates<'a>(
    request: &ModelTurnRequest,
    available_candidates: &[&'a ProviderAuthCandidate],
) -> Vec<&'a ProviderAuthCandidate> {
    if available_candidates.len() < 2 {
        return available_candidates.to_vec();
    }
    let Some(last_selected) =
        auth_pool_state::last_selected_profile(request.provider_context.auth_pool.as_deref())
    else {
        return available_candidates.to_vec();
    };
    let Some(position) = available_candidates
        .iter()
        .position(|candidate| candidate.profile.as_deref() == Some(last_selected.as_str()))
    else {
        return available_candidates.to_vec();
    };
    available_candidates[position.saturating_add(1)..]
        .iter()
        .chain(&available_candidates[..=position])
        .copied()
        .collect()
}

fn parse_duration(value: &str) -> Option<Duration> {
    let trimmed = value.trim();
    let (number, multiplier) = trimmed
        .strip_suffix('d')
        .map_or((trimmed, 1), |number| (number, 86_400));
    let (number, multiplier) = number
        .strip_suffix('h')
        .map_or((number, multiplier), |number| (number, 3_600));
    let (number, multiplier) = number
        .strip_suffix('m')
        .map_or((number, multiplier), |number| (number, 60));
    let (number, multiplier) = number
        .strip_suffix('s')
        .map_or((number, multiplier), |number| (number, 1));
    number
        .parse::<u64>()
        .ok()
        .map(|seconds| Duration::from_secs(seconds.saturating_mul(multiplier)))
}

async fn wait_for_retry_or_cancel(turn: &TurnState, wait_seconds: u64) -> bool {
    if turn.is_cancelled() {
        return true;
    }
    if wait_seconds == 0 {
        return false;
    }
    let started = Instant::now();
    let sleep = tokio::time::sleep(Duration::from_secs(wait_seconds));
    tokio::pin!(sleep);
    let cancelled = tokio::select! {
        () = &mut sleep => false,
        () = turn.cancelled() => true,
    };
    let timing = {
        let mut recorder = lock(&turn.timing);
        recorder.waited(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
        if cancelled {
            recorder.cancelled_wait()
        } else {
            None
        }
    };
    if let Some(timing) = timing {
        turn.push(ProviderTurnEvent::AttemptTiming { timing });
    }
    cancelled
}

/// When an account refused with `error` may be used again, and a warning when a cooldown setting
/// had to be ignored. The provider's own reset time comes before the pool's cooldowns.
fn quota_error_retry_at_unix(
    error: &ProviderError,
    routing: &bcode_model::ProviderAuthPoolRouting,
) -> (u64, Option<String>) {
    let hint = error.retry.as_ref();
    if let Some(retry_at_unix) = hint.and_then(|hint| hint.retry_at_unix) {
        return (retry_at_unix, None);
    }
    let now = unix_timestamp();
    if let Some(retry_after_ms) = hint.and_then(|hint| hint.retry_after_ms) {
        return (now.saturating_add(retry_after_ms.div_ceil(1_000)), None);
    }
    let (cooldown, ignored_setting) = quota_error_cooldown(error, routing);
    (now.saturating_add(cooldown.as_secs()), ignored_setting)
}

fn safe_to_switch(turn: &TurnState) -> bool {
    bcode_model_provider_runtime::sign_ins::Switching::Automatic.allows(
        false,
        turn.is_cancelled(),
        turn.semantic_output_started.load(Ordering::Acquire),
    )
}

fn can_failover_auth_error(error: &ProviderError, turn: &TurnState) -> bool {
    error.category == ProviderErrorCategory::Auth && safe_to_switch(turn)
}

fn warn_auth_profile_failure(turn: &TurnState, profile: Option<&str>) {
    turn.push(ProviderTurnEvent::Warning {
        message: format!(
            "OpenAI auth profile '{}' failed authentication. Reconnect this profile to restore it.",
            profile.unwrap_or("unknown")
        ),
    });
}

fn is_subscription_quota_error(error: &ProviderError) -> bool {
    if error.category != ProviderErrorCategory::RateLimit {
        return false;
    }
    let code = error.code.to_ascii_lowercase();
    let message = error.message.to_ascii_lowercase();
    code.contains("usage_limit")
        || code.contains("quota")
        || code.contains("rate_limit")
        || message.contains("quota")
        || message.contains("usage limit")
        || message.contains("rate limit")
        || message.contains("too many requests")
}

fn quota_error_reason(error: &ProviderError) -> &'static str {
    let message = error.message.to_ascii_lowercase();
    if message.contains("week") || message.contains("weekly") {
        "weekly_quota"
    } else if error.code.to_ascii_lowercase().contains("rate_limit")
        || message.contains("rate limit")
        || message.contains("too many requests")
    {
        "rate_limit"
    } else {
        "quota"
    }
}

const WEEKLY_QUOTA_COOLDOWN_SECONDS: u64 = 604_800;
const RATE_LIMIT_COOLDOWN_SECONDS: u64 = 18_000;

/// Longest cooldown a pool can set: about the longest period after which a quota is renewed.
const MAX_COOLDOWN_SECONDS: u64 = 30 * 86_400;

/// The pool's cooldown for the kind of `error`, or the built-in one when it sets none or one that
/// is not a duration. A warning names a setting that does not apply as it is.
fn quota_error_cooldown(
    error: &ProviderError,
    routing: &bcode_model::ProviderAuthPoolRouting,
) -> (Duration, Option<String>) {
    let quota = routing.quota.as_deref().cloned().unwrap_or_default();
    let (setting, configured, default_seconds) = match quota_error_reason(error) {
        "weekly_quota" => (
            "weekly_cooldown",
            quota.weekly_cooldown,
            WEEKLY_QUOTA_COOLDOWN_SECONDS,
        ),
        "rate_limit" => (
            "rate_limit_cooldown",
            quota.rate_limit_cooldown,
            RATE_LIMIT_COOLDOWN_SECONDS,
        ),
        _ => (
            "unknown_cooldown",
            quota.unknown_cooldown,
            RATE_LIMIT_COOLDOWN_SECONDS,
        ),
    };
    let default = Duration::from_secs(default_seconds);
    match configured
        .as_deref()
        .map(|value| (value, parse_duration(value)))
    {
        None => (default, None),
        Some((value, Some(cooldown))) if cooldown.as_secs() > MAX_COOLDOWN_SECONDS => (
            Duration::from_secs(MAX_COOLDOWN_SECONDS),
            Some(format!(
                "The auth pool's quota setting {setting} = {value:?} is longer than the maximum; using {} instead.",
                format_duration(MAX_COOLDOWN_SECONDS)
            )),
        ),
        Some((_, Some(cooldown))) => (cooldown, None),
        Some((value, None)) => (
            default,
            Some(format!(
                "The auth pool's quota setting {setting} = {value:?} is not a duration such as \"30m\" or \"5h\"; using {} instead.",
                format_duration(default_seconds)
            )),
        ),
    }
}

fn format_duration(seconds: u64) -> String {
    let days = seconds / 86_400;
    let hours = (seconds % 86_400) / 3_600;
    let minutes = (seconds % 3_600) / 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else if minutes > 0 {
        format!("{minutes}m")
    } else {
        "less than 1m".to_string()
    }
}

fn all_subscriptions_exhausted_message(skipped_profiles: &[String]) -> String {
    if skipped_profiles.is_empty() {
        "all configured OpenAI subscriptions are currently quota-limited; add another subscription with `bcode auth login openai --method chatgpt --pool openai --profile openai-2` or try again after reset".to_string()
    } else {
        format!(
            "all configured OpenAI subscriptions are currently quota-limited; skipped cooldown profiles: {}; add another subscription with `bcode auth login openai --method chatgpt --pool openai --profile openai-2` or try again after reset",
            skipped_profiles.join(", ")
        )
    }
}

async fn verify_model_inner(
    request: bcode_model::VerifyModelRequest,
) -> Result<bcode_model::VerifyModelResponse, ProviderError> {
    let mut settings = settings_for_context(&request.provider_context);
    if let Some(timeout_seconds) = request.timeout_seconds {
        settings.request_timeout = Some(Duration::from_secs(timeout_seconds));
    }
    OpenAiCompatibleProviderPlugin::validate_chatgpt_refresh(&settings)?;
    if matches!(settings.auth, AuthSettings::Missing) {
        let mut error = provider_error(
            "missing_openai_auth",
            ProviderErrorCategory::Auth,
            format!(
                "run `bcode auth login openai` or configure OpenAI-compatible API-key auth; auth diagnostics: source={}, mode={}, detail={}",
                settings.auth_diagnostics.source,
                settings.auth_diagnostics.mode,
                settings.auth_diagnostics.detail
            ),
        );
        error.failure = Some(Box::new(openai_failure_context(
            &settings,
            bcode_model::ProviderFailureCapability::ModelVerification,
            "run `bcode auth login openai`/`bcode auth login xai` or configure the documented API-key environment variable",
        )));
        return Err(error);
    }
    let client = model_stream_client(settings.request_timeout).map_err(|error| {
        provider_error(
            "client_build_failed",
            ProviderErrorCategory::ProviderInternal,
            error.to_string(),
        )
    })?;
    let turn_request = verification_turn_request(&request);
    let start = Instant::now();
    let response = match (&settings.auth, settings.dialect) {
        (AuthSettings::ApiKey(api_key), OpenAiCompatibleDialect::ChatCompletions) => {
            send_chat_completion_request(
                &client,
                &settings,
                api_key,
                &turn_request,
                &request.model_id,
                None,
            )
            .await?
        }
        (AuthSettings::ApiKey(api_key), OpenAiCompatibleDialect::ResponsesApi) => {
            send_responses_request(
                &client,
                &settings,
                api_key,
                &turn_request,
                &request.model_id,
                None,
            )
            .await?
        }
        (AuthSettings::ChatGpt { access_token, .. }, OpenAiCompatibleDialect::ChatGptCodex) => {
            send_responses_request(
                &client,
                &settings,
                access_token,
                &turn_request,
                &request.model_id,
                None,
            )
            .await?
        }
        (AuthSettings::ChatGpt { .. }, _) => {
            return Err(provider_error(
                "invalid_dialect_for_auth",
                ProviderErrorCategory::InvalidRequest,
                "ChatGPT subscription auth requires the chatgpt_codex dialect",
            ));
        }
        (AuthSettings::ApiKey(_), OpenAiCompatibleDialect::ChatGptCodex) => {
            return Err(provider_error(
                "invalid_dialect_for_auth",
                ProviderErrorCategory::InvalidRequest,
                "chatgpt_codex dialect requires ChatGPT subscription auth; use responses_api or chat_completions with API-key auth",
            ));
        }
        (AuthSettings::Missing, _) => unreachable!("missing auth handled above"),
    };
    verify_stream_completion(response, &turn_request, &settings).await?;
    Ok(bcode_model::VerifyModelResponse {
        status: bcode_model::VerifyModelStatus::Working,
        latency_ms: u64::try_from(start.elapsed().as_millis()).ok(),
        error_code: None,
        message: None,
    })
}

async fn verify_stream_completion(
    response: reqwest::Response,
    request: &ModelTurnRequest,
    settings: &Settings,
) -> Result<(), ProviderError> {
    let turn = TurnState::default();
    let outcome = match settings.dialect {
        OpenAiCompatibleDialect::ChatCompletions => {
            read_stream_events(response, &turn, request, ReplayRecorder::default()).await?
        }
        _ => read_responses_stream_events(response, &turn, request, settings).await?,
    };
    // The probe allows only a few output tokens, so reaching that limit is an expected answer.
    if !matches!(
        outcome,
        StreamOutcome::Finished | StreamOutcome::MaxTokens | StreamOutcome::Refusal
    ) {
        return Err(provider_error(
            "verification_incomplete",
            ProviderErrorCategory::InvalidRequest,
            "Model verification did not finish successfully",
        ));
    }
    Ok(())
}

fn verification_turn_request(request: &bcode_model::VerifyModelRequest) -> ModelTurnRequest {
    ModelTurnRequest {
        context_lineage: None,
        session_id: bcode_session_models::SessionId::new().into(),
        turn_id: format!("model-verify-{}", request.model_id),
        model_id: request.model_id.clone(),
        provider_context: request.provider_context.clone(),
        system_prompt: None,
        messages: vec![ModelMessage {
            role: MessageRole::User,
            content: vec![ContentBlock::Text {
                text: request.prompt.clone(),
            }],
        }],
        tools: Vec::new(),
        tool_call_policy: bcode_model::ToolCallRequestPolicy::default(),
        tool_schema_mode: None,
        structured_output: None,
        context_management: bcode_model::ContextManagementRequest::default(),
        parameters: bcode_model::ModelParameters {
            max_output_tokens: Some(16),
            ..bcode_model::ModelParameters::default()
        },
        prompt_cache: bcode_model::PromptCacheHints::off(),
        conversation_reuse: bcode_model::ConversationReuseHints::default(),
        metadata: BTreeMap::from([(
            "bcode_request_kind".to_string(),
            "model_verification".to_string(),
        )]),
    }
}

fn verify_response_from_provider_error(error: &ProviderError) -> bcode_model::VerifyModelResponse {
    bcode_model::VerifyModelResponse {
        status: match error.category {
            ProviderErrorCategory::Auth => bcode_model::VerifyModelStatus::Unauthorized,
            ProviderErrorCategory::ModelNotFound => bcode_model::VerifyModelStatus::NotFound,
            ProviderErrorCategory::RateLimit => bcode_model::VerifyModelStatus::RateLimited,
            ProviderErrorCategory::Timeout => bcode_model::VerifyModelStatus::Timeout,
            ProviderErrorCategory::Network => bcode_model::VerifyModelStatus::NetworkError,
            _ => bcode_model::VerifyModelStatus::ProviderError,
        },
        latency_ms: None,
        error_code: Some(error.code.clone()),
        message: Some(error.message.clone()),
    }
}

/// Validate a turn against the resolved dialect, annotating any rejection with how auth and
/// dialect were resolved.
///
/// Dialect-gated rejections are only actionable if the caller can see *why* the request landed on
/// that dialect. The annotation reports which credential source won, which dialect resulted and
/// what selected it, and which reasoning controls the host attached, without exposing secrets.
fn validate_openai_request(
    settings: &Settings,
    request: &ModelTurnRequest,
) -> Result<(), ProviderError> {
    validate_openai_request_inner(settings, request)
        .map_err(|error| annotate_request_resolution(error, settings, request))
}

fn annotate_request_resolution(
    mut error: ProviderError,
    settings: &Settings,
    request: &ModelTurnRequest,
) -> ProviderError {
    let context = &mut error.diagnostic_context;
    context.insert(
        "dialect".to_string(),
        settings.dialect.metadata_value().to_string(),
    );
    context.insert(
        "dialect_source".to_string(),
        settings.dialect_source.as_str().to_string(),
    );
    context.insert(
        "auth_source".to_string(),
        settings.auth_diagnostics.source.clone(),
    );
    context.insert(
        "auth_mode".to_string(),
        settings.auth_diagnostics.mode.clone(),
    );
    context.insert(
        "auth_detail".to_string(),
        settings.auth_diagnostics.detail.clone(),
    );
    context.insert(
        "auth_kind".to_string(),
        match settings.auth {
            AuthSettings::Missing => "missing",
            AuthSettings::ApiKey(_) => "api_key",
            AuthSettings::ChatGpt { .. } => "chatgpt",
        }
        .to_string(),
    );
    if let Some(profile) = request.provider_context.auth_profile.as_deref() {
        context.insert("context_auth_profile".to_string(), profile.to_string());
    }
    if let Some(auth) = request.provider_context.auth.as_ref() {
        let credentials = auth.credentials.keys().cloned().collect::<Vec<_>>();
        context.insert(
            "context_auth_credentials".to_string(),
            if credentials.is_empty() {
                "none".to_string()
            } else {
                credentials.join(",")
            },
        );
        if let Some(scheme) = auth.scheme.as_deref() {
            context.insert("context_auth_scheme".to_string(), scheme.to_string());
        }
    } else {
        context.insert("context_auth_credentials".to_string(), "absent".to_string());
    }
    let auth_env_keys = request
        .provider_context
        .env
        .keys()
        .filter(|key| key.contains("API_KEY") || key.contains("CODEX") || key.contains("AUTH_MODE"))
        .cloned()
        .collect::<Vec<_>>();
    if !auth_env_keys.is_empty() {
        context.insert("context_auth_env_keys".to_string(), auth_env_keys.join(","));
    }
    if let Some(effort) = request.parameters.reasoning_effort_value.as_deref() {
        context.insert("requested_reasoning_effort".to_string(), effort.to_string());
    }
    if let Some(summary) = request.parameters.reasoning_summary.as_deref() {
        context.insert(
            "requested_reasoning_summary".to_string(),
            summary.to_string(),
        );
    }
    error
}

fn validate_openai_request_inner(
    settings: &Settings,
    request: &ModelTurnRequest,
) -> Result<(), ProviderError> {
    if let Some(structured) = &request.structured_output
        && !bcode_session_models::is_valid_structured_output_name(&structured.name)
    {
        return Err(provider_error(
            "invalid_structured_output_name",
            ProviderErrorCategory::InvalidRequest,
            "structured-output names may contain only ASCII letters, digits, underscores, and hyphens and must not exceed 64 bytes",
        ));
    }
    validate_openai_tool_choice(request)?;
    if request.parameters.reasoning_budget_tokens.is_some() {
        return Err(provider_error(
            "reasoning_budget_unsupported",
            ProviderErrorCategory::UnsupportedFeature,
            "OpenAI-compatible APIs do not expose a portable reasoning token budget",
        ));
    }
    if matches!(settings.dialect, OpenAiCompatibleDialect::ChatCompletions)
        && (request.parameters.reasoning_effort_value.is_some()
            || request.parameters.reasoning_summary.is_some())
    {
        return Err(provider_error(
            "reasoning_controls_unsupported",
            ProviderErrorCategory::UnsupportedFeature,
            format!(
                "custom reasoning effort and reasoning summaries require the Responses API, but this request resolved to the chat_completions dialect via {} with {} auth; use ChatGPT/Codex auth or set dialect=responses_api",
                settings.dialect_source.as_str(),
                settings.auth_diagnostics.mode,
            ),
        ));
    }
    if !matches!(settings.dialect, OpenAiCompatibleDialect::ChatCompletions)
        && !request.parameters.stop_sequences.is_empty()
    {
        return Err(provider_error(
            "stop_sequences_unsupported",
            ProviderErrorCategory::UnsupportedFeature,
            "stop sequences are not supported by this Responses API adapter",
        ));
    }
    if request.tool_call_policy.parallel == Some(true)
        && !settings.dialect.supports_parallel_tool_policy()
    {
        return Err(provider_error(
            "parallel_tool_policy_unsupported",
            ProviderErrorCategory::UnsupportedFeature,
            "parallel tool-call policy is not supported by the selected OpenAI dialect",
        ));
    }
    validate_conversation_reuse(settings, request)?;
    validate_openai_request_extensions(settings, request)?;
    if settings.dialect.uses_codex_request_shape()
        && (request.parameters.temperature.is_some() || request.parameters.top_p.is_some())
    {
        return Err(provider_error(
            "codex_sampling_parameters_unsupported",
            ProviderErrorCategory::UnsupportedFeature,
            "ChatGPT Codex does not support temperature or top_p",
        ));
    }
    validate_declared_openai_features(settings, request)
}

fn validate_conversation_reuse(
    settings: &Settings,
    request: &ModelTurnRequest,
) -> Result<(), ProviderError> {
    settings.reasoning_replay.validate()?;
    if request.conversation_reuse.mode.is_enabled()
        && !settings.dialect.supports_native_conversation_reuse()
        && settings.reasoning_replay.field().is_none()
    {
        return Err(provider_error(
            "conversation_reuse_unsupported",
            ProviderErrorCategory::UnsupportedFeature,
            "provider-native conversation reuse requires the Responses API or reasoning_replay",
        ));
    }
    let has_reuse_payload = request
        .conversation_reuse
        .previous_provider_response_id
        .is_some()
        || request
            .conversation_reuse
            .new_messages_start_index
            .is_some()
        || request.conversation_reuse.provider_state.is_some();
    if has_reuse_payload && !request.conversation_reuse.mode.is_enabled() {
        return Err(provider_error(
            "conversation_reuse_disabled",
            ProviderErrorCategory::InvalidRequest,
            "provider-native conversation state requires conversation reuse mode Auto",
        ));
    }
    if request
        .conversation_reuse
        .new_messages_start_index
        .is_some()
        && request
            .conversation_reuse
            .previous_provider_response_id
            .is_none()
    {
        return Err(provider_error(
            "conversation_reuse_index_without_response",
            ProviderErrorCategory::InvalidRequest,
            "new_messages_start_index requires previous_provider_response_id",
        ));
    }
    Ok(())
}

fn validate_declared_openai_features(
    settings: &Settings,
    request: &ModelTurnRequest,
) -> Result<(), ProviderError> {
    let unsupported = request
        .explicitly_unsupported_features(&openai_feature_support(settings.dialect))
        .into_iter()
        .filter(|feature| {
            matches!(
                feature,
                bcode_model::RequestedModelFeature::MediaInput(media)
                    if *media != bcode_model::MediaInputFeature::ImageReference
                        || matches!(
                            settings.dialect,
                            OpenAiCompatibleDialect::ChatCompletions
                        )
            )
        })
        .collect::<Vec<_>>();
    unsupported.first().map_or(Ok(()), |feature| {
        Err(provider_error(
            "openai_feature_unsupported",
            ProviderErrorCategory::UnsupportedFeature,
            format!("active OpenAI-compatible surface does not support {feature:?}"),
        ))
    })
}

fn validate_openai_request_extensions(
    settings: &Settings,
    request: &ModelTurnRequest,
) -> Result<(), ProviderError> {
    let mut extension_owners = request
        .provider_context
        .request
        .keys()
        .filter_map(|key| bcode_model::provider_extension_owner(key));
    if matches!(settings.dialect, OpenAiCompatibleDialect::ChatCompletions) {
        if extension_owners.next().is_some() {
            return Err(provider_error(
                "chat_provider_extensions_unsupported",
                ProviderErrorCategory::UnsupportedFeature,
                "typed OpenAI request extensions require the Responses API",
            ));
        }
        if !request.provider_context.request.is_empty() {
            return Err(provider_error(
                "chat_provider_options_unsupported",
                ProviderErrorCategory::UnsupportedFeature,
                "provider-native request options require the Responses API",
            ));
        }
        return Ok(());
    }
    let extension = request
        .provider_context
        .extension::<OpenAiResponsesRequestOptions>()
        .map_err(|error| {
            provider_error(
                "invalid_openai_request_extension",
                ProviderErrorCategory::InvalidRequest,
                error.to_string(),
            )
        })?;
    if extension
        .and_then(|extension| extension.safety_identifier)
        .as_deref()
        .is_some_and(str::is_empty)
    {
        return Err(provider_error(
            "invalid_safety_identifier",
            ProviderErrorCategory::InvalidRequest,
            "OpenAI safety_identifier must not be empty",
        ));
    }
    if extension_owners.any(|provider_id| provider_id != PROVIDER_ID) {
        return Err(provider_error(
            "foreign_provider_extension",
            ProviderErrorCategory::InvalidRequest,
            "OpenAI request contains an extension owned by another provider",
        ));
    }
    Ok(())
}

fn validate_openai_tool_choice(request: &ModelTurnRequest) -> Result<(), ProviderError> {
    match &request.tool_call_policy.choice {
        bcode_model::ToolChoice::Required if request.tools.is_empty() => Err(provider_error(
            "tool_choice_without_tools",
            ProviderErrorCategory::InvalidRequest,
            "required tool choice needs at least one registered tool",
        )),
        bcode_model::ToolChoice::Tool { name }
            if !request.tools.iter().any(|tool| tool.name == *name) =>
        {
            Err(provider_error(
                "unknown_required_tool",
                ProviderErrorCategory::InvalidRequest,
                format!("required tool '{name}' is not registered"),
            ))
        }
        bcode_model::ToolChoice::Auto
        | bcode_model::ToolChoice::None
        | bcode_model::ToolChoice::Required
        | bcode_model::ToolChoice::Tool { .. } => Ok(()),
    }
}

async fn stream_chat_completion_inner(
    request: &ModelTurnRequest,
    turn: &TurnState,
) -> Result<StreamOutcome, ProviderError> {
    let admission = model_observation::admission();
    lock(&turn.timing).begin(
        request
            .metadata
            .get(bcode_model::PROVIDER_ATTEMPT_TIMING_V1)
            .is_some_and(|value| value == "true"),
    );
    let outcome = tokio::select! {
        biased;
        () = turn.cancelled() => Ok(StreamOutcome::Cancelled),
        outcome = stream_chat_completion_attempt(request, turn) => outcome,
    };
    model_observation::observe(request, turn, admission, &outcome);
    let classification = match &outcome {
        Ok(
            StreamOutcome::Finished
            | StreamOutcome::ToolCall
            | StreamOutcome::MaxTokens
            | StreamOutcome::Refusal,
        ) => bcode_model::ProviderAttemptOutcome::Completed,
        Ok(StreamOutcome::Cancelled) => bcode_model::ProviderAttemptOutcome::Cancelled,
        Err(_) => bcode_model::ProviderAttemptOutcome::Failed,
    };
    let timing = lock(&turn.timing).finish(classification);
    if let Some(timing) = timing {
        turn.push(ProviderTurnEvent::AttemptTiming { timing });
    }
    outcome
}

async fn stream_chat_completion_attempt(
    request: &ModelTurnRequest,
    turn: &TurnState,
) -> Result<StreamOutcome, ProviderError> {
    let mut settings = settings_for_context(&request.provider_context);
    lock(&turn.timing).auth_ready();
    // Trace auth resolution before validation so a dialect/auth-gated rejection still leaves a
    // record of how this request resolved.
    turn.push(ProviderTurnEvent::ProviderMetadata {
        metadata: bcode_model::ProviderMetadata {
            key: "diagnostic.auth".to_string(),
            value: auth_trace_metadata(&settings, &request.provider_context),
        },
    });
    // Missing auth is checked before dialect validation: with no credentials the dialect is only
    // a default, so a dialect-gated rejection would misattribute what is really an auth failure.
    if matches!(settings.auth, AuthSettings::Missing) {
        let mut error = provider_error(
            "missing_openai_auth",
            ProviderErrorCategory::Auth,
            format!(
                "no OpenAI-compatible credentials were resolved for this request (auth source: {}; {}); run `bcode auth login openai` (or `bcode auth login xai`) for ChatGPT subscription auth, reference an `auth_profile` from the active model selection, or set BCODE_OPENAI_API_KEY/OPENAI_API_KEY (or BCODE_XAI_API_KEY/XAI_API_KEY) for API-key auth",
                settings.auth_diagnostics.source, settings.auth_diagnostics.detail,
            ),
        );
        error.failure = Some(Box::new(openai_failure_context(
            &settings,
            bcode_model::ProviderFailureCapability::ModelInvocation,
            "run `bcode auth login openai`/`bcode auth login xai` or configure the documented API-key environment variable",
        )));
        return Err(annotate_request_resolution(error, &settings, request));
    }
    settings.reasoning_replay = chat_reasoning::resolve(
        &settings,
        chat_reasoning::catalog_for(&settings).as_ref(),
        &request.model_id,
    );
    validate_openai_request(&settings, request)?;
    OpenAiCompatibleProviderPlugin::validate_chatgpt_refresh(&settings)?;
    let client = model_stream_client(settings.request_timeout).map_err(|error| {
        provider_error(
            "client_build_failed",
            ProviderErrorCategory::ProviderInternal,
            error.to_string(),
        )
    })?;
    let model_id = resolve_model_id_for_turn(&settings, request, turn).await;
    turn.configure_original_usage(request, settings.dialect, &model_id);
    match (&settings.auth, settings.dialect) {
        (AuthSettings::ApiKey(api_key), OpenAiCompatibleDialect::ChatCompletions) => {
            let response = send_chat_completion_request(
                &client,
                &settings,
                api_key,
                request,
                &model_id,
                Some(turn),
            )
            .await?;
            let recorder = ReplayRecorder::new(&settings, request, &model_id);
            read_stream_events(response, turn, request, recorder).await
        }
        (AuthSettings::ApiKey(api_key), OpenAiCompatibleDialect::ResponsesApi) => {
            let response =
                send_responses_request(&client, &settings, api_key, request, &model_id, Some(turn))
                    .await?;
            read_responses_stream_events(response, turn, request, &settings).await
        }
        (AuthSettings::ChatGpt { access_token, .. }, OpenAiCompatibleDialect::ChatGptCodex) => {
            let response = send_responses_request(
                &client,
                &settings,
                access_token,
                request,
                &model_id,
                Some(turn),
            )
            .await?;
            read_responses_stream_events(response, turn, request, &settings).await
        }
        (AuthSettings::ChatGpt { .. }, _) => Err(provider_error(
            "invalid_dialect_for_auth",
            ProviderErrorCategory::InvalidRequest,
            "ChatGPT subscription auth requires the chatgpt_codex dialect",
        )),
        (AuthSettings::ApiKey(_), OpenAiCompatibleDialect::ChatGptCodex) => Err(provider_error(
            "invalid_dialect_for_auth",
            ProviderErrorCategory::InvalidRequest,
            "chatgpt_codex dialect requires ChatGPT subscription auth; use responses_api or chat_completions with API-key auth",
        )),
        (AuthSettings::Missing, _) => unreachable!("missing auth handled above"),
    }
}

fn model_stream_client(request_timeout: Option<Duration>) -> Result<Client, reqwest::Error> {
    let mut builder = Client::builder();
    if let Some(timeout) = request_timeout {
        builder = builder.timeout(timeout);
    }
    builder.build()
}

async fn resolve_model_id_for_turn(
    settings: &Settings,
    request: &ModelTurnRequest,
    turn: &TurnState,
) -> String {
    if !request.model_id.trim().is_empty() {
        return request.model_id.clone();
    }
    if let Some(model_id) = &settings.default_model
        && !model_id.trim().is_empty()
    {
        return model_id.clone();
    }
    if let AuthSettings::ApiKey(api_key) = &settings.auth {
        match models_from_settings_async(settings, api_key, None).await {
            Ok(models) => {
                if let Some(model) = select_default_model_info(&models) {
                    return model.model_id.clone();
                }
            }
            Err(error) => turn.push(ProviderTurnEvent::Warning {
                message: format!(
                    "OpenAI-compatible model discovery failed ({}); falling back to {}",
                    error.message, settings.fallback_model
                ),
            }),
        }
    }
    settings.fallback_model.clone()
}

fn build_chat_completion_request(
    settings: &Settings,
    request: &ModelTurnRequest,
    model_id: &str,
) -> Result<ChatCompletionRequest, ProviderError> {
    validate_context_lineage(request)?;
    let (messages, mut context_representation) = chat_messages_with_representation(request);
    let messages = chat_reasoning::attach(settings, request, model_id, messages);
    if settings.dialect != OpenAiCompatibleDialect::ChatCompletions {
        context_representation = unknown_context_representation(request);
    }
    Ok(ChatCompletionRequest {
        context_representation,
        model: model_id.to_string(),
        messages,
        stream: true,
        stream_options: Some(ChatStreamOptions {
            include_usage: true,
        }),
        tools: model_tools_to_chat_tools(request, settings.dialect)?,
        tool_choice: openai_tool_choice(request, false),
        parallel_tool_calls: if request.tools.is_empty() {
            None
        } else {
            request.tool_call_policy.parallel
        },
        response_format: chat_response_format(request)?,
        temperature: request.parameters.temperature,
        max_tokens: request.parameters.max_output_tokens,
        top_p: request.parameters.top_p,
        stop: request.parameters.stop_sequences.clone(),
        reasoning_effort: request
            .parameters
            .reasoning_effort
            .map(|effort| match effort {
                bcode_model::ReasoningEffort::Low => "low".to_string(),
                bcode_model::ReasoningEffort::Medium => "medium".to_string(),
                bcode_model::ReasoningEffort::High => "high".to_string(),
            }),
    })
}

fn prepare_http_body(
    builder: reqwest::RequestBuilder,
    bytes: Vec<u8>,
    request: &ModelTurnRequest,
    mut projection: ProviderRequestProjection,
    turn: Option<&TurnState>,
) -> Result<reqwest::RequestBuilder, ProviderError> {
    validate_context_lineage(request)?;
    if projection.context_representation.is_none() {
        projection.context_representation = unknown_context_representation(request);
    }
    let encoded = request_compression::encode(
        bytes,
        request
            .provider_context
            .settings
            .get("request_compression")
            .map(String::as_str),
    )
    .map_err(|message| {
        provider_error(
            "invalid_request_compression",
            ProviderErrorCategory::InvalidRequest,
            message,
        )
    })?;
    projection.encoded_body_bytes = Some(encoded.bytes.len() as u64);
    if let Some(turn) = turn {
        turn.push(ProviderTurnEvent::RequestProjection { projection });
    }
    let mut builder = builder.header(reqwest::header::CONTENT_TYPE, "application/json");
    if encoded.gzip {
        builder = builder.header(reqwest::header::CONTENT_ENCODING, "gzip");
    }
    Ok(builder.body(encoded.bytes))
}

async fn send_chat_completion_request(
    client: &Client,
    settings: &Settings,
    api_key: &str,
    request: &ModelTurnRequest,
    model_id: &str,
    turn: Option<&TurnState>,
) -> Result<reqwest::Response, ProviderError> {
    let url = format!(
        "{}/chat/completions",
        settings.base_url.trim_end_matches('/')
    );
    let request_body = build_chat_completion_request(settings, request, model_id)?;
    diagnostics::record("adapted_request", &request_body);
    let bytes = encode_request_body(&request_body)?;
    let mut projection = openai_request_projection(
        settings,
        request,
        bytes.len() as u64,
        request_body.messages.len(),
    );
    projection.context_representation = request_body.context_representation;
    let builder = prepare_http_body(
        opencode_go::identify_request(client.post(url).bearer_auth(api_key), settings, request),
        bytes,
        request,
        projection,
        turn,
    )?;
    if let Some(turn) = turn {
        lock(&turn.timing).send();
    }
    let response = builder
        .send()
        .await
        .map_err(|error| reqwest_provider_error("request_failed", &error))?;
    if let Some(turn) = turn {
        lock(&turn.timing).headers();
    }
    let status = response.status();
    if !status.is_success() {
        let headers = response.headers().clone();
        let body = response.text().await.unwrap_or_default();
        return Err(error_from_status_and_headers_with_secrets(
            status.as_u16(),
            Some(&headers),
            &body,
            &[api_key],
        ));
    }
    Ok(response)
}

async fn send_responses_request(
    client: &Client,
    settings: &Settings,
    access_token: &str,
    request: &ModelTurnRequest,
    model_id: &str,
    turn: Option<&TurnState>,
) -> Result<reqwest::Response, ProviderError> {
    send_responses_request_to(
        client,
        settings,
        access_token,
        request,
        model_id,
        turn,
        &responses_endpoint(settings),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn send_responses_request_to(
    client: &Client,
    settings: &Settings,
    access_token: &str,
    request: &ModelTurnRequest,
    model_id: &str,
    turn: Option<&TurnState>,
    url: &str,
) -> Result<reqwest::Response, ProviderError> {
    let routing = turn.map(|turn| &turn.routing);
    let (request_body, context_representation) =
        build_responses_request_with_representation(settings, request, model_id)?;
    diagnostics::record("adapted_request", &request_body);
    let mut builder = client
        .post(url)
        .bearer_auth(access_token)
        .header("originator", "bcode")
        .header("User-Agent", "bcode/0.0.1")
        .header("accept", "text/event-stream")
        .header("session_id", request.session_id.to_string());
    if settings.dialect.uses_codex_request_shape() {
        builder = builder.header("OpenAI-Beta", "responses=experimental");
    }
    let scope = settings
        .dialect
        .uses_codex_request_shape()
        .then(|| turn_routing::Scope {
            session: request.session_id.to_string(),
            turn: request
                .metadata
                .get(bcode_model::APPLICATION_TURN_ID_METADATA_KEY)
                .cloned()
                .unwrap_or_else(|| request.turn_id.clone()),
            endpoint: url.to_string(),
            model: model_id.to_string(),
            profile: request.provider_context.auth_profile.clone(),
            account: match &settings.auth {
                AuthSettings::ChatGpt { account_id, .. } => account_id.clone(),
                _ => None,
            },
        });
    if let Some(token) = scope
        .as_ref()
        .and_then(|scope| routing.and_then(|routing| routing.get(scope)))
    {
        builder = builder.header(turn_routing::HEADER, token);
    }
    let bytes = encode_request_body(&request_body)?;
    let mut projection = openai_request_projection(
        settings,
        request,
        bytes.len() as u64,
        request_body
            .get("input")
            .and_then(serde_json::Value::as_array)
            .map_or(0, Vec::len),
    );
    projection.context_representation = context_representation;
    let builder = opencode_go::identify_request(builder, settings, request);
    let mut builder = prepare_http_body(builder, bytes, request, projection, turn)?;
    if let AuthSettings::ChatGpt {
        account_id: Some(account_id),
        ..
    } = &settings.auth
    {
        builder = builder.header("ChatGPT-Account-Id", account_id);
    }
    if let Some(turn) = turn {
        lock(&turn.timing).send();
    }
    let response = builder
        .send()
        .await
        .map_err(|error| reqwest_provider_error("request_failed", &error))?;
    if let Some(turn) = turn {
        lock(&turn.timing).headers();
    }
    let status = response.status();
    let headers = response.headers().clone();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        let mut secrets = settings.auth.active_secrets();
        if !access_token.trim().is_empty() && !secrets.contains(&access_token) {
            secrets.push(access_token);
        }
        return Err(error_from_status_and_headers_with_secrets(
            status.as_u16(),
            Some(&headers),
            &body,
            &secrets,
        ));
    }
    if let Err(mut error) =
        validate_stream_response_headers(status.as_u16(), &headers, settings.dialect)
    {
        enrich_unexpected_stream_response_error(&mut error, response).await;
        return Err(error);
    }
    if let (Some(routing), Some(scope), Some(token)) =
        (routing, scope, headers.get(turn_routing::HEADER))
    {
        routing.capture(scope, token);
    }
    Ok(response)
}

const MAX_UNEXPECTED_RESPONSE_BODY_BYTES: usize = 64 * 1024;

async fn enrich_unexpected_stream_response_error(
    error: &mut ProviderError,
    mut response: reqwest::Response,
) {
    error
        .diagnostic_context
        .insert("final_url".to_string(), diagnostic_url(response.url()));
    for (header, key) in [
        ("server", "response_server"),
        ("cf-ray", "cloudflare_ray"),
        ("x-oai-request-id", "openai_request_id"),
        ("content-length", "content_length"),
    ] {
        if let Some(value) = response
            .headers()
            .get(header)
            .and_then(|value| value.to_str().ok())
        {
            error
                .diagnostic_context
                .insert(key.to_string(), sanitize_provider_diagnostic(value));
        }
    }

    let mut body = Vec::new();
    let mut truncated = response
        .content_length()
        .is_some_and(|length| length > MAX_UNEXPECTED_RESPONSE_BODY_BYTES as u64);
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                let remaining = MAX_UNEXPECTED_RESPONSE_BODY_BYTES.saturating_sub(body.len());
                if remaining == 0 {
                    truncated = true;
                    break;
                }
                let copied = remaining.min(chunk.len());
                body.extend_from_slice(&chunk[..copied]);
                if copied < chunk.len() {
                    truncated = true;
                    break;
                }
            }
            Ok(None) => break,
            Err(read_error) => {
                error.diagnostic_context.insert(
                    "body_read_error".to_string(),
                    reqwest_transport_kind(&read_error).to_string(),
                );
                break;
            }
        }
    }
    error
        .diagnostic_context
        .insert("body_bytes_captured".to_string(), body.len().to_string());
    error
        .diagnostic_context
        .insert("body_fingerprint".to_string(), sha256_prefix(&body, 16));
    if truncated {
        error
            .diagnostic_context
            .insert("body_truncated".to_string(), "true".to_string());
    }
    if let Some(classification) = classify_unexpected_html_response(&body) {
        error
            .diagnostic_context
            .insert("html_response_kind".to_string(), classification.to_string());
    }
}

fn reqwest_transport_kind(error: &reqwest::Error) -> &'static str {
    if error.is_timeout() {
        "timeout"
    } else if error.is_connect() {
        "connect"
    } else if error.is_body() {
        "body"
    } else if error.is_decode() {
        "decode"
    } else if error.is_request() {
        "request"
    } else {
        "unknown"
    }
}

fn diagnostic_url(url: &reqwest::Url) -> String {
    let host = url.host_str().unwrap_or("unknown-host");
    format!("{}://{host}{}", url.scheme(), url.path())
}

fn classify_unexpected_html_response(body: &[u8]) -> Option<&'static str> {
    let body = String::from_utf8_lossy(body).to_ascii_lowercase();
    if body.contains("cf-chl-")
        || body.contains("challenge-platform")
        || body.contains("just a moment...")
    {
        return Some("cloudflare_challenge");
    }
    if body.contains("cloudflare access") || body.contains("/cdn-cgi/access/") {
        return Some("cloudflare_access");
    }
    if body.contains("cloudflare")
        && (body.contains("access denied")
            || body.contains("attention required")
            || body.contains("you have been blocked"))
    {
        return Some("cloudflare_block_page");
    }
    if body.contains("cloudflare") && (body.contains("gateway") || body.contains("zero trust")) {
        return Some("cloudflare_gateway_page");
    }
    if body.contains("<!doctype html") || body.contains("<html") {
        return Some("unclassified_html");
    }
    None
}

fn validate_stream_response_headers(
    status: u16,
    headers: &HeaderMap,
    dialect: OpenAiCompatibleDialect,
) -> Result<(), ProviderError> {
    let content_type = headers
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map_or_default(str::trim);
    if content_type.is_empty() && dialect.allows_missing_stream_content_type() {
        return Ok(());
    }
    if content_type
        .split(';')
        .next()
        .is_some_and(|media_type| media_type.eq_ignore_ascii_case("text/event-stream"))
    {
        return Ok(());
    }
    let mut error = provider_error(
        "unexpected_stream_response",
        ProviderErrorCategory::ProviderInternal,
        if content_type.is_empty() {
            "provider returned a successful response without an event-stream content type"
                .to_string()
        } else {
            format!(
                "provider returned a successful response with unexpected content type {content_type}"
            )
        },
    );
    error.retryable = false;
    error.diagnostic_context = BTreeMap::from([
        ("http_status".to_string(), status.to_string()),
        (
            "content_type".to_string(),
            if content_type.is_empty() {
                "missing".to_string()
            } else {
                sanitize_provider_diagnostic(content_type)
            },
        ),
    ]);
    error.request_id = openai_request_id(headers);
    error.sources.push(ProviderErrorSource {
        source: "openai_api".to_string(),
        code: Some("unexpected_stream_response".to_string()),
        message: None,
    });
    Err(error)
}

fn incomplete_provider_stream_error(
    response: &reqwest::Response,
    buffered_bytes: usize,
) -> ProviderError {
    let mut error = provider_error(
        "incomplete_provider_stream",
        ProviderErrorCategory::Network,
        "provider response stream ended before a terminal event",
    );
    error.diagnostic_context = BTreeMap::from([
        ("buffered_bytes".to_string(), buffered_bytes.to_string()),
        (
            "content_type".to_string(),
            response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .map_or_else(|| "missing".to_string(), sanitize_provider_diagnostic),
        ),
        (
            "http_status".to_string(),
            response.status().as_u16().to_string(),
        ),
    ]);
    error.request_id = openai_request_id(response.headers());
    error.sources.push(ProviderErrorSource {
        source: "openai_stream".to_string(),
        code: Some("unexpected_eof".to_string()),
        message: None,
    });
    error
}

/// Outcome of the last line of a stream that ended without a line terminator.
///
/// `None` when that line did not end the response, which includes a line that was itself cut off.
fn final_line_outcome(
    result: Result<StreamOutcome, ProviderError>,
) -> Result<Option<StreamOutcome>, ProviderError> {
    match result {
        Ok(outcome) => Ok(outcome.is_provider_terminal().then_some(outcome)),
        Err(error) if error.code == "stream_decode_failed" => Ok(None),
        Err(error) => Err(error),
    }
}

async fn read_stream_events(
    mut response: reqwest::Response,
    turn: &TurnState,
    request: &ModelTurnRequest,
    recorder: ReplayRecorder,
) -> Result<StreamOutcome, ProviderError> {
    let name_map = projected_tool_name_map(request, OpenAiCompatibleDialect::ChatCompletions)?;
    let mut lines = StreamLineDecoder::default();
    let mut stream = ChatStream::new(turn, &name_map).recording(recorder);
    loop {
        if turn.is_cancelled() {
            return Ok(StreamOutcome::Cancelled);
        }
        tokio::select! {
            chunk = response.chunk() => {
                let outcome = match chunk {
                    Ok(Some(chunk)) => {
                        lock(&turn.timing).chunk(chunk.len());
                        lines.push(&chunk);
                        stream.process_lines(&mut lines)?
                    }
                    Ok(None) => {
                        let buffered_bytes = lines.buffered_bytes();
                        lines.finish();
                        match final_line_outcome(stream.process_lines(&mut lines))? {
                            Some(outcome) => outcome,
                            // Not every compatible server sends `[DONE]`.
                            None if stream.finish_reason.is_some() => stream.finish()?,
                            None => {
                                return Err(incomplete_provider_stream_error(
                                    &response,
                                    buffered_bytes,
                                ));
                            }
                        }
                    }
                    Err(error) => return Err(stream_read_error(&error)),
                };
                if outcome.is_provider_terminal() {
                    lock(&turn.timing).stream_terminal();
                    return Ok(outcome);
                }
            }
            () = turn.cancelled() => return Ok(StreamOutcome::Cancelled),
        }
    }
}

async fn read_responses_stream_events(
    mut response: reqwest::Response,
    turn: &TurnState,
    request: &ModelTurnRequest,
    settings: &Settings,
) -> Result<StreamOutcome, ProviderError> {
    let dialect = settings.dialect;
    let mut lines = StreamLineDecoder::default();
    let name_map = projected_tool_name_map(request, dialect)?;
    let mut tool_calls = BTreeMap::new();
    let mut reasoning_items = BTreeMap::new();
    let mut saw_tool_call = false;
    let suppress_provider_reuse_state = request
        .metadata
        .contains_key("suppress_provider_reuse_state");
    let context_format =
        context_compaction::openai_context_format(&settings_for_context(&request.provider_context));
    let processor = ResponsesStreamProcessor {
        sink: TurnEventSink(turn),
        dialect,
        context_format,
        name_map: &name_map,
        suppress_provider_reuse_state,
        previous_provider_state: OpenAiProviderState::from_request(request),
        uses_previous_response: responses_previous_response_id(settings, request).is_some(),
        instructions_digest: responses_continuation_digest(settings, request),
        saw_assistant_text: std::cell::Cell::new(false),
        saw_refusal: std::cell::Cell::new(false),
        completed_compaction_items: std::cell::RefCell::new(BTreeSet::new()),
    };
    loop {
        if turn.is_cancelled() {
            return Ok(StreamOutcome::Cancelled);
        }
        tokio::select! {
            chunk = response.chunk() => {
                let chunk = chunk.map_err(|error| stream_read_error(&error))?;
                let buffered_bytes = lines.buffered_bytes();
                if let Some(chunk) = &chunk {
                    lock(&turn.timing).chunk(chunk.len());
                    lines.push(chunk);
                } else {
                    lines.finish();
                }
                let result = process_responses_stream_lines(
                    &mut lines,
                    &processor,
                    &mut tool_calls,
                    &mut reasoning_items,
                    &mut saw_tool_call,
                );
                let outcome = if chunk.is_some() {
                    result?
                } else {
                    final_line_outcome(result)?.ok_or_else(|| {
                        incomplete_provider_stream_error(&response, buffered_bytes)
                    })?
                };
                if outcome.is_provider_terminal() {
                    lock(&turn.timing).stream_terminal();
                    return Ok(outcome);
                }
            }
            () = turn.cancelled() => return Ok(StreamOutcome::Cancelled),
        }
    }
}

struct ResponsesStreamProcessor<'a> {
    sink: TurnEventSink<'a>,
    dialect: OpenAiCompatibleDialect,
    context_format: ProviderContextFormat,
    name_map: &'a BTreeMap<String, String>,
    suppress_provider_reuse_state: bool,
    /// Replayable reasoning state the request carried, advanced when the response completes.
    previous_provider_state: OpenAiProviderState,
    uses_previous_response: bool,
    /// Digest of the request's instructions, for an endpoint that can only continue the response
    /// with the same ones. A continued request had them in common with the whole conversation.
    instructions_digest: Option<String>,
    saw_assistant_text: std::cell::Cell<bool>,
    saw_refusal: std::cell::Cell<bool>,
    completed_compaction_items: std::cell::RefCell<BTreeSet<(u32, String)>>,
}

fn process_responses_stream_lines(
    lines: &mut StreamLineDecoder,
    processor: &ResponsesStreamProcessor<'_>,
    tool_calls: &mut BTreeMap<u32, ToolCallAccumulator>,
    reasoning_items: &mut BTreeMap<u32, ReasoningItemAccumulator>,
    saw_tool_call: &mut bool,
) -> Result<StreamOutcome, ProviderError> {
    while let Some(line) = lines.next_line()? {
        let outcome = process_responses_stream_line(
            &line,
            processor,
            tool_calls,
            reasoning_items,
            saw_tool_call,
        )?;
        if outcome.is_provider_terminal() {
            return Ok(outcome);
        }
    }
    Ok(StreamOutcome::Cancelled)
}

fn empty_provider_response_error(terminal_event: &str) -> ProviderError {
    let mut error = provider_error(
        "empty_provider_response",
        ProviderErrorCategory::ProviderInternal,
        "provider reported successful completion without assistant output or a tool call",
    );
    error.retryable = false;
    error.diagnostic_context =
        BTreeMap::from([("terminal_event".to_string(), terminal_event.to_string())]);
    error.sources.push(ProviderErrorSource {
        source: "openai_stream".to_string(),
        code: Some("empty_completion".to_string()),
        message: None,
    });
    error
}

#[allow(clippy::too_many_lines)]
fn process_responses_stream_line(
    line: &str,
    processor: &ResponsesStreamProcessor<'_>,
    tool_calls: &mut BTreeMap<u32, ToolCallAccumulator>,
    reasoning_items: &mut BTreeMap<u32, ReasoningItemAccumulator>,
    saw_tool_call: &mut bool,
) -> Result<StreamOutcome, ProviderError> {
    diagnostics::stream_line(line);
    if let Some(data) = stream_line_data(line)
        && data != "[DONE]"
    {
        processor.sink.0.observe_usage(data);
    }
    let event = match classify_responses_stream_line(line)? {
        ResponsesStreamLine::Ignored => return Ok(StreamOutcome::Cancelled),
        ResponsesStreamLine::Done => {
            if *saw_tool_call {
                finish_tool_calls(
                    &processor.sink,
                    tool_calls,
                    processor.name_map,
                    processor.dialect,
                )?;
                return Ok(StreamOutcome::ToolCall);
            }
            if processor.saw_refusal.get() {
                return Ok(StreamOutcome::Refusal);
            }
            if !processor.saw_assistant_text.get() && reasoning_items.is_empty() {
                return Err(empty_provider_response_error("done_marker"));
            }
            return Ok(StreamOutcome::Finished);
        }
        ResponsesStreamLine::Event(event) => event,
    };
    let event_type = responses_event_type(&event);
    if matches!(
        event_type,
        "response.completed" | "response.done" | "response.incomplete" | "response.failed"
    ) && let Some(usage) = processor.sink.0.finish_usage(true)
        && !processor.uses_previous_response
        && let Some(tokens) = usage.input_tokens
    {
        processor
            .sink
            .push(ProviderTurnEvent::ExactRequestInputTokens {
                tokens: bcode_model::ExactRequestInputTokens::new(u64::from(tokens)),
            });
    }
    match event_type {
        "response.output_text.delta" | "response.refusal.delta" => {
            if event_type == "response.refusal.delta" {
                processor.saw_refusal.set(true);
            }
            if let Some(delta) = responses_text_delta(&event) {
                processor.sink.push(ProviderTurnEvent::TextDelta {
                    text: delta.to_string(),
                });
                processor.saw_assistant_text.set(true);
            }
        }
        "response.reasoning_summary_text.delta" => process_responses_reasoning_delta(
            &event,
            &processor.sink,
            reasoning_items,
            bcode_session_models::ReasoningContentKind::Summary,
        ),
        "response.reasoning_text.delta" => process_responses_reasoning_delta(
            &event,
            &processor.sink,
            reasoning_items,
            bcode_session_models::ReasoningContentKind::Raw,
        ),
        "response.reasoning_summary_text.done" => process_responses_reasoning_done(
            &event,
            &processor.sink,
            reasoning_items,
            bcode_session_models::ReasoningContentKind::Summary,
        ),
        "response.reasoning_text.done" => process_responses_reasoning_done(
            &event,
            &processor.sink,
            reasoning_items,
            bcode_session_models::ReasoningContentKind::Raw,
        ),
        "response.reasoning_summary_part.added" => {
            let output_index = reasoning_output_index(&event, reasoning_items);
            let item = reasoning_items.entry(output_index).or_default();
            if item.id.is_none()
                && let Some(item_id) = event.get("item_id").and_then(serde_json::Value::as_str)
            {
                item.id = Some(item_id.to_owned());
            }
            ensure_reasoning_activity_started(&processor.sink, output_index, item);
        }
        "response.reasoning_summary_part.done" => {
            let output_index = reasoning_output_index(&event, reasoning_items);
            let part_index = event
                .get("summary_index")
                .and_then(serde_json::Value::as_u64)
                .and_then(|index| u32::try_from(index).ok())
                .unwrap_or(0);
            let item = reasoning_items.entry(output_index).or_default();
            if item.id.is_none()
                && let Some(item_id) = event.get("item_id").and_then(serde_json::Value::as_str)
            {
                item.id = Some(item_id.to_owned());
            }
            ensure_reasoning_activity_started(&processor.sink, output_index, item);
            if let Some(text) = item.summary.get(&part_index).cloned() {
                processor.sink.push(ProviderTurnEvent::ReasoningActivity {
                    event: bcode_session_models::ReasoningActivityEvent::PartCompleted {
                        activity_id: item.activity_id(output_index),
                        activity_order: output_index,
                        part_id: format!("summary-{part_index}"),
                        kind: bcode_session_models::ReasoningContentKind::Summary,
                        role: bcode_session_models::ReasoningContentRole::Milestone,
                        part_order: part_index,
                        text,
                    },
                });
            }
        }
        "response.output_item.added" => {
            process_responses_output_item(
                &event,
                &processor.sink,
                tool_calls,
                saw_tool_call,
                &|name| original_tool_name(name, processor.name_map),
            );
            process_responses_reasoning_output_item(
                &event,
                &processor.sink,
                reasoning_items,
                false,
            );
        }
        "response.output_item.done" => {
            process_responses_output_item(
                &event,
                &processor.sink,
                tool_calls,
                saw_tool_call,
                &|name| original_tool_name(name, processor.name_map),
            );
            if responses_output_item_is_refusal(&event) {
                processor.saw_refusal.set(true);
            }
            if !processor.saw_assistant_text.get()
                && let Some(text) = responses_output_item_text(&event)
            {
                processor.sink.push(ProviderTurnEvent::TextDelta { text });
                processor.saw_assistant_text.set(true);
            }
            process_responses_reasoning_output_item(&event, &processor.sink, reasoning_items, true);
            context_compaction::process_responses_compaction_output_item(
                &event,
                &processor.sink,
                &processor.context_format,
                &processor.completed_compaction_items,
            );
        }
        "response.function_call_arguments.delta" => {
            process_responses_function_arguments_delta(&event, &processor.sink, tool_calls);
        }
        "response.function_call_arguments.done" => {
            process_responses_function_arguments_done(&event, tool_calls);
        }
        "response.completed" | "response.done" => {
            let outcome = if *saw_tool_call {
                finish_tool_calls(
                    &processor.sink,
                    tool_calls,
                    processor.name_map,
                    processor.dialect,
                )?;
                StreamOutcome::ToolCall
            } else if processor.saw_refusal.get() {
                StreamOutcome::Refusal
            } else if processor.saw_assistant_text.get() || !reasoning_items.is_empty() {
                StreamOutcome::Finished
            } else {
                return Err(empty_provider_response_error(event_type));
            };
            push_responses_reuse_state(processor, &event, reasoning_items, tool_calls);
            return Ok(outcome);
        }
        "response.incomplete" => {
            if responses_incomplete_reason(&event) == "max_output_tokens" {
                push_responses_reuse_state(processor, &event, reasoning_items, tool_calls);
                return Ok(StreamOutcome::MaxTokens);
            }
            if responses_incomplete_reason(&event) == "content_filter" {
                push_content_filter_warning(processor.sink.0);
                return Ok(StreamOutcome::Refusal);
            }
            return Err(responses_incomplete_error(&event));
        }
        "response.failed" | "error" => {
            return Err(responses_failed_error(&event));
        }
        _ => {}
    }
    Ok(StreamOutcome::Cancelled)
}

fn responses_failed_error(event: &serde_json::Value) -> ProviderError {
    let response = event.get("response");
    let detail = event
        .get("error")
        .or_else(|| response.and_then(|response| response.get("error")));
    let message = detail
        .and_then(|error| error.get("message"))
        .and_then(serde_json::Value::as_str)
        .or_else(|| event.get("message").and_then(serde_json::Value::as_str))
        .unwrap_or("OpenAI Responses stream failed");
    let code = detail
        .and_then(|error| error.get("code").or_else(|| error.get("type")))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("responses_stream_failed");
    let error_type = detail
        .and_then(|error| error.get("type"))
        .and_then(serde_json::Value::as_str);
    let status = event
        .get("status")
        .or_else(|| event.get("status_code"))
        .and_then(serde_json::Value::as_u64)
        .and_then(|status| u16::try_from(status).ok())
        .unwrap_or(400);
    let mut error = provider_error(
        code,
        category_from_openai_error(status, code, error_type, message),
        message,
    );
    error.request_id = response
        .and_then(|response| response.get("id"))
        .and_then(serde_json::Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    error
        .diagnostic_context
        .insert("terminal_status".to_string(), "failed".to_string());
    if let Some(error_type) = error_type {
        error
            .diagnostic_context
            .insert("error_type".to_string(), error_type.to_string());
    }
    error.sources.push(ProviderErrorSource {
        source: "openai_responses_stream".to_string(),
        code: Some(code.to_string()),
        message: Some(message.to_string()),
    });
    if error.category == ProviderErrorCategory::RateLimit
        || error.category == ProviderErrorCategory::Overloaded
    {
        error.retry = retry_hint_from_json_value(event).map(Box::new);
    }
    error
}

fn responses_incomplete_error(event: &serde_json::Value) -> ProviderError {
    let response = event.get("response").unwrap_or(event);
    let reason = responses_incomplete_reason(event);
    let message = format!("OpenAI Responses API returned an incomplete response ({reason})");
    let mut error = provider_error(
        reason,
        category_from_openai_error(400, reason, None, &message),
        message,
    );
    error.retryable = false;
    error.request_id = response
        .get("id")
        .and_then(serde_json::Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    error
        .diagnostic_context
        .insert("terminal_status".to_string(), "incomplete".to_string());
    error
        .diagnostic_context
        .insert("incomplete_reason".to_string(), reason.to_string());
    error.sources.push(ProviderErrorSource {
        source: "openai_responses_stream".to_string(),
        code: Some(reason.to_string()),
        message: None,
    });
    error
}

/// Report what a later request needs to continue the response that `event` ends.
fn push_responses_reuse_state(
    processor: &ResponsesStreamProcessor<'_>,
    event: &serde_json::Value,
    reasoning_items: &BTreeMap<u32, ReasoningItemAccumulator>,
    tool_calls: &BTreeMap<u32, ToolCallAccumulator>,
) {
    if processor.suppress_provider_reuse_state {
        return;
    }
    let response_id = event
        .get("response")
        .and_then(|response| response.get("id"))
        .and_then(serde_json::Value::as_str)
        .filter(|_| processor.dialect.supports_previous_response_id());
    if let Some(response_id) = response_id {
        processor.sink.push(ProviderTurnEvent::ProviderMetadata {
            metadata: bcode_model::ProviderMetadata {
                key: "provider_response_id".to_string(),
                value: response_id.to_string(),
            },
        });
    }
    push_responses_provider_state(processor, response_id, reasoning_items, tool_calls);
}

fn push_responses_provider_state(
    processor: &ResponsesStreamProcessor<'_>,
    response_id: Option<&str>,
    reasoning_items: &BTreeMap<u32, ReasoningItemAccumulator>,
    tool_calls: &BTreeMap<u32, ToolCallAccumulator>,
) {
    let response_items = reasoning_items
        .iter()
        .filter_map(|(output_index, item)| {
            Some(OpenAiReasoningStateItem {
                id: item.id.clone()?,
                summary: item.summary.values().cloned().collect(),
                encrypted_content: item.encrypted_content.clone()?,
                anchor_call_id: output_index.checked_add(1).and_then(|next| {
                    tool_calls
                        .range(next..)
                        .find_map(|(_, call)| call.id.clone())
                }),
            })
        })
        .filter(|item| !item.id.is_empty() && !item.encrypted_content.is_empty())
        .collect::<Vec<_>>();
    let instructions_origin =
        response_id
            .zip(processor.instructions_digest.as_ref())
            .map(|(response_id, digest)| InstructionsOrigin {
                response_id: response_id.to_string(),
                instructions_digest: digest.clone(),
            });
    let state = if processor
        .dialect
        .responses_request_capabilities()
        .replays_provider_reasoning_items
    {
        OpenAiProviderState::advanced(&processor.previous_provider_state, response_items)
    } else {
        OpenAiProviderState {
            reasoning_items: response_items,
            instructions_origin,
        }
    };
    // An empty state still replaces a previous one so superseded unanchored items stop replaying.
    if state.reasoning_items.is_empty()
        && state.instructions_origin.is_none()
        && processor.previous_provider_state.reasoning_items.is_empty()
    {
        return;
    }
    if let Ok(value) = serde_json::to_string(&state) {
        processor.sink.push(ProviderTurnEvent::ProviderMetadata {
            metadata: bcode_model::ProviderMetadata {
                key: "provider_state".to_string(),
                value,
            },
        });
    }
}

/// Decoding state of one streamed Chat Completions response.
struct ChatStream<'a> {
    turn: &'a TurnState,
    name_map: &'a BTreeMap<String, String>,
    tool_calls: ChatToolCalls,
    /// The first terminal reason the server reported. The response still goes on until `[DONE]`,
    /// because the usage follows the reason.
    finish_reason: Option<String>,
    saw_refusal: bool,
    reasoning: ReasoningStream,
    recorder: ReplayRecorder,
}

impl<'a> ChatStream<'a> {
    fn new(turn: &'a TurnState, name_map: &'a BTreeMap<String, String>) -> Self {
        Self {
            turn,
            name_map,
            tool_calls: ChatToolCalls::new(),
            finish_reason: None,
            saw_refusal: false,
            reasoning: ReasoningStream::default(),
            recorder: ReplayRecorder::default(),
        }
    }

    /// Record the response's reasoning for the next request.
    fn recording(mut self, recorder: ReplayRecorder) -> Self {
        self.recorder = recorder;
        self
    }

    fn process_lines(
        &mut self,
        lines: &mut StreamLineDecoder,
    ) -> Result<StreamOutcome, ProviderError> {
        while let Some(line) = lines.next_line()? {
            let outcome = self.process_line(&line)?;
            if outcome.is_provider_terminal() {
                return Ok(outcome);
            }
        }
        Ok(StreamOutcome::Cancelled)
    }

    fn process_line(&mut self, line: &str) -> Result<StreamOutcome, ProviderError> {
        diagnostics::stream_line(line);
        let Some(data) = stream_line_data(line) else {
            return Ok(StreamOutcome::Cancelled);
        };
        if data == "[DONE]" {
            return self.finish();
        }
        let decode_error = |error: serde_json::Error| stream_decode_failed(&error.to_string());
        let value = serde_json::from_str::<serde_json::Value>(data).map_err(decode_error)?;
        // Some providers (including certain error cases on xAI/OpenAI-compatible)
        // return error payloads as the first data chunk even on 2xx.
        if let Some(error) = chat_stream_error(&value) {
            return Err(error);
        }
        self.turn.observe_usage(data);
        let chunk = serde_json::from_value::<ChatCompletionChunk>(value).map_err(decode_error)?;
        if let Some(usage) = self.turn.finish_usage(false)
            && let Some(tokens) = usage.input_tokens
        {
            self.turn.push(ProviderTurnEvent::ExactRequestInputTokens {
                tokens: bcode_model::ExactRequestInputTokens::new(u64::from(tokens)),
            });
        }
        for choice in chunk.choices.unwrap_or_default() {
            if let Some(delta) = choice.delta {
                self.process_delta(delta);
            }
            if self.finish_reason.is_none() {
                self.finish_reason = choice.finish_reason.filter(|reason| !reason.is_empty());
            }
        }
        Ok(StreamOutcome::Cancelled)
    }

    fn process_delta(&mut self, mut delta: ChatChunkDelta) {
        let refusal = delta.refusal.take().filter(|refusal| !refusal.is_empty());
        self.saw_refusal |= refusal.is_some();
        if let Some(text) = delta.take_reasoning() {
            self.recorder.reasoning(&text);
            self.reasoning.delta(self.turn, text);
        }
        for text in delta.content.into_iter().chain(refusal) {
            if !text.is_empty() {
                self.reasoning.finish(self.turn);
                self.recorder.text(&text);
                self.turn.push(ProviderTurnEvent::TextDelta { text });
            }
        }
        let tool_calls = delta.tool_calls.unwrap_or_default();
        if !tool_calls.is_empty() {
            self.reasoning.finish(self.turn);
        }
        self.tool_calls
            .process_deltas(self.turn, &tool_calls, self.name_map);
    }

    /// End the response, once, with the outcome its terminal reason and content mean.
    ///
    /// Tool calls finish here whatever the reason is called, except where it says that the output
    /// was cut off: such a call can look complete and still lack a part of its arguments.
    fn finish(&mut self) -> Result<StreamOutcome, ProviderError> {
        self.reasoning.finish(self.turn);
        match self.finish_reason.as_deref() {
            Some("length" | "max_tokens" | "model_length") => {
                // The transcript keeps cut-off text, but no call that was cut off.
                if self.tool_calls.calls.is_empty() {
                    self.recorder.finish(self.turn, &self.tool_calls.calls);
                }
                return Ok(StreamOutcome::MaxTokens);
            }
            Some("content_filter") => {
                push_content_filter_warning(self.turn);
                return Ok(StreamOutcome::Refusal);
            }
            Some("error") => {
                let mut error = provider_error(
                    "provider_generation_failed",
                    ProviderErrorCategory::ProviderInternal,
                    "provider ended the response with an error",
                );
                error.retryable = false;
                return Err(error);
            }
            _ => {}
        }
        let tool_calls = &mut self.tool_calls.calls;
        tool_calls.retain(|_, call| {
            call.id.is_some() || call.name.is_some() || !call.arguments.is_empty()
        });
        if !tool_calls.is_empty() {
            for call in tool_calls.values_mut() {
                if call.id.is_none() && call.name.is_some() {
                    call.id = Some(generated_tool_call_id()?);
                    report_tool_call_progress(self.turn, call, self.name_map);
                }
            }
            finish_tool_calls(
                &TurnEventSink(self.turn),
                tool_calls,
                self.name_map,
                OpenAiCompatibleDialect::ChatCompletions,
            )?;
            self.recorder.finish(self.turn, tool_calls);
            return Ok(StreamOutcome::ToolCall);
        }
        self.recorder.finish(self.turn, tool_calls);
        Ok(if self.finish_reason.as_deref() == Some("tool_calls") {
            StreamOutcome::ToolCall
        } else if self.saw_refusal {
            StreamOutcome::Refusal
        } else {
            StreamOutcome::Finished
        })
    }
}

fn push_content_filter_warning(turn: &TurnState) {
    turn.push(ProviderTurnEvent::Warning {
        message: "the provider's content filter stopped this answer; it can be incomplete"
            .to_string(),
    });
}

/// The error a Chat Completions stream payload reports, if it reports one.
fn chat_stream_error(value: &serde_json::Value) -> Option<ProviderError> {
    let error = match value.get("error") {
        Some(serde_json::Value::String(message)) if !message.is_empty() => value.get("error"),
        Some(serde_json::Value::Object(fields)) if !fields.is_empty() => value.get("error"),
        _ if value.get("object").and_then(serde_json::Value::as_str) == Some("error") => {
            Some(value)
        }
        _ => None,
    }?;
    let message = error
        .as_str()
        .or_else(|| error.get("message").and_then(serde_json::Value::as_str))
        .unwrap_or("provider reported an error without a message");
    let error_type = error.get("type").and_then(serde_json::Value::as_str);
    // Compatible servers send the HTTP status of the failed upstream request as a number.
    let numeric_code = error.get("code").and_then(serde_json::Value::as_u64);
    let status = numeric_code
        .and_then(|code| u16::try_from(code).ok())
        .filter(|code| (400..=599).contains(code))
        .unwrap_or(400);
    let code = error
        .get("code")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .or_else(|| numeric_code.map(|code| code.to_string()))
        .or_else(|| error_type.map(str::to_string))
        .unwrap_or_else(|| "api_error".to_string());
    let category = category_from_openai_error(status, &code, error_type, message);
    let sanitized = sanitize_provider_diagnostic(message);
    let mut error = provider_error(code, category, sanitized.clone());
    error.provider_message = Some(sanitized);
    if status == 402 || is_credit_exhaustion_error(&error.code, message) {
        error.retryable = false;
    }
    Some(error)
}

fn openai_usage_context(request: &ModelTurnRequest) -> OpenAiUsageContext {
    let options = request
        .provider_context
        .extension::<OpenAiResponsesRequestOptions>()
        .ok()
        .flatten();
    OpenAiUsageContext {
        service_tier: options
            .as_ref()
            .and_then(|options| options.service_tier)
            .and_then(|tier| match tier {
                // Auto/priority/flex/ultrafast are requests, not confirmation of the billed tier.
                OpenAiServiceTier::Default => Some("standard".to_owned()),
                OpenAiServiceTier::Auto
                | OpenAiServiceTier::Flex
                | OpenAiServiceTier::Priority
                | OpenAiServiceTier::Ultrafast => None,
            }),
        prompt_cache_retention: options
            .filter(|_| request.prompt_cache.mode.is_enabled())
            .and_then(|options| options.prompt_cache_retention)
            .map(|retention| match retention {
                OpenAiPromptCacheRetention::InMemory => "in_memory",
                OpenAiPromptCacheRetention::TwentyFourHours => "24h",
            })
            .map(str::to_string),
        model: Some(request.model_id.clone()),
    }
}

#[cfg(test)]
fn normalize_original_usage(
    original: &bcode_session_models::OriginalUsage,
) -> Result<TokenUsage, String> {
    bcode_model_provider_runtime::normalize_registered_usage(
        PROVIDER_ID,
        usage_decoders(),
        original,
    )
}

fn usage_decoders() -> &'static [&'static dyn bcode_model::UsageDecoder] {
    &[
        &bcode_openai_responses::ResponsesUsageDialect::OpenAi,
        &bcode_openai_responses::ResponsesUsageDialect::ChatCompletions,
    ]
}

#[cfg(test)]
fn normalize_usage_with_context(
    usage: OpenAiUsage,
    _dialect: OpenAiCompatibleDialect,
    context: OpenAiUsageContext,
) -> TokenUsage {
    bcode_openai_responses::usage::normalize_usage(usage, context)
}

#[cfg(test)]
fn token_usage_from_openai_usage(
    usage: OpenAiUsage,
    dialect: OpenAiCompatibleDialect,
) -> TokenUsage {
    normalize_usage_with_context(usage, dialect, OpenAiUsageContext::default())
}

#[cfg(test)]
fn openai_usage_from_responses_event(event: &serde_json::Value) -> Option<OpenAiUsage> {
    let usage = event
        .get("response")
        .and_then(|response| response.get("usage"))
        .or_else(|| event.get("usage"))?;
    let mut usage: OpenAiUsage = serde_json::from_value(usage.clone()).ok()?;
    if let Some(tier) = event
        .get("response")
        .unwrap_or(event)
        .get("service_tier")
        .and_then(serde_json::Value::as_str)
    {
        usage.service_tier = Some(tier.to_owned());
    }
    Some(usage)
}

#[cfg(test)]
fn token_usage_from_responses_event(
    event: &serde_json::Value,
    dialect: OpenAiCompatibleDialect,
) -> Option<TokenUsage> {
    openai_usage_from_responses_event(event)
        .map(|usage| token_usage_from_openai_usage(usage, dialect))
}

/// The tool calls of one Chat Completions response, in the order in which they started.
///
/// The `index` of a delta does not identify its call by itself: some servers leave it out, and some
/// number every parallel call 0.
struct ChatToolCalls {
    calls: BTreeMap<u32, ToolCallAccumulator>,
    /// The `index` each call started with, by the key of the call.
    indexes: BTreeMap<u32, Option<u32>>,
}

impl ChatToolCalls {
    const fn new() -> Self {
        Self {
            calls: BTreeMap::new(),
            indexes: BTreeMap::new(),
        }
    }

    /// Apply the `tool_calls` array of one chunk.
    fn process_deltas(
        &mut self,
        turn: &TurnState,
        deltas: &[ChatDeltaToolCall],
        name_map: &BTreeMap<String, String>,
    ) {
        let mut named_in_array = BTreeSet::new();
        for delta in deltas {
            let delta = ToolCallFragment::new(delta);
            let key = self.key_for(&delta, &named_in_array);
            if delta.name.is_some() {
                named_in_array.insert(key);
            }
            let call = self.calls.entry(key).or_default();
            // Later deltas can repeat these fields, also as empty strings; the first values stay
            // valid because the call was already reported with them.
            if call.id.is_none() {
                call.id = delta.id.map(str::to_owned);
            }
            if call.name.is_none() {
                call.name = delta.name.map(str::to_owned);
            }
            call.arguments.push_str(delta.arguments);
            report_tool_call_progress(turn, call, name_map);
        }
    }

    /// Key of the call `delta` belongs to, which is a new one when the delta starts a call.
    ///
    /// Among the calls with the same `index`, or all calls when it has none, a delta continues the
    /// call with its id, or else the latest call.
    fn key_for(&mut self, delta: &ToolCallFragment<'_>, named_in_array: &BTreeSet<u32>) -> u32 {
        let candidates = || {
            self.calls.iter().rev().filter(|(key, _)| {
                delta.index.is_none() || self.indexes.get(key) == Some(&delta.index)
            })
        };
        let same_id =
            candidates().find(|(_, call)| delta.id.is_some() && call.id.as_deref() == delta.id);
        let continued = same_id.or_else(|| {
            candidates()
                .next()
                .filter(|(key, call)| !delta.starts_call_after(call, named_in_array.contains(key)))
        });
        if let Some((key, _)) = continued {
            return *key;
        }
        let key = self
            .calls
            .last_key_value()
            .map_or(0, |(latest, _)| latest.saturating_add(1));
        self.indexes.insert(key, delta.index);
        key
    }
}

/// The parts of one tool-call delta, without empty ids and names.
struct ToolCallFragment<'a> {
    index: Option<u32>,
    id: Option<&'a str>,
    name: Option<&'a str>,
    arguments: &'a str,
}

impl<'a> ToolCallFragment<'a> {
    fn new(delta: &'a ChatDeltaToolCall) -> Self {
        let function = delta.function.as_ref();
        Self {
            index: delta.index,
            id: delta.id.as_deref().filter(|id| !id.is_empty()),
            name: function
                .and_then(|function| function.name.as_deref())
                .filter(|name| !name.is_empty()),
            arguments: function
                .and_then(|function| function.arguments.as_deref())
                .unwrap_or_default(),
        }
    }

    /// Whether this delta starts another call instead of continuing `latest`, whose id it does not
    /// repeat. `same_array` says that the array of this delta already named `latest`.
    ///
    /// Only a delta with a name can start a call. A changed id alone does not, because some servers
    /// send a new id with every delta.
    fn starts_call_after(&self, latest: &ToolCallAccumulator, same_array: bool) -> bool {
        let Some(name) = self.name else {
            return false;
        };
        let no_arguments = latest.arguments.trim().is_empty();
        let complete_arguments =
            || serde_json::from_str::<serde::de::IgnoredAny>(&latest.arguments).is_ok();
        if same_array || latest.name.as_deref().is_some_and(|latest| latest != name) {
            return true;
        }
        if self.id.is_some() && latest.id.is_some() {
            return no_arguments || complete_arguments();
        }
        // The same name without another id can also be a repetition, unless the arguments of the
        // latest call are complete and more follow.
        latest.name.is_some()
            && !self.arguments.trim().is_empty()
            && !no_arguments
            && complete_arguments()
    }
}

/// Report the start of a call once its id and name are known, and its arguments not yet reported.
fn report_tool_call_progress(
    turn: &TurnState,
    call: &mut ToolCallAccumulator,
    name_map: &BTreeMap<String, String>,
) {
    let (Some(id), Some(name)) = (&call.id, &call.name) else {
        return;
    };
    if !call.started {
        turn.push(ProviderTurnEvent::ToolCallStarted {
            call_id: id.clone(),
            name: original_tool_name(name, name_map),
        });
        call.started = true;
    }
    if call.emitted_argument_bytes < call.arguments.len() {
        turn.push(ProviderTurnEvent::ToolCallDelta {
            call_id: id.clone(),
            delta: call.arguments[call.emitted_argument_bytes..].to_owned(),
        });
        call.emitted_argument_bytes = call.arguments.len();
    }
}

/// Id for a call of a server that sends none. The tool result has to name its call.
fn generated_tool_call_id() -> Result<String, ProviderError> {
    random_urlsafe(18)
        .map(|random| format!("call_{random}"))
        .map_err(|message| {
            provider_error(
                "tool_call_id_generation_failed",
                ProviderErrorCategory::ProviderInternal,
                message,
            )
        })
}

/// Error for a tool call that lacks a required field. The server repeats it for the same request.
fn incomplete_tool_call_error(code: &str, message: &str) -> ProviderError {
    let mut error = provider_error(code, ProviderErrorCategory::ProviderInternal, message);
    error.retryable = false;
    error
}

fn finish_tool_calls(
    sink: &impl ResponsesEventSink,
    tool_calls: &BTreeMap<u32, ToolCallAccumulator>,
    name_map: &BTreeMap<String, String>,
    dialect: OpenAiCompatibleDialect,
) -> Result<(), ProviderError> {
    for accumulator in tool_calls.values() {
        let id = accumulator.id.clone().ok_or_else(|| {
            incomplete_tool_call_error(
                "missing_tool_call_id",
                "provider emitted a tool call without an id",
            )
        })?;
        let provider_name = accumulator.name.clone().ok_or_else(|| {
            incomplete_tool_call_error(
                "missing_tool_call_name",
                "provider emitted a tool call without a function name",
            )
        })?;
        let name = original_tool_name(&provider_name, name_map);
        let arguments = parse_tool_arguments(&accumulator.arguments, &id, &name)?;
        sink.push(ProviderTurnEvent::ToolCallFinished {
            call: ToolCall {
                id,
                name: name.clone(),
                arguments: provider_arguments_to_bcode(&name, arguments, dialect),
            },
        });
    }
    Ok(())
}

fn provider_arguments_to_bcode(
    tool_name: &str,
    arguments: serde_json::Value,
    dialect: OpenAiCompatibleDialect,
) -> serde_json::Value {
    if dialect != OpenAiCompatibleDialect::ChatGptCodex || tool_name != "shell.run" {
        return arguments;
    }
    normalize_shell_run_arguments(arguments)
}

fn normalize_shell_run_arguments(arguments: serde_json::Value) -> serde_json::Value {
    let serde_json::Value::Object(mut object) = arguments else {
        return arguments;
    };
    if !object.contains_key("command")
        && let Some(command) = object.remove("cmd")
    {
        object.insert("command".to_string(), command);
    }
    if !object.contains_key("cwd")
        && let Some(cwd) = object.remove("workdir")
    {
        object.insert("cwd".to_string(), cwd);
    }
    if !object.contains_key("timeout_ms")
        && let Some(timeout) = object.remove("timeout")
    {
        object.insert("timeout_ms".to_string(), timeout_seconds_to_millis(timeout));
    }
    serde_json::Value::Object(object)
}

fn timeout_seconds_to_millis(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Number(number) => number
            .as_u64()
            .and_then(|seconds| seconds.checked_mul(1_000))
            .map_or(serde_json::Value::Number(number), |millis| {
                serde_json::Value::Number(serde_json::Number::from(millis))
            }),
        other => other,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResponsesInstructionStrategy {
    TopLevelInstructions,
}

struct ResponsesProjection {
    instructions: Option<String>,
    input: Vec<ResponsesInputItem>,
    context_representation: Option<bcode_model::RequestContextRepresentation>,
}

#[cfg(test)]
fn build_responses_request(
    settings: &Settings,
    request: &ModelTurnRequest,
    model_id: &str,
) -> Result<serde_json::Value, ProviderError> {
    build_responses_request_with_representation(settings, request, model_id).map(|(body, _)| body)
}

fn build_responses_request_with_representation(
    settings: &Settings,
    request: &ModelTurnRequest,
    model_id: &str,
) -> Result<
    (
        serde_json::Value,
        Option<bcode_model::RequestContextRepresentation>,
    ),
    ProviderError,
> {
    validate_context_lineage(request)?;
    let previous_response_id = responses_previous_response_id(settings, request);
    let capabilities = responses_request_capabilities(settings);
    let mut projection = responses_projection(
        request,
        responses_instruction_strategy(settings),
        capabilities.projects_reused_history && previous_response_id.is_some(),
        settings.dialect,
    );
    if previous_response_id.is_some()
        && !capabilities.accepts_instructions_with_previous_response_id
    {
        // The conversation began with the same instructions, see `responses_previous_response_id`.
        projection.instructions = None;
    }
    insert_provider_reasoning_state(&mut projection.input, settings.dialect, request);
    let typed_request = ResponsesRequest {
        model: model_id.to_string(),
        instructions: projection.instructions,
        input: projection.input,
        stream: true,
        store: responses_store_enabled(settings, request),
        previous_response_id,
        context_management: (context_compaction::supports_openai_context_compaction(
            settings.dialect,
            &settings.base_url,
            context_compaction::openai_context_compaction_opted_in(&request.provider_context),
        ))
        .then_some(request.context_management.compact_threshold)
        .flatten()
        .map(|compact_threshold| ResponsesContextManagement {
            r#type: "compaction",
            compact_threshold,
        })
        .into_iter()
        .collect(),
        tools: model_tools_to_responses_tools(request, settings.dialect)?,
        tool_choice: openai_tool_choice(request, true),
        parallel_tool_calls: if !request.tools.is_empty()
            && capabilities.supports_parallel_tool_calls
        {
            request.tool_call_policy.parallel
        } else {
            None
        },
        text: responses_text_options(settings, request)?,
        reasoning: responses_reasoning_options(settings, request),
        include: responses_include(settings.dialect.reasoning_request_shape(), request),
        prompt_cache_key: (capabilities.supports_prompt_cache_key
            && request.prompt_cache.mode.is_enabled())
        .then(|| request.session_id.to_string()),
        prompt_cache_options: None,
        temperature: request.parameters.temperature,
        max_output_tokens: capabilities
            .supports_max_output_tokens
            .then_some(request.parameters.max_output_tokens)
            .flatten(),
        top_p: request.parameters.top_p,
    };
    let mut body = serde_json::to_value(typed_request).map_err(|error| {
        provider_error(
            "request_encode_failed",
            ProviderErrorCategory::InvalidRequest,
            error.to_string(),
        )
    })?;
    apply_openai_typed_request_options(&mut body, &request.provider_context)?;
    merge_provider_request_options(&mut body, &request.provider_context.request)?;
    if !request.prompt_cache.mode.is_enabled() {
        remove_prompt_cache_options(&mut body);
    }
    Ok((body, projection.context_representation))
}

/// Remove everything that asks for prompt caching, whichever option set it.
///
/// A configured explicit cache mode stays, without its lifetime: a request in that mode that has
/// no breakpoint is how a caller opts out of the caching that newer models do on their own.
fn remove_prompt_cache_options(body: &mut serde_json::Value) {
    let Some(body) = body.as_object_mut() else {
        return;
    };
    body.remove("prompt_cache_key");
    body.remove("prompt_cache_retention");
    if let Some(options) = body.remove("prompt_cache_options")
        && options["mode"] == "explicit"
    {
        body.insert(
            "prompt_cache_options".to_string(),
            serde_json::json!({"mode": "explicit"}),
        );
    }
}

fn apply_openai_typed_request_options(
    body: &mut serde_json::Value,
    context: &ProviderRequestContext,
) -> Result<(), ProviderError> {
    let Some(options) = context
        .extension::<OpenAiResponsesRequestOptions>()
        .map_err(|error| {
            provider_error(
                "invalid_openai_request_extension",
                ProviderErrorCategory::InvalidRequest,
                error.to_string(),
            )
        })?
    else {
        return Ok(());
    };
    let value = serde_json::to_value(options).map_err(|error| {
        provider_error(
            "openai_request_extension_encode_failed",
            ProviderErrorCategory::ProviderInternal,
            error.to_string(),
        )
    })?;
    let Some(options) = value.as_object() else {
        return Err(provider_error(
            "invalid_openai_request_extension",
            ProviderErrorCategory::InvalidRequest,
            "OpenAI request extension is not an object",
        ));
    };
    let Some(body) = body.as_object_mut() else {
        return Err(provider_error(
            "invalid_provider_request",
            ProviderErrorCategory::InvalidRequest,
            "provider request body is not a JSON object",
        ));
    };
    body.extend(options.clone());
    Ok(())
}

fn openai_tool_choice(
    request: &ModelTurnRequest,
    responses_shape: bool,
) -> Option<serde_json::Value> {
    if request.tools.is_empty() && !responses_shape {
        return None;
    }
    Some(match &request.tool_call_policy.choice {
        bcode_model::ToolChoice::Auto => serde_json::Value::String("auto".to_string()),
        bcode_model::ToolChoice::None => serde_json::Value::String("none".to_string()),
        bcode_model::ToolChoice::Required => serde_json::Value::String("required".to_string()),
        bcode_model::ToolChoice::Tool { name } if responses_shape => serde_json::json!({
            "type": "function",
            "name": wire_tool_name(name)
        }),
        bcode_model::ToolChoice::Tool { name } => serde_json::json!({
            "type": "function",
            "function": { "name": wire_tool_name(name) }
        }),
    })
}

fn strict_openai_schema(schema: &serde_json::Value) -> Result<serde_json::Value, ProviderError> {
    bcode_openai_responses::strict_schema(schema).map_err(|error| {
        provider_error(
            "invalid_structured_output_schema",
            ProviderErrorCategory::InvalidRequest,
            error.to_string(),
        )
    })
}

fn provider_structured_output_schema(
    structured: &bcode_model::StructuredOutputRequest,
) -> Result<serde_json::Value, ProviderError> {
    if structured.strict {
        strict_openai_schema(&structured.schema)
    } else {
        Ok(structured.schema.clone())
    }
}

fn chat_response_format(
    request: &ModelTurnRequest,
) -> Result<Option<ChatResponseFormat>, ProviderError> {
    request
        .structured_output
        .as_ref()
        .map(|structured| {
            Ok(ChatResponseFormat {
                r#type: "json_schema",
                json_schema: Some(ChatResponseJsonSchema {
                    name: structured.name.clone(),
                    schema: provider_structured_output_schema(structured)?,
                    strict: structured.strict,
                }),
            })
        })
        .transpose()
}

fn responses_text_options(
    settings: &Settings,
    request: &ModelTurnRequest,
) -> Result<Option<ResponsesTextOptions>, ProviderError> {
    let format = request
        .structured_output
        .as_ref()
        .map(|structured| {
            Ok(ResponsesTextFormat {
                r#type: "json_schema",
                name: structured.name.clone(),
                schema: provider_structured_output_schema(structured)?,
                strict: structured.strict,
            })
        })
        .transpose()?;
    let verbosity = settings
        .dialect
        .responses_request_capabilities()
        .supports_text_verbosity
        .then_some("low");
    Ok(
        (format.is_some() || verbosity.is_some()).then_some(ResponsesTextOptions {
            format,
            verbosity: verbosity.unwrap_or("low"),
        }),
    )
}

fn responses_reasoning_options(
    settings: &Settings,
    request: &ModelTurnRequest,
) -> Option<ResponsesReasoningOptions> {
    let effort = request
        .parameters
        .reasoning_effort_value
        .clone()
        .or_else(|| {
            request
                .parameters
                .reasoning_effort
                .map(reasoning_effort_name)
        });
    let summary = request.parameters.reasoning_summary.clone().or_else(|| {
        settings
            .dialect
            .reasoning_request_shape()
            .default_summary
            .map(ToOwned::to_owned)
    });
    let context = settings
        .dialect
        .responses_request_capabilities()
        .supports_reasoning_context
        .then_some("current_turn");
    (effort.is_some() || summary.is_some() || context.is_some()).then_some(
        ResponsesReasoningOptions {
            effort,
            summary,
            context,
        },
    )
}

fn responses_include(
    shape: ReasoningRequestShape,
    request: &ModelTurnRequest,
) -> Vec<&'static str> {
    let mut include = Vec::new();
    include.extend_from_slice(shape.include_state);
    if request.parameters.reasoning_summary.is_some() {
        include.extend_from_slice(shape.include_summary);
    }
    include
}

fn reasoning_effort_name(effort: bcode_model::ReasoningEffort) -> String {
    match effort {
        bcode_model::ReasoningEffort::Low => "low",
        bcode_model::ReasoningEffort::Medium => "medium",
        bcode_model::ReasoningEffort::High => "high",
    }
    .to_string()
}

fn merge_provider_request_options(
    body: &mut serde_json::Value,
    request_options: &BTreeMap<String, bcode_model::ProviderRequestValue>,
) -> Result<(), ProviderError> {
    let Some(body_object) = body.as_object_mut() else {
        return Err(provider_error(
            "invalid_provider_request",
            ProviderErrorCategory::InvalidRequest,
            "provider request body is not a JSON object",
        ));
    };
    for (key, value) in request_options {
        if bcode_model::is_provider_extension_key(key) {
            continue;
        }
        if is_reserved_responses_request_key(key) {
            return Err(provider_error(
                "reserved_provider_request_option",
                ProviderErrorCategory::InvalidRequest,
                format!("provider request option '{key}' is reserved and cannot be overridden"),
            ));
        }
        body_object.insert(key.clone(), serde_json::Value::from(value.clone()));
    }
    Ok(())
}

fn is_reserved_responses_request_key(key: &str) -> bool {
    matches!(
        key,
        "model"
            | "input"
            | "messages"
            | "stream"
            | "tools"
            | "tool_choice"
            | "instructions"
            | "previous_response_id"
            | "service_tier"
            | "truncation"
            | "safety_identifier"
            | "prompt_cache_retention"
    )
}

const fn responses_instruction_strategy(_settings: &Settings) -> ResponsesInstructionStrategy {
    ResponsesInstructionStrategy::TopLevelInstructions
}

const fn responses_store_enabled(settings: &Settings, request: &ModelTurnRequest) -> bool {
    matches!(settings.dialect, OpenAiCompatibleDialect::ResponsesApi)
        && request.conversation_reuse.mode.is_enabled()
}

/// The stored response the request continues, if it can.
///
/// An endpoint that refuses `instructions` next to `previous_response_id` can only continue a
/// conversation that began with the instructions of this request. Any other request sends the
/// full history with its own instructions, which begins the conversation anew.
fn responses_previous_response_id(
    settings: &Settings,
    request: &ModelTurnRequest,
) -> Option<String> {
    if !settings.dialect.supports_previous_response_id()
        || !request.conversation_reuse.mode.is_enabled()
        || request
            .conversation_reuse
            .new_messages_start_index
            .is_none_or(|start| {
                usize::try_from(start).map_or(true, |start| start > request.messages.len())
            })
    {
        return None;
    }
    request
        .conversation_reuse
        .previous_provider_response_id
        .as_ref()
        .filter(|id| !id.trim().is_empty())
        .filter(|id| {
            responses_request_capabilities(settings).accepts_instructions_with_previous_response_id
                || OpenAiProviderState::from_request(request).instructions_origin
                    == Some(InstructionsOrigin {
                        response_id: (*id).clone(),
                        instructions_digest: responses_instructions_digest(
                            settings.dialect,
                            request,
                        ),
                    })
        })
        .cloned()
}

/// The digest a later request compares its instructions with, where the endpoint makes it matter.
fn responses_continuation_digest(
    settings: &Settings,
    request: &ModelTurnRequest,
) -> Option<String> {
    let capabilities = responses_request_capabilities(settings);
    (capabilities.supports_previous_response_id
        && !capabilities.accepts_instructions_with_previous_response_id)
        .then(|| responses_instructions_digest(settings.dialect, request))
}

/// The top-level instructions of a request.
fn responses_instructions(
    dialect: OpenAiCompatibleDialect,
    request: &ModelTurnRequest,
) -> Option<String> {
    if dialect == OpenAiCompatibleDialect::ChatGptCodex {
        request.system_prompt.clone()
    } else {
        response_instruction_bundle(request.system_prompt.as_deref(), &request.messages)
    }
}

fn responses_instructions_digest(
    dialect: OpenAiCompatibleDialect,
    request: &ModelTurnRequest,
) -> String {
    let instructions = responses_instructions(dialect, request).unwrap_or_default();
    sha256_prefix(instructions.as_bytes(), 64)
}

fn responses_projection(
    request: &ModelTurnRequest,
    strategy: ResponsesInstructionStrategy,
    project_reused_history: bool,
    dialect: OpenAiCompatibleDialect,
) -> ResponsesProjection {
    let (input, context_representation) =
        responses_input_with_representation(request, project_reused_history, dialect);
    // Continued requests send them too: a response does not pass its instructions on.
    let instructions = match strategy {
        ResponsesInstructionStrategy::TopLevelInstructions => {
            responses_instructions(dialect, request)
        }
    };
    ResponsesProjection {
        instructions,
        input,
        context_representation,
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct OpenAiProviderState {
    #[serde(default)]
    reasoning_items: Vec<OpenAiReasoningStateItem>,
    /// Kept only for endpoints that refuse `instructions` next to `previous_response_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    instructions_origin: Option<InstructionsOrigin>,
}

/// The instructions the stored conversation up to one response began with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct InstructionsOrigin {
    response_id: String,
    instructions_digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OpenAiReasoningStateItem {
    id: String,
    #[serde(default)]
    summary: Vec<String>,
    encrypted_content: String,
    /// Call id of the first function call the same response emitted after this item.
    ///
    /// Anchored items are replayed immediately before that call on every later request, so
    /// earlier input stays byte-identical as the conversation grows. Items without an anchor
    /// (a response that ended without a function call) are replayed only until the next
    /// response replaces them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    anchor_call_id: Option<String>,
}

/// Most anchored reasoning items one conversation retains for replay.
const MAX_RETAINED_REASONING_ITEMS: usize = 64;
/// Most encrypted reasoning bytes one conversation retains for replay.
const MAX_RETAINED_REASONING_BYTES: usize = 512 * 1024;

impl OpenAiProviderState {
    fn from_request(request: &ModelTurnRequest) -> Self {
        request
            .conversation_reuse
            .provider_state
            .as_ref()
            .and_then(|value| serde_json::from_value::<Self>(value.clone()).ok())
            .unwrap_or_default()
    }

    /// The state after a response: earlier anchored items stay in place, the response's items
    /// follow them, and unanchored items from the previous response are superseded.
    ///
    /// When the retained items exceed the bounds, the oldest are evicted down to half of each
    /// bound at once. Evicting changes the earliest replayed position, so doing it in bulk keeps
    /// such prefix breaks rare instead of recurring on every later response.
    fn advanced(previous: &Self, response_items: Vec<OpenAiReasoningStateItem>) -> Self {
        let mut retained = previous
            .reasoning_items
            .iter()
            .filter(|item| item.anchor_call_id.is_some())
            .filter(|item| !response_items.iter().any(|new| new.id == item.id))
            .cloned()
            .collect::<Vec<_>>();
        let total_bytes = |items: &[OpenAiReasoningStateItem], extra: usize| {
            items
                .iter()
                .map(|item| item.encrypted_content.len())
                .sum::<usize>()
                .saturating_add(extra)
        };
        let response_bytes = total_bytes(&response_items, 0);
        if retained.len() + response_items.len() > MAX_RETAINED_REASONING_ITEMS
            || total_bytes(&retained, response_bytes) > MAX_RETAINED_REASONING_BYTES
        {
            let mut evict = 0;
            while evict < retained.len()
                && (retained.len() - evict + response_items.len()
                    > MAX_RETAINED_REASONING_ITEMS / 2
                    || total_bytes(&retained[evict..], response_bytes)
                        > MAX_RETAINED_REASONING_BYTES / 2)
            {
                evict += 1;
            }
            retained.drain(..evict);
        }
        retained.extend(response_items);
        Self {
            reasoning_items: retained,
            instructions_origin: None,
        }
    }
}

fn has_provider_reasoning_state(
    dialect: OpenAiCompatibleDialect,
    request: &ModelTurnRequest,
) -> bool {
    if !dialect
        .responses_request_capabilities()
        .replays_provider_reasoning_items
    {
        return false;
    }
    request
        .conversation_reuse
        .provider_state
        .as_ref()
        .and_then(|value| serde_json::from_value::<OpenAiProviderState>(value.clone()).ok())
        .is_some_and(|state| {
            state
                .reasoning_items
                .iter()
                .any(|item| !item.id.is_empty() && !item.encrypted_content.is_empty())
        })
}

fn insert_provider_reasoning_state(
    input: &mut Vec<ResponsesInputItem>,
    dialect: OpenAiCompatibleDialect,
    request: &ModelTurnRequest,
) {
    if !dialect
        .responses_request_capabilities()
        .replays_provider_reasoning_items
    {
        return;
    }
    let state = OpenAiProviderState::from_request(request);
    let mut anchored = BTreeMap::<String, Vec<ResponsesInputItem>>::new();
    let mut unanchored = Vec::new();
    for item in state
        .reasoning_items
        .into_iter()
        .filter(|item| !item.id.is_empty() && !item.encrypted_content.is_empty())
    {
        let anchor = item.anchor_call_id.clone();
        let reasoning = ResponsesInputItem::Reasoning {
            id: item.id,
            summary: item
                .summary
                .into_iter()
                .filter(|text| !text.is_empty())
                .map(|text| ResponsesReasoningSummary::SummaryText { text })
                .collect(),
            encrypted_content: item.encrypted_content,
        };
        match anchor {
            Some(call_id) => anchored.entry(call_id).or_default().push(reasoning),
            None => unanchored.push(reasoning),
        }
    }
    if !anchored.is_empty() {
        // Each item returns to the position it held when the provider produced it: directly
        // before the function call that followed it. Items whose call is no longer projected
        // (compacted or omitted history) are not replayed.
        let mut placed = Vec::with_capacity(input.len() + anchored.len());
        for item in input.drain(..) {
            if let ResponsesInputItem::FunctionCall { call_id, .. } = &item
                && let Some(reasoning) = anchored.remove(call_id)
            {
                placed.extend(reasoning);
            }
            placed.push(item);
        }
        *input = placed;
    }
    if unanchored.is_empty() {
        return;
    }
    let insert_index = provider_reasoning_insert_index(input);
    input.splice(insert_index..insert_index, unanchored);
}

fn provider_reasoning_insert_index(input: &[ResponsesInputItem]) -> usize {
    // Request-only instruction messages must not hide the trailing tool exchange
    // when placing the provider's corresponding reasoning item.
    let conversation_end = input
        .iter()
        .rposition(
            |item| !matches!(item, ResponsesInputItem::Message { role, .. } if role == "developer"),
        )
        .map_or(0, |index| index + 1);
    let input = &input[..conversation_end];
    if input.is_empty() {
        return 0;
    }
    let trailing_tool_protocol_start = input
        .iter()
        .rposition(|item| {
            !matches!(
                item,
                ResponsesInputItem::FunctionCall { .. }
                    | ResponsesInputItem::FunctionCallOutput { .. }
            )
        })
        .map_or(0, |index| index.saturating_add(1));
    if trailing_tool_protocol_start < input.len() {
        return trailing_tool_protocol_start;
    }
    input.len().saturating_sub(1)
}

#[cfg(test)]
fn model_messages_to_responses_input(
    request: &ModelTurnRequest,
    project_reused_history: bool,
    dialect: OpenAiCompatibleDialect,
) -> Vec<ResponsesInputItem> {
    responses_input_with_representation(request, project_reused_history, dialect).0
}

// Ordinals follow converted items through the shared assembler. Only whole, supported
// source blocks are certified; reused remote history and opaque/rich shapes remain unknown.
fn responses_input_with_representation(
    request: &ModelTurnRequest,
    project_reused_history: bool,
    dialect: OpenAiCompatibleDialect,
) -> (
    Vec<ResponsesInputItem>,
    Option<bcode_model::RequestContextRepresentation>,
) {
    use bcode_model::ContextRepresentationDisposition as D;
    let mut receipt = unknown_context_representation(request);
    let start = if project_reused_history {
        request
            .conversation_reuse
            .previous_provider_response_id
            .as_ref()
            .and_then(|_| new_messages_start(request))
            .unwrap_or_default()
    } else {
        0
    };
    let start = start.min(request.messages.len());
    let mut assembler = bcode_openai_responses::ResponsesInputAssembler::continuing(
        &request.messages[..start],
        false,
    );
    for (message_index, message) in request.messages.iter().enumerate().skip(start) {
        let items = if dialect == OpenAiCompatibleDialect::ChatGptCodex
            && message.role == MessageRole::System
        {
            bcode_openai_responses::responses_message("developer", message, true)
        } else {
            bcode_openai_responses::model_message_to_responses_input(message, &|name| {
                provider_tool_name(name, dialect)
            })
        };
        let opaque = message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::ProviderExtension { .. }));
        // Without a per-source rich conversion receipt, no entry in a mixed rich Tool
        // message can be assigned a trustworthy item slot. Keep the entire message unknown.
        let rich_tool_message = message.role == MessageRole::Tool
            && message.content.iter().any(|block| {
                matches!(block,
                ContentBlock::ToolResult { result } if !result.content.is_empty())
            });
        // These bounded pairs identify source entries and their numeric converted input slots.
        let mut mappings = Vec::new();
        if !opaque
            && !rich_tool_message
            && let (Some(lineage), Some(receipt)) = (&request.context_lineage, &mut receipt)
        {
            let mut tool_slot = 0;
            for (block_index, block) in message.content.iter().enumerate() {
                let slot = match (message.role, block) {
                    (MessageRole::User | MessageRole::Assistant, ContentBlock::Text { text }) if !text.is_empty() => {
                        items.iter().position(|item| matches!(item, ResponsesInputItem::Message { role, .. }
                            if role == if message.role == MessageRole::User { "user" } else { "assistant" }))
                    }
                    (MessageRole::Tool, ContentBlock::ToolResult { .. }) => {
                        // The guarded simple-only converter emits exactly one structured
                        // output per result, with no intervening rich-content messages.
                        let slot = tool_slot;
                        tool_slot += 1;
                        Some(slot)
                    }
                    _ => None,
                };
                for (entry_index, _) in lineage.entries.iter().enumerate().filter(|(_, entry)| {
                    usize::try_from(entry.message_index) == Ok(message_index)
                        && usize::try_from(entry.block_index) == Ok(block_index)
                }) {
                    if let Some(slot) = slot.filter(|slot| *slot < items.len()) {
                        mappings.push((slot, entry_index));
                    } else if matches!(block, ContentBlock::Text { text } if text.is_empty()) {
                        receipt.entries[entry_index].disposition = D::Dropped;
                    }
                }
            }
        }
        let retained = assembler.push_message(message, items);
        if let Some(receipt) = &mut receipt {
            for (slot, entry_index) in mappings {
                receipt.entries[entry_index].disposition = if retained[slot] {
                    D::Represented
                } else {
                    D::Dropped
                };
            }
        }
    }
    (assembler.finish(), receipt)
}

fn validate_context_lineage(request: &ModelTurnRequest) -> Result<(), ProviderError> {
    if request
        .context_lineage
        .as_ref()
        .is_some_and(|lineage| lineage.validate(&request.messages).is_err())
    {
        return Err(provider_error(
            "invalid_context_lineage",
            ProviderErrorCategory::InvalidRequest,
            "Unsupported or invalid request context lineage",
        ));
    }
    Ok(())
}

fn unknown_context_representation(
    request: &ModelTurnRequest,
) -> Option<bcode_model::RequestContextRepresentation> {
    use bcode_model::{
        ContextRepresentationDisposition, ContextRepresentationEntry, RequestContextRepresentation,
    };
    request
        .context_lineage
        .as_ref()
        .map(|lineage| RequestContextRepresentation {
            version: 1,
            request_ordinal: lineage.request_ordinal,
            omitted: 0,
            entries: lineage
                .entries
                .iter()
                .map(|entry| ContextRepresentationEntry {
                    source_ordinal: entry.source_ordinal,
                    disposition: ContextRepresentationDisposition::Unknown,
                })
                .collect(),
        })
}

// Receipt indices travel alongside the exact converted messages. No content matching or
// reconstruction of sanitizer decisions is used. Unsupported block shapes stay Unknown.
fn chat_messages_with_representation(
    request: &ModelTurnRequest,
) -> (
    Vec<ChatMessage>,
    Option<bcode_model::RequestContextRepresentation>,
) {
    use bcode_model::ContextRepresentationDisposition as Disposition;
    let mut receipt = unknown_context_representation(request);
    let mut mappings = Vec::new();
    let mut messages = Vec::new();
    if let Some(system_prompt) = &request.system_prompt {
        messages.push(ChatMessage {
            role: "system",
            content: Some(ChatMessageContent::Text(system_prompt.clone())),
            tool_calls: Vec::new(),
            tool_call_id: None,
            reasoning: None,
            reasoning_content: None,
        });
    }
    for (message_index, message) in request.messages.iter().enumerate() {
        let converted = model_message_to_chat_messages(message);
        if let (Some(lineage), Some(receipt)) = (&request.context_lineage, &mut receipt) {
            for (index, entry) in lineage
                .entries
                .iter()
                .enumerate()
                .filter(|(_, entry)| usize::try_from(entry.message_index) == Ok(message_index))
            {
                let Some((block_index, block)) = usize::try_from(entry.block_index)
                    .ok()
                    .and_then(|index| Some((index, message.content.get(index)?)))
                else {
                    continue;
                };
                let disposition = match (message.role, block) {
                    (
                        MessageRole::System | MessageRole::User | MessageRole::Assistant,
                        ContentBlock::Text { text },
                    ) if !text.is_empty() => Disposition::Represented,
                    (MessageRole::Tool, ContentBlock::ToolResult { result })
                        if result.content.is_empty() =>
                    {
                        Disposition::Represented
                    }
                    _ => Disposition::Unknown,
                };
                receipt.entries[index].disposition = disposition;
                // A tool message converts to one message for each result, others to at most one.
                let slot = if message.role == MessageRole::Tool {
                    message.content[..block_index]
                        .iter()
                        .filter(|block| matches!(block, ContentBlock::ToolResult { .. }))
                        .count()
                } else {
                    0
                };
                if slot < converted.len() {
                    mappings.push((messages.len() + slot, index));
                } else if disposition == Disposition::Represented {
                    receipt.entries[index].disposition = Disposition::Dropped;
                }
            }
        }
        messages.extend(converted);
    }
    let messages = sanitize_chat_tool_protocol_observed(messages, |input_index, retained| {
        if !retained && let Some(receipt) = &mut receipt {
            for (_, entry_index) in mappings.iter().filter(|(index, _)| *index == input_index) {
                // Sanitized orphan output is plain historical context, not the source's
                // structured tool representation, even if its text remains present.
                if receipt.entries[*entry_index].disposition == Disposition::Represented {
                    receipt.entries[*entry_index].disposition = Disposition::Dropped;
                }
            }
        }
    });
    (messages, receipt)
}

fn sanitize_chat_tool_protocol_observed(
    messages: Vec<ChatMessage>,
    mut observe: impl FnMut(usize, bool),
) -> Vec<ChatMessage> {
    let mut sanitized = Vec::with_capacity(messages.len());
    let mut seen_tool_call_ids = BTreeSet::new();
    let mut pending_tool_call_ids = BTreeSet::new();

    for (input_index, mut message) in messages.into_iter().enumerate() {
        match message.role {
            "assistant" if !message.tool_calls.is_empty() => {
                let mut valid_tool_calls = Vec::new();
                let mut omitted_context = Vec::new();
                for tool_call in message.tool_calls {
                    if seen_tool_call_ids.insert(tool_call.id.clone()) {
                        pending_tool_call_ids.insert(tool_call.id.clone());
                        valid_tool_calls.push(tool_call);
                    } else {
                        omitted_context.push(format!(
                            "Historical assistant tool call omitted from structured tool protocol because its call id was duplicated. Call id: {}; tool: {}; arguments: {}",
                            tool_call.id, tool_call.function.name, tool_call.function.arguments
                        ));
                    }
                }
                message.tool_calls = valid_tool_calls;
                if message.content.is_some() || !message.tool_calls.is_empty() {
                    sanitized.push(message);
                }
                for context in omitted_context {
                    append_missing_chat_tool_outputs(&mut sanitized, &mut pending_tool_call_ids);
                    sanitized.push(chat_plain_user_message(context));
                }
            }
            "tool" => {
                if let Some(call_id) = message.tool_call_id.as_ref()
                    && pending_tool_call_ids.remove(call_id)
                {
                    observe(input_index, true);
                    sanitized.push(message);
                } else {
                    observe(input_index, false);
                    append_missing_chat_tool_outputs(&mut sanitized, &mut pending_tool_call_ids);
                    sanitized.push(chat_plain_user_message(format!(
                        "Historical tool result omitted from structured tool protocol because its matching assistant tool call is unavailable. Call id: {}; result: {}",
                        message.tool_call_id.as_deref().unwrap_or("<missing>"),
                        chat_message_text_content(&message)
                    )));
                }
            }
            _ => {
                append_missing_chat_tool_outputs(&mut sanitized, &mut pending_tool_call_ids);
                sanitized.push(message);
            }
        }
    }

    append_missing_chat_tool_outputs(&mut sanitized, &mut pending_tool_call_ids);
    sanitized
}

fn append_missing_chat_tool_outputs(
    messages: &mut Vec<ChatMessage>,
    pending_tool_call_ids: &mut BTreeSet<String>,
) {
    messages.extend(
        std::mem::take(pending_tool_call_ids)
            .into_iter()
            .map(|call_id| ChatMessage {
                role: "tool",
                content: Some(ChatMessageContent::Text(
                    "tool invocation was interrupted before Bcode could persist a result"
                        .to_string(),
                )),
                tool_calls: Vec::new(),
                tool_call_id: Some(call_id),
                reasoning: None,
                reasoning_content: None,
            }),
    );
}

const fn chat_plain_user_message(text: String) -> ChatMessage {
    ChatMessage {
        role: "user",
        content: Some(ChatMessageContent::Text(text)),
        tool_calls: Vec::new(),
        tool_call_id: None,
        reasoning: None,
        reasoning_content: None,
    }
}

fn chat_message_text_content(message: &ChatMessage) -> String {
    match &message.content {
        Some(ChatMessageContent::Text(text)) => text.clone(),
        Some(ChatMessageContent::Parts(parts)) => parts
            .iter()
            .filter_map(|part| match part {
                ChatMessageContentPart::Text { text } => Some(text.as_str()),
                ChatMessageContentPart::ImageUrl { .. } => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        None => String::new(),
    }
}

fn model_message_to_chat_messages(message: &ModelMessage) -> Vec<ChatMessage> {
    match message.role {
        MessageRole::System | MessageRole::User => text_chat_message(message).into_iter().collect(),
        MessageRole::Assistant => assistant_chat_message(message).into_iter().collect(),
        MessageRole::Tool => tool_chat_messages(message),
    }
}

fn text_chat_message(message: &ModelMessage) -> Option<ChatMessage> {
    let role = match message.role {
        MessageRole::System => "system",
        MessageRole::User => "user",
        _ => return None,
    };
    chat_message_with_content(role, message, Vec::new())
}

fn chat_message_with_content(
    role: &'static str,
    message: &ModelMessage,
    tool_calls: Vec<ChatMessageToolCall>,
) -> Option<ChatMessage> {
    let text = joined_text_content(message);
    let images = message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Image { image } => Some(image),
            _ => None,
        })
        .collect::<Vec<_>>();
    if text.is_empty() && images.is_empty() && tool_calls.is_empty() {
        return None;
    }
    let content = if images.is_empty() {
        (!text.is_empty()).then_some(ChatMessageContent::Text(text))
    } else {
        let mut parts = Vec::new();
        if !text.is_empty() {
            parts.push(ChatMessageContentPart::Text { text });
        }
        parts.extend(
            images
                .into_iter()
                .map(|image| ChatMessageContentPart::ImageUrl {
                    image_url: ChatImageUrl {
                        url: image_data_url(image),
                    },
                }),
        );
        Some(ChatMessageContent::Parts(parts))
    };
    Some(ChatMessage {
        role,
        content,
        tool_calls,
        tool_call_id: None,
        reasoning: None,
        reasoning_content: None,
    })
}

fn assistant_chat_message(message: &ModelMessage) -> Option<ChatMessage> {
    let content = joined_text_content(message);
    let tool_calls = message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolCall { call } => Some(ChatMessageToolCall {
                id: call.id.clone(),
                r#type: "function",
                function: ChatMessageToolCallFunction {
                    name: wire_tool_name(&call.name),
                    arguments: serde_json::to_string(&call.arguments).unwrap_or_default(),
                },
            }),
            _ => None,
        })
        .collect::<Vec<_>>();
    if content.is_empty() && tool_calls.is_empty() {
        None
    } else {
        Some(ChatMessage {
            role: "assistant",
            content: (!content.is_empty()).then_some(ChatMessageContent::Text(content)),
            tool_calls,
            tool_call_id: None,
            reasoning: None,
            reasoning_content: None,
        })
    }
}

/// Chat Completions takes one tool message for each result.
fn tool_chat_messages(message: &ModelMessage) -> Vec<ChatMessage> {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolResult { result } => Some(ChatMessage {
                role: "tool",
                content: Some(ChatMessageContent::Text(result.output.clone())),
                tool_calls: Vec::new(),
                tool_call_id: Some(result.call_id.clone()),
                reasoning: None,
                reasoning_content: None,
            }),
            _ => None,
        })
        .collect()
}

fn model_tools_to_responses_tools(
    request: &ModelTurnRequest,
    dialect: OpenAiCompatibleDialect,
) -> Result<Vec<ResponsesTool>, ProviderError> {
    let tools = project_model_tools(request, dialect)?;
    Ok(tools
        .into_iter()
        .map(|tool| ResponsesTool {
            r#type: "function",
            name: tool.provider_name,
            description: tool.description,
            parameters: tool.parameters,
            strict: if tool.strict
                || dialect
                    .responses_request_capabilities()
                    .requires_explicit_tool_strictness
            {
                Some(tool.strict)
            } else {
                None
            },
        })
        .collect())
}

fn model_tools_to_chat_tools(
    request: &ModelTurnRequest,
    dialect: OpenAiCompatibleDialect,
) -> Result<Vec<ChatTool>, ProviderError> {
    let tools = project_model_tools(request, dialect)?;
    Ok(tools
        .into_iter()
        .map(|tool| ChatTool {
            r#type: "function",
            function: ChatToolFunction {
                name: tool.provider_name,
                description: tool.description,
                parameters: tool.parameters,
                strict: tool.strict.then_some(true),
            },
        })
        .collect())
}

#[derive(Debug)]
struct ProjectedTool {
    provider_name: String,
    description: String,
    parameters: serde_json::Value,
    strict: bool,
}

/// Strict wire schemas for `request`'s tools, when the request asks for strict tool schemas.
fn strict_tool_wire_schemas(
    request: &ModelTurnRequest,
) -> Option<bcode_model_provider_runtime::ToolWireSchemas> {
    (request.tool_schema_mode == Some(bcode_model::ToolSchemaMode::Strict)).then(|| {
        bcode_model_provider_runtime::ToolWireSchemas::compile(
            &request.tools,
            bcode_openai_responses::strict_schema,
        )
    })
}

fn project_model_tools(
    request: &ModelTurnRequest,
    dialect: OpenAiCompatibleDialect,
) -> Result<Vec<ProjectedTool>, ProviderError> {
    let mut projected = Vec::with_capacity(request.tools.len());
    let mut names = BTreeMap::new();
    let wire_schemas = strict_tool_wire_schemas(request);
    for tool in &request.tools {
        let provider_name = provider_tool_name(&tool.name, dialect);
        if let Some(existing) = names.insert(provider_name.clone(), tool.name.clone()) {
            return Err(provider_error(
                "tool_name_collision",
                ProviderErrorCategory::InvalidRequest,
                format!(
                    "tools '{existing}' and '{}' both project to provider tool name '{provider_name}'",
                    tool.name
                ),
            ));
        }
        let wire = wire_schemas
            .as_ref()
            .and_then(|schemas| schemas.get(&tool.name));
        projected.push(ProjectedTool {
            provider_name,
            description: tool.description.clone(),
            parameters: wire
                .map_or_else(|| tool.input_schema.clone(), |wire| wire.schema().clone()),
            strict: wire.is_some_and(bcode_model_provider_runtime::ToolWireSchema::strict),
        });
    }
    Ok(projected)
}

fn projected_tool_name_map(
    request: &ModelTurnRequest,
    dialect: OpenAiCompatibleDialect,
) -> Result<BTreeMap<String, String>, ProviderError> {
    let mut names = BTreeMap::new();
    for tool in &request.tools {
        let provider_name = provider_tool_name(&tool.name, dialect);
        if let Some(existing) = names.insert(provider_name.clone(), tool.name.clone()) {
            return Err(provider_error(
                "tool_name_collision",
                ProviderErrorCategory::InvalidRequest,
                format!(
                    "tools '{existing}' and '{}' both project to provider tool name '{provider_name}'",
                    tool.name
                ),
            ));
        }
    }
    Ok(names)
}

fn provider_tool_name(name: &str, _dialect: OpenAiCompatibleDialect) -> String {
    wire_tool_name(name)
}

fn original_tool_name(name: &str, name_map: &BTreeMap<String, String>) -> String {
    name_map
        .get(name)
        .cloned()
        .unwrap_or_else(|| name.to_string())
}

fn openai_parameter_support(
    dialect: OpenAiCompatibleDialect,
) -> bcode_model::ModelParameterSupport {
    use bcode_model::{CapabilitySource, CapabilitySupport, ModelParameterKey};
    let supported = || CapabilitySupport::supported(CapabilitySource::BundledCatalog);
    let unsupported = |reason: &str| CapabilitySupport::Unsupported {
        source: CapabilitySource::BundledCatalog,
        reason: reason.to_string(),
    };
    let chat = matches!(dialect, OpenAiCompatibleDialect::ChatCompletions);
    let codex = dialect.uses_codex_request_shape();
    [
        (
            ModelParameterKey::Temperature,
            if codex {
                unsupported("ChatGPT Codex rejects temperature")
            } else {
                supported()
            },
        ),
        (
            ModelParameterKey::MaxOutputTokens,
            if codex {
                unsupported("ChatGPT Codex rejects an explicit output limit")
            } else {
                supported()
            },
        ),
        (
            ModelParameterKey::TopP,
            if codex {
                unsupported("ChatGPT Codex rejects top_p")
            } else {
                supported()
            },
        ),
        (
            ModelParameterKey::StopSequences,
            if chat {
                supported()
            } else {
                unsupported("Responses surfaces do not map stop sequences")
            },
        ),
        (
            ModelParameterKey::ReasoningBudgetTokens,
            unsupported("OpenAI-compatible APIs expose no portable reasoning token budget"),
        ),
        (ModelParameterKey::ReasoningEffort, supported()),
        (
            ModelParameterKey::ReasoningEffortValue,
            if chat {
                unsupported("custom reasoning effort values require Responses")
            } else {
                supported()
            },
        ),
        (
            ModelParameterKey::ReasoningSummary,
            if chat {
                unsupported("reasoning summaries require Responses")
            } else {
                supported()
            },
        ),
    ]
    .into_iter()
    .collect()
}

fn openai_feature_support(dialect: OpenAiCompatibleDialect) -> bcode_model::ModelFeatureSupport {
    use bcode_model::{
        CapabilitySource, CapabilitySupport, MediaInputFeature, ModelFeatureSupport,
        PromptCacheFeature, StructuredOutputMode, ToolChoiceMode, ToolSchemaMode,
    };
    let supported = || CapabilitySupport::supported(CapabilitySource::BundledCatalog);
    let unsupported = |reason: &str| CapabilitySupport::Unsupported {
        source: CapabilitySource::BundledCatalog,
        reason: reason.to_string(),
    };
    ModelFeatureSupport {
        parameters: openai_parameter_support(dialect),
        structured_output: [
            (StructuredOutputMode::JsonSchema, supported()),
            (StructuredOutputMode::StrictJsonSchema, supported()),
        ]
        .into_iter()
        .collect(),
        tool_choice: [
            ToolChoiceMode::Auto,
            ToolChoiceMode::None,
            ToolChoiceMode::Required,
            ToolChoiceMode::Named,
        ]
        .into_iter()
        .map(|mode| (mode, supported()))
        .chain(std::iter::once((
            ToolChoiceMode::Parallel,
            if dialect.supports_parallel_tool_policy() {
                supported()
            } else {
                unsupported("active API surface does not support parallel tool policy")
            },
        )))
        .collect(),
        tool_schema: [
            (ToolSchemaMode::Permissive, supported()),
            (ToolSchemaMode::Strict, supported()),
        ]
        .into_iter()
        .collect(),
        prompt_cache: [
            (PromptCacheFeature::ConversationPrefix, supported()),
            (
                PromptCacheFeature::ExplicitSystem,
                unsupported("OpenAI surfaces do not map explicit system cache points"),
            ),
            (
                PromptCacheFeature::ExplicitTools,
                unsupported("OpenAI surfaces do not map explicit tool cache points"),
            ),
            (
                PromptCacheFeature::ExplicitMessage,
                unsupported("OpenAI surfaces drop explicit message cache points"),
            ),
            (
                PromptCacheFeature::Ttl,
                unsupported("no portable OpenAI prompt-cache TTL is implemented"),
            ),
        ]
        .into_iter()
        .collect(),
        media_input: [
            (MediaInputFeature::UserImage, supported()),
            (
                MediaInputFeature::SystemImage,
                unsupported("system images are not mapped by OpenAI request projection"),
            ),
            (
                MediaInputFeature::AssistantImage,
                unsupported("assistant images are not mapped by OpenAI request projection"),
            ),
            (
                MediaInputFeature::ToolMessageImage,
                unsupported("use structured tool-result image content instead"),
            ),
            (
                MediaInputFeature::ToolResultImage,
                if matches!(dialect, OpenAiCompatibleDialect::ChatCompletions) {
                    unsupported("Chat Completions tool messages cannot carry image result content")
                } else {
                    supported()
                },
            ),
            (
                MediaInputFeature::ImageReference,
                unsupported("image references are projected as text, not provider image input"),
            ),
        ]
        .into_iter()
        .collect(),
    }
}

#[cfg(test)]
fn capabilities() -> ProviderCapabilities {
    capabilities_for_settings(&settings())
}

fn capabilities_for_settings(settings: &Settings) -> ProviderCapabilities {
    let capabilities = BTreeSet::from([
        ProviderCapability::Streaming,
        ProviderCapability::Cancellation,
        ProviderCapability::Tools,
        ProviderCapability::ParallelToolCalls,
        ProviderCapability::JsonMode,
        ProviderCapability::PromptCaching,
        ProviderCapability::NativeWebSearch,
    ]);
    ProviderCapabilities {
        provider_id: PROVIDER_ID.to_string(),
        display_name: "OpenAI-Compatible (xAI, Grok, OpenAI, Groq, ...)".to_string(),
        capabilities: bcode_model::sorted_set(capabilities),
        feature_support: openai_feature_support(settings.dialect),
        auth_schemes: bcode_model::sorted_set(["api_key".to_string(), "chatgpt".to_string()]),
        retry_rules: vec![unsupported_content_type_retry_rule()],
        metadata: {
            let mut metadata = diagnostics_metadata(settings, None);
            metadata.insert(
                bcode_model::PROVIDER_ATTEMPT_TIMING_V1.into(),
                "true".into(),
            );
            metadata
        },
    }
}

fn unsupported_content_type_retry_rule() -> ProviderRetryRule {
    ProviderRetryRule {
        id: "bcode.openai-compatible.unsupported-content-type".to_string(),
        enabled: Some(true),
        provider_plugin_id: Some(PROVIDER_ID.to_string()),
        retry_forever: Some(true),
        max_retries: None,
        initial_delay_ms: Some(1_000),
        max_delay_ms: Some(600_000),
        use_provider_retry_hint: Some(true),
        r#match: ProviderRetryRuleMatch {
            code: Some("http_400".to_string()),
            message_contains: Some("Unsupported content type".to_string()),
            ..ProviderRetryRuleMatch::default()
        },
        ..ProviderRetryRule::default()
    }
}

impl OpenAiCompatibleProviderPlugin {
    async fn model_list(&self, request: &ModelListRequest) -> ModelList {
        let settings = settings_for_context(&request.provider_context);
        let models = self
            .models_from_context(
                &settings,
                &request.provider_context,
                request.selected_model_id.as_deref(),
            )
            .await
            .unwrap_or_else(|| {
                discovery::offline_models(&settings, request.selected_model_id.as_deref())
            });
        ModelList {
            models: apply_provider_static_metadata(&settings, models),
            catalog: {
                let mut hints = catalog_hints(&settings);
                hints.availability_scope = model_observation::scope(
                    &settings,
                    request.provider_context.auth_profile.as_deref(),
                );
                hints
            },
        }
    }
}

fn catalog_hints(settings: &Settings) -> ModelCatalogHints {
    let Some(provider_id) = catalog_provider_id(settings).map(str::to_string) else {
        return ModelCatalogHints::default();
    };
    let (auth_mode, api_surface) = if matches!(settings.auth, AuthSettings::ChatGpt { .. }) {
        ("chatgpt_subscription", "chatgpt_codex")
    } else {
        ("api_key", settings.dialect.metadata_value())
    };
    let target = ModelCatalogSupportHint {
        provider: provider_id.clone(),
        auth_mode: auth_mode.to_string(),
        api_surface: api_surface.to_string(),
        integration: Some("bcode".to_string()),
    };
    let policy = if settings.model_ids_are_explicit {
        ModelCatalogPolicy::EnrichOnly {
            provider_id,
            target: Some(target),
            authority: ModelListAuthority::Explicit,
        }
    } else {
        ModelCatalogPolicy::ExpandSupported {
            provider_id,
            target,
            authority: ModelListAuthority::Fallback,
        }
    };
    ModelCatalogHints {
        policy,
        ..ModelCatalogHints::default()
    }
}

fn apply_provider_static_metadata(settings: &Settings, models: Vec<ModelInfo>) -> Vec<ModelInfo> {
    let provider_id = catalog_provider_id(settings);
    let replay_catalog = chat_reasoning::catalog_for(settings);
    models
        .into_iter()
        .map(|mut model| {
            if !matches!(provider_id, Some("xai" | "opencode-go")) {
                model.cache = openai_model_cache_info(settings.dialect);
            }
            // The host keeps opaque state only for models that declare it.
            if chat_reasoning::resolve(settings, replay_catalog.as_ref(), &model.model_id)
                .field()
                .is_some()
            {
                bcode_model::insert_sorted_unique(
                    &mut model.cache.capabilities,
                    bcode_model::ModelCacheCapability::ProviderState,
                );
            }
            if provider_id == Some("openai") {
                for capability in [
                    ModelCapability::ToolCalls,
                    ModelCapability::ParallelToolCalls,
                    ModelCapability::JsonMode,
                ] {
                    bcode_model::insert_sorted_unique(&mut model.capabilities, capability);
                }
            }
            model
        })
        .collect()
}

/// Returns true if the given model id is an xAI Grok model.
fn is_xai_model_id(model_id: &str) -> bool {
    model_id.trim().to_ascii_lowercase().starts_with("grok-")
}

#[cfg(test)]
fn model_infos_from_ids(model_ids: &[String], default_model: Option<&str>) -> Vec<ModelInfo> {
    model_infos_from_ids_without_catalog(model_ids, default_model)
}

fn model_infos_from_ids_without_catalog(
    model_ids: &[String],
    default_model: Option<&str>,
) -> Vec<ModelInfo> {
    model_infos_from_items_without_catalog(
        model_ids
            .iter()
            .map(|model_id| ModelResponseItem {
                id: model_id.clone(),
                created: None,
                metadata: BTreeMap::new(),
            })
            .collect(),
        default_model,
    )
}

fn model_infos_from_items(
    models: Vec<ModelResponseItem>,
    default_model: Option<&str>,
) -> Vec<ModelInfo> {
    model_infos_from_items_without_catalog(models, default_model)
}

fn model_infos_from_items_without_catalog(
    models: Vec<ModelResponseItem>,
    default_model: Option<&str>,
) -> Vec<ModelInfo> {
    let mut deduped = models
        .into_iter()
        .filter(|model| !model.id.trim().is_empty())
        .map(|model| (model.id.clone(), model))
        .collect::<BTreeMap<_, _>>();
    if let Some(default_model) = default_model
        && !deduped.contains_key(default_model)
    {
        deduped.insert(
            default_model.to_string(),
            ModelResponseItem {
                id: default_model.to_string(),
                created: None,
                metadata: BTreeMap::new(),
            },
        );
    }
    let mut models = deduped.into_values().collect::<Vec<_>>();
    models.sort_by(compare_model_candidates);
    let selected_default = default_model
        .map(ToString::to_string)
        .or_else(|| models.first().map(|model| model.id.clone()));
    models
        .into_iter()
        .map(|model| ModelInfo {
            is_default: selected_default.as_deref() == Some(model.id.as_str()),
            model_id: model.id.clone(),
            display_name: model.id.clone(),
            context_window: provider_api_context_window(&model.metadata),
            max_output_tokens: provider_api_max_output_tokens(&model.metadata),
            max_image_input_base64_bytes: None,
            capabilities: bcode_model::sorted_set(model_capabilities_for(&model)),
            feature_support: bcode_model::ModelFeatureSupport::default(),
            reasoning: reasoning_info_for_model(&model, default_reasoning_request_shape()),
            cache: openai_model_cache_info(OpenAiCompatibleDialect::ChatCompletions),
            metadata_source: provider_api_context_window(&model.metadata)
                .map(|_| ModelMetadataSource::ProviderApi),
            pricing: pricing_from_provider_api(&model.metadata),
            api_surface: None,
            visibility: bcode_model::ModelVisibility::Visible,
        })
        .collect()
}

fn catalog_provider_id(settings: &Settings) -> Option<&str> {
    if let Some(provider_id) = settings.catalog_provider_id.as_deref() {
        return Some(provider_id);
    }
    if discovery::is_xai_provider(
        Some(&settings.base_url),
        Some(settings.dialect.metadata_value()),
    ) {
        Some("xai")
    } else if opencode_go::is_go_endpoint(&settings.base_url) {
        Some("opencode-go")
    } else if matches!(settings.auth, AuthSettings::ChatGpt { .. })
        || settings.base_url.contains("api.openai.com")
        || settings.base_url.contains("chatgpt.com")
    {
        Some("openai")
    } else if discovery::is_xai_provider(Some(&settings.base_url), None) {
        Some("xai")
    } else {
        None
    }
}

fn pricing_from_provider_api(
    metadata: &BTreeMap<String, serde_json::Value>,
) -> Option<ModelPricingInfo> {
    let input = first_u64(metadata, &["input_price_micros", "inputPriceMicros"])
        .map(ModelTokenPrice::from_micros);
    let output = first_u64(metadata, &["output_price_micros", "outputPriceMicros"])
        .map(ModelTokenPrice::from_micros);
    if input.is_none() && output.is_none() {
        return None;
    }
    Some(ModelPricingInfo {
        currency: metadata
            .get("currency")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("USD")
            .to_string(),
        unit: ModelPricingUnit::PerMillionTokens,
        input,
        cached_input: first_u64(
            metadata,
            &["cached_input_price_micros", "cachedInputPriceMicros"],
        )
        .map(ModelTokenPrice::from_micros),
        cache_write_input: first_u64(
            metadata,
            &[
                "cache_write_input_price_micros",
                "cacheWriteInputPriceMicros",
            ],
        )
        .map(ModelTokenPrice::from_micros),
        output,
        context_threshold_tokens: None,
        rules: Vec::new(),
        revision: provider_api_pricing_revision(metadata),
        source: ModelPricingSource::ProviderApi,
    })
}

fn provider_api_pricing_revision(metadata: &BTreeMap<String, serde_json::Value>) -> Option<String> {
    [
        "pricing_revision",
        "pricingRevision",
        "pricing_version",
        "pricingVersion",
        "pricing_effective_at",
        "pricingEffectiveAt",
    ]
    .into_iter()
    .find_map(|key| metadata.get(key).and_then(serde_json::Value::as_str))
    .filter(|revision| !revision.trim().is_empty())
    .map(ToOwned::to_owned)
}

fn provider_api_context_window(metadata: &BTreeMap<String, serde_json::Value>) -> Option<u32> {
    first_u32(
        metadata,
        &[
            "context_window",
            "contextWindow",
            "max_context_length",
            "maxContextLength",
            "max_input_tokens",
            "maxInputTokens",
        ],
    )
}

fn provider_api_max_output_tokens(metadata: &BTreeMap<String, serde_json::Value>) -> Option<u32> {
    first_u32(
        metadata,
        &[
            "max_output_tokens",
            "maxOutputTokens",
            "max_completion_tokens",
            "maxCompletionTokens",
            "max_tokens",
            "maxTokens",
        ],
    )
}

fn first_u32(metadata: &BTreeMap<String, serde_json::Value>, keys: &[&str]) -> Option<u32> {
    keys.iter()
        .filter_map(|key| metadata.get(*key))
        .find_map(value_to_u32)
        .filter(|value| *value > 0)
}

fn first_u64(metadata: &BTreeMap<String, serde_json::Value>, keys: &[&str]) -> Option<u64> {
    keys.iter()
        .filter_map(|key| metadata.get(*key))
        .find_map(value_to_u64)
        .filter(|value| *value > 0)
}

fn value_to_u64(value: &serde_json::Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|value| value.parse::<u64>().ok()))
}

fn value_to_u32(value: &serde_json::Value) -> Option<u32> {
    value
        .as_u64()
        .and_then(|value| u32::try_from(value).ok())
        .or_else(|| value.as_str().and_then(|value| value.parse::<u32>().ok()))
}

fn openai_model_cache_info(dialect: OpenAiCompatibleDialect) -> bcode_model::ModelCacheInfo {
    let mut capabilities = BTreeSet::from([
        bcode_model::ModelCacheCapability::PromptCacheKey,
        bcode_model::ModelCacheCapability::AutomaticPrefixCache,
        bcode_model::ModelCacheCapability::CacheUsageReporting,
    ]);
    if dialect.supports_provider_state_reuse() {
        capabilities.insert(bcode_model::ModelCacheCapability::ProviderState);
    }
    if dialect.supports_previous_response_id() {
        capabilities.insert(bcode_model::ModelCacheCapability::PreviousResponseId);
    }
    bcode_model::ModelCacheInfo {
        capabilities: bcode_model::sorted_set(capabilities),
        // OpenAI automatic prefix caching applies to prompts of at least 1024 tokens.
        min_prefix_tokens: Some(1_024),
        ..bcode_model::ModelCacheInfo::default()
    }
}

fn model_capabilities_for(_model: &ModelResponseItem) -> BTreeSet<ModelCapability> {
    BTreeSet::from([
        ModelCapability::StreamingText,
        ModelCapability::ToolCalls,
        ModelCapability::PromptCaching,
    ])
}

fn reasoning_info_for_model(
    model: &ModelResponseItem,
    _shape: ReasoningRequestShape,
) -> Option<bcode_model::ModelReasoningInfo> {
    reasoning_info_from_metadata(&model.metadata)
}

fn reasoning_info_from_metadata(
    metadata: &BTreeMap<String, serde_json::Value>,
) -> Option<bcode_model::ModelReasoningInfo> {
    let reasoning = metadata.get("reasoning")?.as_object()?;
    Some(bcode_model::ModelReasoningInfo {
        control: None,
        effort_values: string_array_field(reasoning, "effort_values"),
        default_effort: string_field(reasoning, "default_effort"),
        visible_summary_supported: bool_field(reasoning, "visible_summary_supported"),
        summary_values: string_array_field(reasoning, "summary_values"),
        default_summary: string_field(reasoning, "default_summary"),
        raw_reasoning_supported: bool_field(reasoning, "raw_reasoning_supported"),
        source: ModelReasoningCapabilitySource::ProviderMetadata,
    })
}

fn string_array_field(
    object: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Vec<String> {
    object
        .get(key)
        .and_then(serde_json::Value::as_array)
        .map_or_else(Vec::new, |values| {
            values
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_string)
                .collect()
        })
}

fn string_field(object: &serde_json::Map<String, serde_json::Value>, key: &str) -> Option<String> {
    object
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

fn bool_field(object: &serde_json::Map<String, serde_json::Value>, key: &str) -> bool {
    object
        .get(key)
        .and_then(serde_json::Value::as_bool)
        .unwrap_or_default()
}

fn select_default_model_info(models: &[ModelInfo]) -> Option<&ModelInfo> {
    models
        .iter()
        .find(|model| model.is_default)
        .or_else(|| models.first())
}

fn compare_model_candidates(left: &ModelResponseItem, right: &ModelResponseItem) -> CmpOrdering {
    model_preference_key(right)
        .cmp(&model_preference_key(left))
        .then_with(|| left.id.cmp(&right.id))
}

fn model_preference_key(model: &ModelResponseItem) -> (i32, Vec<u32>, i64) {
    let id = model.id.to_ascii_lowercase();
    (
        model_variant_score(&id),
        numeric_version_key(&id),
        model.created.unwrap_or_default(),
    )
}

fn model_variant_score(model_id: &str) -> i32 {
    if contains_any(
        model_id,
        &[
            "embedding",
            "embed",
            "audio",
            "whisper",
            "tts",
            "transcribe",
            "image",
            "dall-e",
            "moderation",
            "realtime",
            "search",
            "rerank",
            "vision",
            "ft:",
        ],
    ) {
        return 0;
    }
    if contains_any(
        model_id,
        &[
            "mini", "nano", "micro", "small", "lite", "flash", "fast", "cheap",
        ],
    ) {
        return 10;
    }
    20
}

fn contains_any(value: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| value.contains(needle))
}

fn numeric_version_key(model_id: &str) -> Vec<u32> {
    let mut key = Vec::new();
    let mut current = String::new();
    for character in model_id.chars() {
        if character.is_ascii_digit() {
            current.push(character);
        } else if !current.is_empty() {
            if let Ok(number) = current.parse() {
                key.push(number);
            }
            current.clear();
        }
    }
    if !current.is_empty()
        && let Ok(number) = current.parse()
    {
        key.push(number);
    }
    key
}

impl OpenAiCompatibleProviderPlugin {
    async fn models_from_context(
        &self,
        settings: &Settings,
        context: &ProviderRequestContext,
        selected_model_id: Option<&str>,
    ) -> Option<Vec<ModelInfo>> {
        let runtime = self.runtime.get().ok()?;
        let settings = settings.clone();
        // The provider-owned Go models listing is published without authentication, so live
        // discovery can run even before a key resolves; the fetch simply omits the bearer
        // header. Only the dedicated Go endpoint qualifies.
        let api_key = model_metadata_api_key(&settings, context)
            .or_else(|| opencode_go::permits_keyless_listing(&settings).then(String::new))?;
        let selected_model_id = selected_model_id.map(str::to_string);
        runtime
            .execute(async move {
                models_from_settings_async(&settings, &api_key, selected_model_id.as_deref()).await
            })
            .await
            .ok()
            .and_then(Result::ok)
    }
}

fn model_metadata_api_key(settings: &Settings, context: &ProviderRequestContext) -> Option<String> {
    if let AuthSettings::ApiKey(api_key) = &settings.auth {
        return Some(api_key.clone());
    }
    context.auth_candidates.iter().find_map(|candidate| {
        candidate
            .auth
            .credentials
            .get("api_key")
            .map(|credential| credential.value.clone())
            .or_else(|| candidate.env.get("BCODE_XAI_API_KEY").cloned())
            .or_else(|| candidate.env.get("XAI_API_KEY").cloned())
            .or_else(|| candidate.env.get("BCODE_OPENAI_API_KEY").cloned())
            .or_else(|| candidate.env.get("OPENAI_API_KEY").cloned())
    })
}

async fn models_from_settings_async(
    settings: &Settings,
    api_key: &str,
    selected_model_id: Option<&str>,
) -> Result<Vec<ModelInfo>, ProviderError> {
    resolve_model_candidates(settings, api_key, selected_model_id).await
}

async fn resolve_model_candidates(
    settings: &Settings,
    api_key: &str,
    selected_model_id: Option<&str>,
) -> Result<Vec<ModelInfo>, ProviderError> {
    let catalog = startup::offline_catalog();
    resolve_model_candidates_with_catalog(settings, api_key, selected_model_id, catalog.as_ref())
        .await
}

async fn resolve_model_candidates_with_catalog(
    settings: &Settings,
    api_key: &str,
    selected_model_id: Option<&str>,
    catalog: Option<&bcode_model_catalog::ModelCatalog>,
) -> Result<Vec<ModelInfo>, ProviderError> {
    let configured_model_ids = model_ids_with_selected(&settings.model_ids, selected_model_id);
    let baseline = discovery::offline_models_with_catalog(settings, selected_model_id, catalog);
    // The provider-owned Go listing answers without credentials; every other endpoint needs a
    // resolved key before it can be queried.
    let live_discovery_available = !settings.live_discovery_disabled
        && (!api_key.is_empty() || opencode_go::permits_keyless_listing(settings));
    if settings.model_ids_are_explicit || !live_discovery_available {
        return Ok(baseline);
    }
    // One bounded enrichment attempt; errors and empty lists retain the offline baseline.
    let live_items = fetch_provider_model_items(settings, api_key).await;
    if matches!(catalog_provider_id(settings), Some("xai" | "opencode-go")) {
        return Ok(discovery::merge_live(
            settings,
            baseline,
            live_items.unwrap_or_default(),
            catalog,
        ));
    }
    let mut models = live_items?;
    append_missing_model_items(&mut models, &configured_model_ids);
    Ok(model_infos_from_items(
        models,
        settings.default_model.as_deref(),
    ))
}

fn model_ids_with_selected(model_ids: &[String], selected_model_id: Option<&str>) -> Vec<String> {
    let mut result = model_ids.to_vec();
    if let Some(selected_model_id) =
        selected_model_id.filter(|model_id| !model_id.trim().is_empty())
        && !result.iter().any(|model_id| model_id == selected_model_id)
    {
        result.push(selected_model_id.to_string());
    }
    result
}

async fn fetch_provider_model_items(
    settings: &Settings,
    api_key: &str,
) -> Result<Vec<ModelResponseItem>, ProviderError> {
    let client = Client::builder()
        .timeout(discovery::LIVE_TIMEOUT)
        .build()
        .map_err(|error| {
            provider_error(
                "client_build_failed",
                ProviderErrorCategory::ProviderInternal,
                error.to_string(),
            )
        })?;
    let url = opencode_go::models_url(settings);
    let mut request = client
        .get(url)
        .header("User-Agent", concat!("bcode/", env!("CARGO_PKG_VERSION")));
    // A missing credential must not be sent as an invalid bearer token; the Go listing is
    // public, and other endpoints fail closed earlier in resolution.
    if !api_key.is_empty() {
        request = request.bearer_auth(api_key);
    }
    let response = request
        .send()
        .await
        .map_err(|error| reqwest_provider_error("models_request_failed", &error))?;
    let status = response.status();
    let headers = response.headers().clone();
    let mut response = response;
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| reqwest_provider_error("models_response_read_failed", &error))?
    {
        if bytes.len().saturating_add(chunk.len()) > discovery::MAX_RESPONSE_BYTES {
            return Err(provider_error(
                "models_response_too_large",
                ProviderErrorCategory::ProviderInternal,
                "Model discovery response exceeds its bounded size",
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    let body = String::from_utf8_lossy(&bytes);
    if !status.is_success() {
        return Err(error_from_status_and_headers_with_secrets(
            status.as_u16(),
            Some(&headers),
            &body,
            &settings.auth.active_secrets(),
        ));
    }
    let body = serde_json::from_str::<ModelsResponseBody>(&body).map_err(|error| {
        provider_error(
            "models_response_decode_failed",
            ProviderErrorCategory::ProviderInternal,
            error.to_string(),
        )
    })?;
    if body.data.len() > discovery::MAX_LIVE_MODELS {
        return Err(provider_error(
            "models_response_too_large",
            ProviderErrorCategory::ProviderInternal,
            "Model discovery response exceeds its bounded model count",
        ));
    }
    Ok(body.data)
}

impl OpenAiCompatibleProviderPlugin {
    fn validate_provider_context(
        provider_context: &ProviderRequestContext,
    ) -> ValidateConfigResponse {
        let settings = settings_for_context(provider_context);
        let refresh_status = Self::validate_chatgpt_refresh(&settings);
        let valid = settings.auth.is_configured() && refresh_status.is_ok();
        let refresh_metadata = match &refresh_status {
            Ok(status) => status.clone(),
            Err(error) => format!("failed:{}:{:?}", error.code, error.category),
        };
        if valid {
            ValidateConfigResponse {
                valid: true,
                message: Some(format!(
                    "OpenAI-compatible provider authentication is configured ({}) (supports xAI/Grok, OpenAI, etc.)",
                    settings.auth_diagnostics.detail
                )),
                failures: Vec::new(),
                metadata: diagnostics_metadata(&settings, Some(&refresh_metadata)),
            }
        } else {
            ValidateConfigResponse {
                valid: false,
                message: Some(validation_failure_message(
                    &settings,
                    refresh_status.as_ref().err(),
                )),
                failures: validation_failures(&settings, refresh_status.as_ref().err()),
                metadata: diagnostics_metadata(&settings, Some(&refresh_metadata)),
            }
        }
    }
}

fn validation_failures(
    settings: &Settings,
    refresh_error: Option<&ProviderError>,
) -> Vec<bcode_model::ProviderFailureContext> {
    if let Some(error) = refresh_error
        && let Some(failure) = error.failure.as_deref()
    {
        return vec![failure.clone()];
    }
    vec![openai_failure_context(
        settings,
        bcode_model::ProviderFailureCapability::Authentication,
        "configure usable provider authentication",
    )]
}

fn openai_failure_context(
    settings: &Settings,
    capability: bcode_model::ProviderFailureCapability,
    remediation: &str,
) -> bcode_model::ProviderFailureContext {
    let (source_kind, source) = if settings.auth_diagnostics.source.contains("env") {
        (
            bcode_model::ProviderFailureSourceKind::Environment,
            settings.auth_diagnostics.source.clone(),
        )
    } else if settings.auth_diagnostics.source.contains("profile")
        || settings.auth_diagnostics.source.contains("sshenv")
    {
        (
            bcode_model::ProviderFailureSourceKind::AuthProfile,
            settings.auth_diagnostics.source.clone(),
        )
    } else {
        (
            bcode_model::ProviderFailureSourceKind::Credential,
            "api_key_or_chatgpt_token".to_string(),
        )
    };
    bcode_model::ProviderFailureContext {
        provider_id: PROVIDER_ID.to_string(),
        source_kind,
        source,
        capability,
        remediation: remediation.to_string(),
    }
}

fn openai_failure_context_for_source(
    capability: bcode_model::ProviderFailureCapability,
    source_kind: bcode_model::ProviderFailureSourceKind,
    source: impl Into<String>,
    remediation: impl Into<String>,
) -> bcode_model::ProviderFailureContext {
    bcode_model::ProviderFailureContext {
        provider_id: PROVIDER_ID.to_string(),
        source_kind,
        source: source.into(),
        capability,
        remediation: remediation.into(),
    }
}

fn validation_failure_message(
    settings: &Settings,
    refresh_error: Option<&ProviderError>,
) -> String {
    if let Some(error) = refresh_error {
        if error.code == "token_refresh_required" {
            return "OpenAI-compatible provider authentication requires refresh; validation did not rotate credentials. Refresh this auth profile through a custody-capable provider invocation, or reconnect if refresh is unavailable.".to_owned();
        }
        return format!(
            "OpenAI-compatible provider authentication refresh failed ({}: {:?}); {}",
            error.code, error.category, error.message
        );
    }
    format!(
        "OpenAI-compatible provider authentication is not configured ({}); run `bcode auth login openai` (or `bcode auth login xai`) or set BCODE_OPENAI_API_KEY/OPENAI_API_KEY (or BCODE_XAI_API_KEY/XAI_API_KEY)",
        settings.auth_diagnostics.detail
    )
}

fn diagnostics_metadata(
    settings: &Settings,
    token_refresh_status: Option<&str>,
) -> BTreeMap<String, String> {
    let mut metadata = [
        (
            "auth_configured".to_string(),
            settings.auth.is_configured().to_string(),
        ),
        (
            "auth_source".to_string(),
            settings.auth_diagnostics.source.clone(),
        ),
        (
            "auth_mode".to_string(),
            settings.auth_diagnostics.mode.clone(),
        ),
        (
            "auth_detail".to_string(),
            settings.auth_diagnostics.detail.clone(),
        ),
        (
            "dialect".to_string(),
            settings.dialect.metadata_value().to_string(),
        ),
        ("endpoint".to_string(), responses_or_chat_endpoint(settings)),
        ("api_base_url".to_string(), settings.base_url.clone()),
        (
            "default_model".to_string(),
            settings
                .default_model
                .clone()
                .unwrap_or_else(|| "<auto-discovered>".to_string()),
        ),
        (
            "fallback_model".to_string(),
            settings.fallback_model.clone(),
        ),
        (
            "model_list_source".to_string(),
            if settings.model_ids_are_explicit {
                "environment"
            } else if matches!(settings.auth, AuthSettings::ChatGpt { .. }) {
                "bundled_chatgpt_codex_defaults"
            } else {
                "provider_or_defaults"
            }
            .to_string(),
        ),
    ]
    .into_iter()
    .collect::<BTreeMap<_, _>>();
    if let Some(token_refresh_status) = token_refresh_status {
        metadata.insert(
            "token_refresh_status".to_string(),
            token_refresh_status.to_string(),
        );
    }
    metadata
}

#[cfg(test)]
fn settings() -> Settings {
    settings_for_context(&ProviderRequestContext::default())
}

#[allow(clippy::too_many_lines)]
fn settings_for_context(context: &ProviderRequestContext) -> Settings {
    let saved = SavedOpenAiAuth::default();
    let allow_saved_auth = context.auth.is_none();
    let xai_mode = env_has_xai_keys(context) || (allow_saved_auth && saved_has_xai_keys(&saved));
    let fallback_model = if xai_mode {
        String::new()
    } else {
        "model".to_string()
    };
    let default_model = first_context_env(
        context,
        [
            "BCODE_XAI_MODEL",
            "XAI_MODEL",
            "BCODE_OPENAI_MODEL",
            "OPENAI_MODEL",
        ],
    );
    let model_ids_env = first_context_env(
        context,
        [
            "BCODE_XAI_MODELS",
            "XAI_MODELS",
            "BCODE_OPENAI_MODELS",
            "OPENAI_MODELS",
        ],
    );
    let mut model_ids = model_ids_env
        .as_deref()
        .map_or_else(Vec::new, parse_model_list);
    let extra_model_ids = first_context_env(
        context,
        [
            "BCODE_XAI_EXTRA_MODELS",
            "XAI_EXTRA_MODELS",
            "BCODE_OPENAI_EXTRA_MODELS",
            "OPENAI_EXTRA_MODELS",
        ],
    )
    .map_or_else(Vec::new, |models| parse_model_list(&models));
    append_unique_model_ids(&mut model_ids, extra_model_ids);
    if let Some(default_model) = &default_model
        && !model_ids.contains(default_model)
    {
        model_ids.insert(0, default_model.clone());
    }

    // If any requested model is an xAI Grok model, force routing to the real xAI endpoint.
    // This prevents Codex/ChatGPT subscription auth from being used for xAI models,
    // which would otherwise produce a 400 from the Codex backend.
    let has_xai_model = model_ids.iter().any(|m| is_xai_model_id(m));
    let explicit_base_url = configured_base_url(context, &saved);
    let go_endpoint = explicit_base_url
        .as_deref()
        .is_some_and(opencode_go::is_go_endpoint);
    let force_xai = has_xai_model && !go_endpoint;

    let (mut auth, auth_diagnostics) = openai_auth_settings(&saved, context);
    if force_xai && matches!(auth, AuthSettings::ChatGpt { .. }) {
        // xAI models cannot use ChatGPT subscription auth; force Missing so we get a clear error.
        auth = AuthSettings::Missing;
    }
    let base_url = explicit_base_url.unwrap_or_else(|| {
        if xai_mode || force_xai {
            DEFAULT_XAI_BASE_URL.to_string()
        } else {
            DEFAULT_BASE_URL.to_string()
        }
    });
    let (dialect, dialect_source) = if force_xai {
        // xAI models must use the Responses API against api.x.ai; never Codex.
        (
            OpenAiCompatibleDialect::ResponsesApi,
            DialectSource::XaiModel,
        )
    } else {
        resolve_dialect(&auth, context)
    };

    let request_timeout = optional_duration_from_context_or_env(
        context,
        "request_timeout_secs",
        "openai.request_timeout_secs",
        [
            "BCODE_XAI_REQUEST_TIMEOUT_SECS",
            "XAI_REQUEST_TIMEOUT_SECS",
            "BCODE_OPENAI_REQUEST_TIMEOUT_SECS",
            "OPENAI_REQUEST_TIMEOUT_SECS",
        ],
    );
    Settings {
        auth,
        auth_diagnostics,
        dialect,
        dialect_source,
        base_url,
        default_model,
        fallback_model,
        model_ids,
        model_ids_are_explicit: model_ids_env.is_some(),
        catalog_provider_id: context
            .settings
            .get(bcode_model::CATALOG_PROVIDER_ID_SETTING)
            .map(String::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string),
        request_timeout,
        live_discovery_disabled: context
            .settings
            .get("live_discovery")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("false") || v.trim() == "0"),
        reasoning_replay: ReasoningReplay::from_setting(
            first_context_or_env(
                context,
                chat_reasoning::REPLAY_SETTING,
                "openai.reasoning_replay",
                ["BCODE_OPENAI_REASONING_REPLAY", "OPENAI_REASONING_REPLAY"],
            )
            .as_deref(),
        ),
    }
}

#[derive(Debug, Default)]
struct SavedOpenAiAuth {
    values: BTreeMap<String, String>,
    mode: Option<AuthMode>,
    profile: Option<String>,
    vault: Option<std::path::PathBuf>,
}

fn saved_openai_auth_is_chatgpt(saved: &SavedOpenAiAuth) -> bool {
    matches!(saved.mode, Some(AuthMode::ChatGpt))
        || saved
            .values
            .get("BCODE_OPENAI_AUTH_MODE")
            .is_some_and(|mode| mode == "chatgpt")
        || saved.values.contains_key("BCODE_OPENAI_CODEX_ACCESS_TOKEN")
}

fn saved_has_xai_keys(saved: &SavedOpenAiAuth) -> bool {
    saved.values.contains_key("BCODE_XAI_API_KEY")
        || saved.values.contains_key("XAI_API_KEY")
        || saved.values.contains_key("BCODE_XAI_CODEX_ACCESS_TOKEN") // unlikely but for symmetry
}

fn env_has_xai_keys(context: &ProviderRequestContext) -> bool {
    context_auth_env_value(context, "BCODE_XAI_API_KEY").is_some()
        || context_auth_env_value(context, "XAI_API_KEY").is_some()
}

fn context_has_chatgpt_auth(context: &ProviderRequestContext) -> bool {
    context_auth_env_value(context, "BCODE_OPENAI_CODEX_ACCESS_TOKEN").is_some()
        || context_auth_env_value(context, "BCODE_OPENAI_AUTH_MODE")
            .is_some_and(|mode| mode == "chatgpt")
}

fn configured_base_url(
    context: &ProviderRequestContext,
    saved: &SavedOpenAiAuth,
) -> Option<String> {
    first_context_or_env(
        context,
        "base_url",
        "openai.base_url",
        [
            "BCODE_XAI_BASE_URL",
            "XAI_BASE_URL",
            "BCODE_OPENAI_BASE_URL",
            "OPENAI_BASE_URL",
        ],
    )
    .or_else(|| saved.values.get("BCODE_XAI_BASE_URL").cloned())
    .or_else(|| saved.values.get("XAI_BASE_URL").cloned())
    .or_else(|| saved.values.get("BCODE_OPENAI_BASE_URL").cloned())
    .or_else(|| saved.values.get("OPENAI_BASE_URL").cloned())
}

#[allow(clippy::too_many_lines)]
fn openai_auth_settings(
    saved: &SavedOpenAiAuth,
    context: &ProviderRequestContext,
) -> (AuthSettings, AuthDiagnostics) {
    let go_endpoint = configured_base_url(context, saved)
        .as_deref()
        .is_some_and(opencode_go::is_go_endpoint);
    let go_selected = context
        .settings
        .get(bcode_model::CATALOG_PROVIDER_ID_SETTING)
        .is_some_and(|provider| provider == "opencode-go");
    if go_endpoint || go_selected {
        if !go_endpoint {
            return (AuthSettings::Missing, AuthDiagnostics {
                source: "missing".to_owned(), mode: "api_key".to_owned(),
                detail: "OpenCode Go requires its dedicated HTTPS Go endpoint; refusing credentials for another route".to_owned(),
            });
        }
        if let Some(auth) = &context.auth {
            if let Some(key) = auth.credentials.get("api_key") {
                return (
                    AuthSettings::ApiKey(key.value.clone()),
                    AuthDiagnostics {
                        source: "runtime_auth".to_owned(),
                        mode: "api_key".to_owned(),
                        detail: "selected OpenCode Go API key".to_owned(),
                    },
                );
            }
        } else if let Some((source, key)) =
            declared_api_key_env_value(context, "BCODE_OPENCODE_GO_API_KEY")
        {
            return (
                AuthSettings::ApiKey(key),
                AuthDiagnostics {
                    source,
                    mode: "api_key".to_owned(),
                    detail: "OpenCode Go API key environment".to_owned(),
                },
            );
        }
        return (
            AuthSettings::Missing,
            AuthDiagnostics {
                source: "missing".to_owned(),
                mode: "api_key".to_owned(),
                detail:
                    "run `bcode auth login opencode-go` to configure an OpenCode Console API key"
                        .to_owned(),
            },
        );
    }
    let allow_saved_auth = context.auth.is_none();
    if let Some(auth) = &context.auth {
        if let Some(api_key) = auth.credentials.get("api_key") {
            return (
                AuthSettings::ApiKey(api_key.value.clone()),
                AuthDiagnostics {
                    source: "runtime_auth".to_string(),
                    mode: auth.scheme.clone().unwrap_or_else(|| "api_key".to_string()),
                    detail: auth.profile.as_ref().map_or_else(
                        || "runtime auth credential 'api_key'".to_string(),
                        |profile| format!("runtime auth profile '{profile}' credential 'api_key'"),
                    ),
                },
            );
        }
        if auth.credentials.contains_key("access_token") {
            return semantic_chatgpt_auth_settings(auth);
        }
    }
    if let Some(api_key_env) = configured_api_key_env(context) {
        if let Some(api_key) = context_auth_env_value(context, &api_key_env) {
            return (
                AuthSettings::ApiKey(api_key),
                AuthDiagnostics {
                    source: "runtime_context".to_string(),
                    mode: "api_key".to_string(),
                    detail: format!("configured API key environment variable {api_key_env}"),
                },
            );
        }
        if allow_saved_auth && let Some(api_key) = saved.values.get(&api_key_env).cloned() {
            return (
                AuthSettings::ApiKey(api_key),
                saved_auth_diagnostics(
                    saved,
                    "api_key",
                    &format!("saved sshenv API key {api_key_env}"),
                ),
            );
        }
    }
    // XAI takes precedence for generic OpenAI-compatible usage (xAI, Grok, etc.)
    if let Some((source, api_key)) = declared_api_key_env_value(context, "BCODE_XAI_API_KEY") {
        return (
            AuthSettings::ApiKey(api_key),
            AuthDiagnostics {
                source: "environment".to_string(),
                mode: "api_key (xai)".to_string(),
                detail: format!("environment variable {source}"),
            },
        );
    }
    if allow_saved_auth && let Some(api_key) = saved.values.get("BCODE_XAI_API_KEY").cloned() {
        return (
            AuthSettings::ApiKey(api_key),
            saved_auth_diagnostics(
                saved,
                "api_key (xai)",
                "saved sshenv API key BCODE_XAI_API_KEY",
            ),
        );
    }
    if allow_saved_auth && let Some(api_key) = saved.values.get("XAI_API_KEY").cloned() {
        return (
            AuthSettings::ApiKey(api_key),
            saved_auth_diagnostics(saved, "api_key (xai)", "saved sshenv API key XAI_API_KEY"),
        );
    }
    if let Some((source, api_key)) = declared_api_key_env_value(context, "BCODE_OPENAI_API_KEY") {
        return (
            AuthSettings::ApiKey(api_key),
            AuthDiagnostics {
                source: "environment".to_string(),
                mode: "api_key".to_string(),
                detail: format!("environment variable {source}"),
            },
        );
    }
    if allow_saved_auth && let Some(api_key) = saved.values.get("BCODE_OPENAI_API_KEY").cloned() {
        return (
            AuthSettings::ApiKey(api_key),
            saved_auth_diagnostics(
                saved,
                "api_key",
                "saved sshenv API key BCODE_OPENAI_API_KEY",
            ),
        );
    }
    if allow_saved_auth && let Some(api_key) = saved.values.get("OPENAI_API_KEY").cloned() {
        return (
            AuthSettings::ApiKey(api_key),
            saved_auth_diagnostics(saved, "api_key", "saved sshenv API key OPENAI_API_KEY"),
        );
    }
    if context_has_chatgpt_auth(context) {
        return context_chatgpt_auth_settings(context);
    }
    let saved_mode = saved
        .values
        .get("BCODE_OPENAI_AUTH_MODE")
        .map(String::as_str);
    if allow_saved_auth && (saved_openai_auth_is_chatgpt(saved) || saved_mode == Some("chatgpt")) {
        return saved_chatgpt_auth_settings(saved);
    }
    (
        AuthSettings::Missing,
        AuthDiagnostics {
            source: "missing".to_string(),
            mode: saved
                .mode
                .as_ref()
                .map_or("unknown", |mode| match mode {
                    AuthMode::ApiKey => "api_key",
                    AuthMode::ChatGpt => "chatgpt",
                })
                .to_string(),
            detail: saved.profile.as_ref().map_or_else(
                || {
                    "no saved OpenAI-compatible auth profile and no API key environment variable"
                        .to_string()
                },
                |profile| format!("saved profile '{profile}' did not contain usable credentials"),
            ),
        },
    )
}

fn configured_api_key_env(context: &ProviderRequestContext) -> Option<String> {
    context
        .settings
        .get("openai.api_key_env")
        .or_else(|| context.settings.get("api_key_env"))
        .filter(|value| !value.trim().is_empty())
        .cloned()
}

fn semantic_chatgpt_auth_settings(
    auth: &bcode_model::ProviderAuthContext,
) -> (AuthSettings, AuthDiagnostics) {
    let profile = auth.profile.clone();
    let Some(access_token) = auth
        .credentials
        .get("access_token")
        .map(|credential| credential.value.clone())
    else {
        return (
            AuthSettings::Missing,
            AuthDiagnostics {
                source: "runtime_auth".to_string(),
                mode: "chatgpt".to_string(),
                detail: profile.as_ref().map_or_else(
                    || "runtime auth did not contain access_token".to_string(),
                    |profile| {
                        format!("runtime auth profile '{profile}' did not contain access_token")
                    },
                ),
            },
        );
    };
    let id_token = auth
        .credentials
        .get("id_token")
        .map(|credential| credential.value.as_str());
    let account_id = auth
        .credentials
        .get("account_id")
        .map(|credential| credential.value.clone())
        .or_else(|| id_token.and_then(chatgpt_account_id_from_access_token))
        .or_else(|| chatgpt_account_id_from_access_token(&access_token));
    (
        AuthSettings::ChatGpt {
            access_token,
            refresh_token: auth
                .credentials
                .get("refresh_token")
                .map(|credential| credential.value.clone()),
            expires_at: auth
                .credentials
                .get("expires_at")
                .and_then(|credential| credential.value.parse().ok()),
            account_id,
            profile: profile.clone(),
        },
        AuthDiagnostics {
            source: if auth.backend.as_deref() == Some("external") {
                "external".to_string()
            } else {
                "runtime_auth".to_string()
            },
            mode: "chatgpt".to_string(),
            detail: profile.as_ref().map_or_else(
                || "runtime semantic ChatGPT/Codex auth".to_owned(),
                |profile| format!("runtime semantic ChatGPT/Codex auth from profile '{profile}'"),
            ),
        },
    )
}

fn context_chatgpt_auth_settings(
    context: &ProviderRequestContext,
) -> (AuthSettings, AuthDiagnostics) {
    let profile = context_auth_env_value(context, "BCODE_OPENAI_AUTH_PROFILE")
        .or_else(|| context.auth_profile.clone());
    let Some(access_token) = context_auth_env_value(context, "BCODE_OPENAI_CODEX_ACCESS_TOKEN")
    else {
        return (
            AuthSettings::Missing,
            AuthDiagnostics {
                source: "runtime_context".to_string(),
                mode: "chatgpt".to_string(),
                detail: profile.as_ref().map_or_else(
                    || "runtime ChatGPT auth did not contain an access token".to_string(),
                    |profile| {
                        format!(
                            "runtime auth profile '{profile}' did not contain BCODE_OPENAI_CODEX_ACCESS_TOKEN"
                        )
                    },
                ),
            },
        );
    };
    let account_id = context_auth_env_value(context, "BCODE_OPENAI_CODEX_ACCOUNT_ID")
        .or_else(|| {
            context_auth_env_value(context, "BCODE_OPENAI_CODEX_ID_TOKEN")
                .and_then(|token| chatgpt_account_id_from_access_token(&token))
        })
        .or_else(|| chatgpt_account_id_from_access_token(&access_token));
    (
        AuthSettings::ChatGpt {
            access_token,
            refresh_token: context_auth_env_value(context, "BCODE_OPENAI_CODEX_REFRESH_TOKEN"),
            expires_at: context_auth_env_value(context, "BCODE_OPENAI_CODEX_EXPIRES_AT")
                .and_then(|value| value.parse().ok()),
            account_id,
            profile: profile.clone(),
        },
        AuthDiagnostics {
            source: "runtime_context".to_string(),
            mode: "chatgpt".to_string(),
            detail: profile.as_ref().map_or_else(
                || "runtime ChatGPT/Codex auth".to_owned(),
                |profile| format!("runtime ChatGPT/Codex auth from profile '{profile}'"),
            ),
        },
    )
}

fn context_auth_env_value(context: &ProviderRequestContext, name: &str) -> Option<String> {
    context
        .env
        .get(name)
        .filter(|value| !value.is_empty())
        .cloned()
        .or_else(|| env_value(name))
}

fn context_env_value(context: &ProviderRequestContext, name: &str) -> Option<String> {
    context
        .env
        .get(name)
        .filter(|value| !value.is_empty())
        .cloned()
        .or_else(|| env_value(name))
}

fn env_value(name: &str) -> Option<String> {
    match std::env::var(name) {
        Ok(value) if !value.is_empty() => Some(value),
        _ => None,
    }
}

fn saved_auth_diagnostics(
    saved: &SavedOpenAiAuth,
    mode: &str,
    credential_description: &str,
) -> AuthDiagnostics {
    let location = match (&saved.profile, &saved.vault) {
        (Some(profile), Some(vault)) => format!(
            "{credential_description} from profile '{profile}' in vault {}",
            display_from_current_dir(vault)
        ),
        (Some(profile), None) => {
            format!("{credential_description} from profile '{profile}'")
        }
        (None, Some(vault)) => format!(
            "{credential_description} from vault {}",
            display_from_current_dir(vault)
        ),
        (None, None) => credential_description.to_string(),
    };
    AuthDiagnostics {
        source: "sshenv".to_string(),
        mode: mode.to_string(),
        detail: location,
    }
}

fn saved_chatgpt_auth_settings(saved: &SavedOpenAiAuth) -> (AuthSettings, AuthDiagnostics) {
    let Some(access_token) = saved.values.get("BCODE_OPENAI_CODEX_ACCESS_TOKEN").cloned() else {
        return (
            AuthSettings::Missing,
            saved_auth_diagnostics(
                saved,
                "chatgpt",
                "saved sshenv ChatGPT/Codex auth without an access token",
            ),
        );
    };
    let account_id = saved
        .values
        .get("BCODE_OPENAI_CODEX_ACCOUNT_ID")
        .cloned()
        .or_else(|| {
            saved
                .values
                .get("BCODE_OPENAI_CODEX_ID_TOKEN")
                .and_then(|token| chatgpt_account_id_from_access_token(token))
        })
        .or_else(|| chatgpt_account_id_from_access_token(&access_token));
    (
        AuthSettings::ChatGpt {
            access_token,
            refresh_token: saved
                .values
                .get("BCODE_OPENAI_CODEX_REFRESH_TOKEN")
                .cloned(),
            expires_at: saved
                .values
                .get("BCODE_OPENAI_CODEX_EXPIRES_AT")
                .map(|value| value.parse().unwrap_or(0)),
            account_id,
            profile: saved.profile.clone(),
        },
        saved_auth_diagnostics(saved, "chatgpt", "saved sshenv ChatGPT/Codex auth"),
    )
}

#[derive(Deserialize)]
struct OpenAiOauthTokenResponse {
    access_token: String,
    #[serde(default)]
    id_token: Option<String>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
}

/// Prints no field, since they hold the tokens.
impl std::fmt::Debug for OpenAiOauthTokenResponse {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OpenAiOauthTokenResponse")
            .finish_non_exhaustive()
    }
}

impl OpenAiCompatibleProviderPlugin {
    fn validate_chatgpt_refresh(settings: &Settings) -> Result<String, ProviderError> {
        match &settings.auth {
            AuthSettings::Missing | AuthSettings::ApiKey(_) => Ok("not_applicable".to_string()),
            AuthSettings::ChatGpt {
                expires_at: None, ..
            } => Ok("not_checked_no_expiry".to_string()),
            AuthSettings::ChatGpt {
                expires_at: Some(expires_at),
                refresh_token,
                ..
            } => {
                let now = unix_timestamp();
                if *expires_at > now + 60 {
                    return Ok(format!("not_needed_expires_in_{}s", expires_at - now));
                }
                if refresh_token.is_none() {
                    let mut error = provider_error(
                        "missing_refresh_token",
                        ProviderErrorCategory::Auth,
                        "saved ChatGPT/Codex access token is expired or expiring soon and no refresh token is saved; run `bcode auth login openai --method chatgpt` again",
                    );
                    error.failure = Some(Box::new(openai_failure_context(
                        settings,
                        bcode_model::ProviderFailureCapability::TokenRefresh,
                        "run `bcode auth login openai --method chatgpt` again to replace the expired credential",
                    )));
                    return Err(error);
                }
                let mut error = provider_error(
                    "token_refresh_required",
                    ProviderErrorCategory::Auth,
                    "saved ChatGPT/Codex credentials require refresh through an invocation with durable host credential custody",
                );
                error.failure = Some(Box::new(openai_failure_context(
                    settings,
                    bcode_model::ProviderFailureCapability::TokenRefresh,
                    "refresh this auth profile through a custody-capable provider invocation; reconnect if refresh is unavailable",
                )));
                Err(error)
            }
        }
    }
}

fn apply_settings_auth_to_context(settings: &Settings, context: &mut ProviderRequestContext) {
    let AuthSettings::ChatGpt {
        access_token,
        refresh_token,
        expires_at,
        account_id,
        ..
    } = &settings.auth
    else {
        return;
    };
    let Some(auth) = context.auth.as_mut() else {
        return;
    };
    auth.credentials.insert(
        "access_token".to_owned(),
        bcode_model::ProviderAuthCredential {
            value: access_token.clone(),
            source: None,
        },
    );
    for (credential_id, value) in [
        ("refresh_token", refresh_token.clone()),
        ("expires_at", expires_at.map(|value| value.to_string())),
        ("account_id", account_id.clone()),
    ] {
        if let Some(value) = value {
            auth.credentials.insert(
                credential_id.to_owned(),
                bcode_model::ProviderAuthCredential {
                    value,
                    source: None,
                },
            );
        } else {
            auth.credentials.remove(credential_id);
        }
    }
}

#[derive(Clone)]
struct RefreshedChatGptAuth {
    access_token: String,
    refresh_token: String,
    expires_at: u64,
    id_token: Option<String>,
    account_id: Option<String>,
}

impl std::fmt::Debug for RefreshedChatGptAuth {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RefreshedChatGptAuth")
            .finish_non_exhaustive()
    }
}

/// Wait until the host cancels an operation.
async fn wait_cancelled(cancellation: &ServiceCancellation) {
    let waiter = cancellation.waiter();
    std::future::poll_fn(|cx| waiter.poll_cancelled(cx)).await;
}

/// Where expired `ChatGPT` credentials are refreshed.
fn codex_token_url() -> String {
    #[cfg(test)]
    if let Some(url) = refresh::tests::token_url() {
        return url;
    }
    OPENAI_CODEX_TOKEN_URL.to_owned()
}

async fn refresh_chatgpt_auth_if_needed_at(
    settings: &mut Settings,
    token_url: &str,
    gate: refresh::DispatchGate,
) -> Result<Option<RefreshedChatGptAuth>, ProviderError> {
    let AuthSettings::ChatGpt {
        refresh_token,
        expires_at,
        profile,
        ..
    } = &settings.auth
    else {
        return Ok(None);
    };
    let Some(expires_at) = expires_at else {
        return Ok(None);
    };
    if *expires_at > unix_timestamp() + 60 {
        return Ok(None);
    }
    let Some(refresh_token) = refresh_token
        .as_deref()
        .filter(|token| !token.trim().is_empty())
    else {
        return Err(provider_error(
            "token_refresh_requires_reconnect",
            ProviderErrorCategory::Auth,
            "ChatGPT credentials have expired; reconnect this auth profile",
        ));
    };
    if profile
        .as_deref()
        .is_none_or(|profile| profile.trim().is_empty())
    {
        return Err(provider_error(
            "token_refresh_persist_failed",
            ProviderErrorCategory::Auth,
            "credential refresh requires an owned auth profile",
        ));
    }
    let refreshed = refresh_openai_codex_token_at(token_url, refresh_token, gate).await?;
    let next_refresh_token = refreshed
        .refresh_token
        .clone()
        .unwrap_or_else(|| refresh_token.to_owned());
    let next_expires_at = refreshed_token_expiry(unix_timestamp(), refreshed.expires_in)?;
    let account_id = refreshed
        .id_token
        .as_deref()
        .and_then(chatgpt_account_id_from_access_token)
        .or_else(|| chatgpt_account_id_from_access_token(&refreshed.access_token));
    let update = RefreshedChatGptAuth {
        access_token: refreshed.access_token.clone(),
        refresh_token: next_refresh_token.clone(),
        expires_at: next_expires_at,
        id_token: refreshed.id_token,
        account_id: account_id.clone(),
    };
    settings.auth = AuthSettings::ChatGpt {
        access_token: refreshed.access_token,
        refresh_token: Some(next_refresh_token),
        expires_at: Some(next_expires_at),
        account_id,
        profile: profile.clone(),
    };
    Ok(Some(update))
}

fn refreshed_token_expiry(now: u64, expires_in: Option<u64>) -> Result<u64, ProviderError> {
    expires_in
        .filter(|lifetime| *lifetime > 0)
        .and_then(|lifetime| now.checked_add(lifetime))
        .ok_or_else(|| {
            provider_error(
                "token_refresh_decode_failed",
                ProviderErrorCategory::ProviderInternal,
                "credential refresh returned an invalid expiration",
            )
        })
}

fn credential_update_result(
    stored: Result<bcode_provider_auth_models::AuthCredentialUpdateResponse, NestedServiceError>,
    expected_credentials: &BTreeSet<String>,
) -> Result<(), ProviderError> {
    let error = match stored {
        Ok(response) => {
            let complete = response.schema_version
                == bcode_provider_auth_models::AUTH_CREDENTIAL_UPDATE_SCHEMA_VERSION
                && response.updated_credentials.len() == expected_credentials.len()
                && response
                    .updated_credentials
                    .into_iter()
                    .collect::<BTreeSet<_>>()
                    == *expected_credentials;
            if complete {
                return Ok(());
            }
            provider_error(
                "token_refresh_persist_failed",
                ProviderErrorCategory::ProviderInternal,
                "host returned an invalid credential update response",
            )
        }
        Err(NestedServiceError::Failed { code, .. }) => {
            let (code, message) = match code.as_str() {
                "auth_vault_unavailable" => (
                    "auth_vault_unavailable",
                    "credential custody is unavailable; unlock or reconnect the profile",
                ),
                "auth_device_seal_required" => (
                    "auth_device_seal_required",
                    "credential custody requires device-seal authorization",
                ),
                "auth_credential_write_failed" => (
                    "auth_credential_write_failed",
                    "credential custody could not persist the update",
                ),
                _ => (
                    "token_refresh_persist_failed",
                    "host credential update failed",
                ),
            };
            provider_error(code, ProviderErrorCategory::Auth, message)
        }
        Err(NestedServiceError::Cancelled) => provider_error(
            "token_refresh_persist_cancelled",
            ProviderErrorCategory::Cancelled,
            "host credential update was cancelled",
        ),
        Err(NestedServiceError::Unsupported) => provider_error(
            "token_refresh_persist_failed",
            ProviderErrorCategory::Auth,
            "host credential update is unavailable",
        ),
        Err(NestedServiceError::Host(_)) => provider_error(
            "token_refresh_requires_reconnect",
            ProviderErrorCategory::Auth,
            "credential refresh custody transport failed; reconnect this auth profile",
        ),
    };
    Err(error)
}

const MAX_TOKEN_RESPONSE_BYTES: usize = 64 * 1024;

async fn refresh_openai_codex_token_at(
    token_url: &str,
    refresh_token: &str,
    gate: refresh::DispatchGate,
) -> Result<OpenAiOauthTokenResponse, ProviderError> {
    let params = [
        ("grant_type", "refresh_token"),
        ("client_id", OPENAI_CODEX_CLIENT_ID),
        ("refresh_token", refresh_token),
    ];
    let failed = |error: reqwest::Error| reqwest_provider_error("token_refresh_failed", &error);
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        // Within the host's lease on an attempt that sent nothing yet.
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(failed)?;
    let mut request = client
        .post(token_url)
        .form(&params)
        .build()
        .map_err(failed)?;
    let body = request
        .body()
        .and_then(reqwest::Body::as_bytes)
        .map_or_else(Vec::new, <[u8]>::to_vec);
    // The gated body is a stream, whose length the client cannot know.
    request
        .headers_mut()
        .insert(reqwest::header::CONTENT_LENGTH, body.len().into());
    *request.body_mut() = Some(gate.body(body));
    let mut response = client.execute(request).await.map_err(failed)?;
    let status = response.status();
    let headers = response.headers().clone();
    if headers
        .get("cf-mitigated")
        .is_some_and(|value| value == "challenge")
        || matches!(status.as_u16(), 401 | 403 | 429 | 500..=599)
    {
        return Err(refresh_error_from_response(status.as_u16(), &headers, ""));
    }
    let incompatible = || {
        provider_error(
            "token_refresh_decode_failed",
            ProviderErrorCategory::ProviderInternal,
            "credential refresh returned an incompatible response",
        )
    };
    if status.is_redirection() {
        return Err(incompatible());
    }
    if !status.is_success() {
        // The status alone settles the outcome, so an unreadable body does not matter.
        let body = refresh_response_body(&mut response).await.unwrap_or(None);
        return Err(refresh_error_from_response(
            status.as_u16(),
            &headers,
            &body.unwrap_or_default(),
        ));
    }
    let body = refresh_response_body(&mut response)
        .await
        .map_err(|error| reqwest_provider_error("token_refresh_response_failed", &error))?
        .ok_or_else(incompatible)?;
    decode_refreshed_token_response(&body)
}

/// Read a bounded text response; `None` when it is too large or not text.
async fn refresh_response_body(
    response: &mut reqwest::Response,
) -> Result<Option<String>, reqwest::Error> {
    if response
        .content_length()
        .is_some_and(|length| length > MAX_TOKEN_RESPONSE_BYTES as u64)
    {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > MAX_TOKEN_RESPONSE_BYTES.saturating_sub(bytes.len()) {
            return Ok(None);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8(bytes).ok())
}

/// Whether `error` is an answer of the token endpoint after which a later refresh may use the same
/// credential. A refusal did not rotate it. After a server error it may be used up, but then the
/// retry is refused and asks for the sign-in that would be needed anyway. A lost answer and an
/// unusable success are no such answers.
fn refresh_was_answered(error: &ProviderError) -> bool {
    matches!(
        error.code.as_str(),
        "token_refresh_requires_reconnect"
            | "token_refresh_access_challenge"
            | "token_refresh_access_denied"
            | "token_refresh_rate_limited"
            | "token_refresh_rejected"
            | "token_refresh_transient"
    )
}

fn refresh_error_from_response(status: u16, headers: &HeaderMap, body: &str) -> ProviderError {
    if headers
        .get("cf-mitigated")
        .is_some_and(|value| value == "challenge")
    {
        return provider_error(
            "token_refresh_access_challenge",
            ProviderErrorCategory::Auth,
            "credential refresh encountered an access challenge; retry after resolving provider access",
        );
    }
    let invalid_grant = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("error")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        })
        .is_some_and(|code| code == "invalid_grant");
    let (code, category, message) = match status {
        400 if invalid_grant => (
            "token_refresh_requires_reconnect",
            ProviderErrorCategory::Auth,
            "ChatGPT refresh credentials are no longer valid; reconnect this auth profile",
        ),
        401 => (
            "token_refresh_requires_reconnect",
            ProviderErrorCategory::Auth,
            "ChatGPT refresh authentication failed; reconnect this auth profile",
        ),
        400 | 404 => (
            "token_refresh_rejected",
            ProviderErrorCategory::Auth,
            "credential refresh was rejected",
        ),
        403 => (
            "token_refresh_access_denied",
            ProviderErrorCategory::Auth,
            "credential refresh access was denied",
        ),
        429 => (
            "token_refresh_rate_limited",
            ProviderErrorCategory::RateLimit,
            "credential refresh was rate limited; retry later",
        ),
        500..=599 => (
            "token_refresh_transient",
            ProviderErrorCategory::Overloaded,
            "credential refresh service is temporarily unavailable",
        ),
        _ => (
            "token_refresh_failed",
            ProviderErrorCategory::ProviderInternal,
            "credential refresh request failed",
        ),
    };
    let mut error = provider_error(code, category, message);
    if matches!(
        category,
        ProviderErrorCategory::RateLimit | ProviderErrorCategory::Overloaded
    ) {
        error.retry = retry_hint_from_response(Some(headers), "").map(Box::new);
    }
    error
}

fn decode_refreshed_token_response(body: &str) -> Result<OpenAiOauthTokenResponse, ProviderError> {
    let response: OpenAiOauthTokenResponse = serde_json::from_str(body).map_err(|_| {
        provider_error(
            "token_refresh_decode_failed",
            ProviderErrorCategory::ProviderInternal,
            "credential refresh returned an incompatible response",
        )
    })?;
    if response.access_token.trim().is_empty()
        || response
            .refresh_token
            .as_ref()
            .is_some_and(|token| token.trim().is_empty())
        || response.expires_in == Some(0)
    {
        return Err(provider_error(
            "token_refresh_decode_failed",
            ProviderErrorCategory::ProviderInternal,
            "credential refresh returned unusable credentials",
        ));
    }
    Ok(response)
}

fn chatgpt_account_id_from_access_token(token: &str) -> Option<String> {
    let payload = token.split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD.decode(payload).ok()?;
    let claims = serde_json::from_slice::<serde_json::Value>(&bytes).ok()?;
    claims
        .get("chatgpt_account_id")
        .or_else(|| {
            claims
                .get("https://api.openai.com/auth")
                .and_then(|auth| auth.get("chatgpt_account_id"))
        })
        .and_then(serde_json::Value::as_str)
        .filter(|account| !account.trim().is_empty())
        .map(ToString::to_string)
}

fn unix_timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

fn parse_model_list(models: &str) -> Vec<String> {
    models
        .split(',')
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn append_unique_model_ids(
    model_ids: &mut Vec<String>,
    extra_model_ids: impl IntoIterator<Item = String>,
) {
    for model_id in extra_model_ids {
        if !model_ids.contains(&model_id) {
            model_ids.push(model_id);
        }
    }
}

fn append_missing_model_items(models: &mut Vec<ModelResponseItem>, model_ids: &[String]) {
    for model_id in model_ids {
        if models.iter().all(|model| model.id != *model_id) {
            models.push(ModelResponseItem {
                id: model_id.clone(),
                created: None,
                metadata: BTreeMap::new(),
            });
        }
    }
}

fn first_context_env<const N: usize>(
    context: &ProviderRequestContext,
    env_names: [&str; N],
) -> Option<String> {
    env_names
        .into_iter()
        .find_map(|name| context_env_value(context, name))
}

fn first_context_or_env<const N: usize>(
    context: &ProviderRequestContext,
    key: &str,
    namespaced_key: &str,
    env_names: [&str; N],
) -> Option<String> {
    context
        .settings
        .get(namespaced_key)
        .or_else(|| context.settings.get(key))
        .filter(|value| !value.trim().is_empty())
        .cloned()
        .or_else(|| first_context_env(context, env_names))
}

fn optional_duration_from_context_or_env<const N: usize>(
    context: &ProviderRequestContext,
    key: &str,
    namespaced_key: &str,
    env_names: [&str; N],
) -> Option<Duration> {
    first_context_or_env(context, key, namespaced_key, env_names)
        .as_deref()
        .and_then(parse_positive_duration_secs)
}

fn parse_positive_duration_secs(value: &str) -> Option<Duration> {
    let secs = value.trim().parse::<u64>().ok()?;
    (secs > 0).then(|| Duration::from_secs(secs))
}

fn resolve_dialect(
    auth: &AuthSettings,
    context: &ProviderRequestContext,
) -> (OpenAiCompatibleDialect, DialectSource) {
    if matches!(auth, AuthSettings::ChatGpt { .. }) {
        return (
            OpenAiCompatibleDialect::ChatGptCodex,
            DialectSource::ChatGptAuth,
        );
    }
    let configured = context
        .settings
        .get(OPENAI_NAMESPACED_DIALECT_SETTING)
        .or_else(|| context.settings.get(OPENAI_DIALECT_SETTING))
        .filter(|value| !value.trim().is_empty())
        .map(|value| (value.clone(), DialectSource::ProviderSetting))
        .or_else(|| {
            first_context_env(context, ["BCODE_OPENAI_DIALECT", "OPENAI_DIALECT"])
                .map(|value| (value, DialectSource::Environment))
        });
    let Some((value, source)) = configured else {
        return (
            OpenAiCompatibleDialect::ChatCompletions,
            DialectSource::Default,
        );
    };
    parse_dialect(&value).map_or(
        (
            OpenAiCompatibleDialect::ChatCompletions,
            DialectSource::UnrecognizedSetting,
        ),
        |dialect| (dialect, source),
    )
}

fn parse_dialect(value: &str) -> Option<OpenAiCompatibleDialect> {
    match value.trim().to_ascii_lowercase().as_str() {
        "chat_completions" | "chat-completions" | "chat" | "completions" => {
            Some(OpenAiCompatibleDialect::ChatCompletions)
        }
        "responses_api" | "responses-api" | "responses" | "openai_responses" => {
            Some(OpenAiCompatibleDialect::ResponsesApi)
        }
        "chatgpt_codex" | "chatgpt-codex" | "codex" => Some(OpenAiCompatibleDialect::ChatGptCodex),
        _ => None,
    }
}

fn responses_endpoint(settings: &Settings) -> String {
    match settings.dialect {
        OpenAiCompatibleDialect::ChatGptCodex => OPENAI_CODEX_API_ENDPOINT.to_string(),
        OpenAiCompatibleDialect::ResponsesApi => {
            format!("{}/responses", settings.base_url.trim_end_matches('/'))
        }
        OpenAiCompatibleDialect::ChatCompletions => responses_or_chat_endpoint(settings),
    }
}

fn responses_or_chat_endpoint(settings: &Settings) -> String {
    match settings.dialect {
        OpenAiCompatibleDialect::ChatCompletions => {
            format!(
                "{}/chat/completions",
                settings.base_url.trim_end_matches('/')
            )
        }
        OpenAiCompatibleDialect::ResponsesApi => {
            format!("{}/responses", settings.base_url.trim_end_matches('/'))
        }
        OpenAiCompatibleDialect::ChatGptCodex => OPENAI_CODEX_API_ENDPOINT.to_string(),
    }
}

fn reqwest_provider_error(code: &'static str, error: &reqwest::Error) -> ProviderError {
    let category = if error.is_timeout() {
        ProviderErrorCategory::Timeout
    } else {
        ProviderErrorCategory::Network
    };
    let mut normalized = provider_error(
        code,
        category,
        if error.is_timeout() {
            "provider request timed out"
        } else {
            "provider network request failed"
        },
    );
    let transport_code = reqwest_transport_kind(error);
    normalized
        .diagnostic_context
        .insert("transport_kind".to_string(), transport_code.to_string());
    let chain = transport_error_chain(error);
    normalized.diagnostic_context.insert(
        "error_chain_depth".to_string(),
        chain.sources.len().to_string(),
    );
    if chain.truncated {
        normalized
            .diagnostic_context
            .insert("error_chain_truncated".to_string(), "true".to_string());
    }
    if let Some(root) = chain.sources.last() {
        let (root_source, root_code) =
            transport_error_source_identity(*root, chain.sources.len() - 1, chain.sources.len());
        normalized
            .diagnostic_context
            .insert("root_error_source".to_string(), root_source);
        normalized
            .diagnostic_context
            .insert("root_error_code".to_string(), root_code);
        normalized.diagnostic_context.insert(
            "root_error_message".to_string(),
            safe_transport_source_message(&root.to_string()),
        );
    }
    if let Some(stage) = transport_network_stage(&chain.sources, transport_code) {
        normalized
            .diagnostic_context
            .insert("network_stage".to_string(), stage.to_string());
    }
    if let Some(io_error) = preferred_io_error(&chain.sources) {
        normalized.diagnostic_context.insert(
            "io_error_kind".to_string(),
            io_error_kind_name(io_error.kind()).to_string(),
        );
        if let Some(os_error) = io_error.raw_os_error() {
            normalized
                .diagnostic_context
                .insert("os_error_code".to_string(), os_error.to_string());
        }
    }
    if let Some(tls_error) = chain
        .sources
        .iter()
        .find_map(|source| source.downcast_ref::<rustls::Error>())
    {
        normalized.diagnostic_context.insert(
            "tls_error_kind".to_string(),
            rustls_error_kind(tls_error).to_string(),
        );
    }
    normalized.sources.push(ProviderErrorSource {
        source: "reqwest".to_string(),
        code: Some(transport_code.to_string()),
        message: None,
    });
    normalized
        .sources
        .extend(transport_error_sources(&chain.sources));
    normalized
}

const MAX_TRANSPORT_ERROR_CHAIN_DEPTH: usize = 16;
const MAX_TRANSPORT_SOURCE_MESSAGE_CHARS: usize = 512;

struct TransportErrorChain<'a> {
    sources: Vec<&'a (dyn std::error::Error + 'static)>,
    truncated: bool,
}

fn transport_error_chain<'a>(
    error: &'a (dyn std::error::Error + 'static),
) -> TransportErrorChain<'a> {
    let mut chain = Vec::new();
    let mut source = nested_error_source(error);
    while let Some(current) = source
        && chain.len() < MAX_TRANSPORT_ERROR_CHAIN_DEPTH
    {
        chain.push(current);
        source = nested_error_source(current);
    }
    TransportErrorChain {
        sources: chain,
        truncated: source.is_some(),
    }
}

fn nested_error_source<'a>(
    error: &'a (dyn std::error::Error + 'static),
) -> Option<&'a (dyn std::error::Error + 'static)> {
    error.source().or_else(|| {
        error.downcast_ref::<std::io::Error>().and_then(|error| {
            error
                .get_ref()
                .map(|source| source as &(dyn std::error::Error + 'static))
        })
    })
}

fn preferred_io_error<'a>(
    chain: &[&'a (dyn std::error::Error + 'static)],
) -> Option<&'a std::io::Error> {
    let errors = chain
        .iter()
        .filter_map(|source| source.downcast_ref::<std::io::Error>())
        .collect::<Vec<_>>();
    errors
        .iter()
        .rev()
        .copied()
        .find(|error| error.kind() != std::io::ErrorKind::Other)
        .or_else(|| errors.last().copied())
}

fn transport_network_stage(
    chain: &[&(dyn std::error::Error + 'static)],
    transport_code: &str,
) -> Option<&'static str> {
    if chain
        .iter()
        .any(|source| source.downcast_ref::<rustls::Error>().is_some())
    {
        return Some("tls");
    }
    let messages = chain
        .iter()
        .map(|source| source.to_string().to_ascii_lowercase())
        .collect::<Vec<_>>();
    if messages.iter().any(|message| message.contains("dns")) {
        return Some("dns");
    }
    if messages
        .iter()
        .any(|message| message.contains("proxy") || message.contains("tunnel"))
    {
        return Some("proxy");
    }
    if transport_code == "connect"
        || messages
            .iter()
            .any(|message| message.contains("tcp") || message.contains("connect"))
    {
        return Some("tcp");
    }
    None
}

fn transport_error_sources(
    chain: &[&(dyn std::error::Error + 'static)],
) -> Vec<ProviderErrorSource> {
    chain
        .iter()
        .enumerate()
        .map(|(index, source)| {
            let (source_name, code) = transport_error_source_identity(*source, index, chain.len());
            ProviderErrorSource {
                source: source_name,
                code: Some(code),
                message: Some(safe_transport_source_message(&source.to_string())),
            }
        })
        .collect()
}

fn transport_error_source_identity(
    source: &(dyn std::error::Error + 'static),
    index: usize,
    chain_len: usize,
) -> (String, String) {
    if let Some(io_error) = source.downcast_ref::<std::io::Error>() {
        return (
            if index + 1 == chain_len {
                "io_root"
            } else {
                "io"
            }
            .to_string(),
            io_error_kind_name(io_error.kind()).to_string(),
        );
    }
    if let Some(tls_error) = source.downcast_ref::<rustls::Error>() {
        return (
            if index + 1 == chain_len {
                "rustls_root"
            } else {
                "rustls"
            }
            .to_string(),
            rustls_error_kind(tls_error).to_string(),
        );
    }
    let message = source.to_string().to_ascii_lowercase();
    let code = if message.contains("dns") {
        "dns"
    } else if message.contains("proxy") || message.contains("tunnel") {
        "proxy"
    } else if message.contains("tcp") {
        "tcp"
    } else if message.contains("connect") {
        "connect"
    } else if message.contains("certificate") || message.contains("tls") {
        "tls"
    } else {
        "unknown"
    };
    (
        if index + 1 == chain_len {
            "transport_root"
        } else {
            "transport"
        }
        .to_string(),
        code.to_string(),
    )
}

fn safe_transport_source_message(message: &str) -> String {
    let without_urls = redact_diagnostic_urls(message);
    let sanitized = sanitize_provider_diagnostic(&without_urls);
    let normalized = sanitized.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = normalized.chars();
    let prefix = chars
        .by_ref()
        .take(MAX_TRANSPORT_SOURCE_MESSAGE_CHARS)
        .collect::<String>();
    if chars.next().is_some() {
        format!("{prefix}…[TRUNCATED]")
    } else {
        prefix
    }
}

fn redact_diagnostic_urls(message: &str) -> String {
    let mut redacted = message.to_string();
    while let Some(start) = ["http://", "https://"]
        .into_iter()
        .filter_map(|scheme| redacted.find(scheme))
        .min()
    {
        let end = redacted[start..]
            .char_indices()
            .find_map(|(offset, character)| {
                (offset > 0
                    && (character.is_whitespace()
                        || matches!(character, ')' | ']' | '}' | ',' | ';' | '"' | '\'')))
                .then_some(start + offset)
            })
            .unwrap_or(redacted.len());
        redacted.replace_range(start..end, "[URL REDACTED]");
    }
    redacted
}

const fn io_error_kind_name(kind: std::io::ErrorKind) -> &'static str {
    match kind {
        std::io::ErrorKind::NotFound => "not_found",
        std::io::ErrorKind::PermissionDenied => "permission_denied",
        std::io::ErrorKind::ConnectionRefused => "connection_refused",
        std::io::ErrorKind::ConnectionReset => "connection_reset",
        std::io::ErrorKind::HostUnreachable => "host_unreachable",
        std::io::ErrorKind::NetworkUnreachable => "network_unreachable",
        std::io::ErrorKind::ConnectionAborted => "connection_aborted",
        std::io::ErrorKind::NotConnected => "not_connected",
        std::io::ErrorKind::AddrInUse => "address_in_use",
        std::io::ErrorKind::AddrNotAvailable => "address_not_available",
        std::io::ErrorKind::NetworkDown => "network_down",
        std::io::ErrorKind::BrokenPipe => "broken_pipe",
        std::io::ErrorKind::AlreadyExists => "already_exists",
        std::io::ErrorKind::WouldBlock => "would_block",
        std::io::ErrorKind::InvalidInput => "invalid_input",
        std::io::ErrorKind::InvalidData => "invalid_data",
        std::io::ErrorKind::TimedOut => "timed_out",
        std::io::ErrorKind::WriteZero => "write_zero",
        std::io::ErrorKind::StorageFull => "storage_full",
        std::io::ErrorKind::NotSeekable => "not_seekable",
        std::io::ErrorKind::QuotaExceeded => "quota_exceeded",
        std::io::ErrorKind::FileTooLarge => "file_too_large",
        std::io::ErrorKind::ResourceBusy => "resource_busy",
        std::io::ErrorKind::ExecutableFileBusy => "executable_file_busy",
        std::io::ErrorKind::Deadlock => "deadlock",
        std::io::ErrorKind::CrossesDevices => "crosses_devices",
        std::io::ErrorKind::TooManyLinks => "too_many_links",
        std::io::ErrorKind::InvalidFilename => "invalid_filename",
        std::io::ErrorKind::ArgumentListTooLong => "argument_list_too_long",
        std::io::ErrorKind::Interrupted => "interrupted",
        std::io::ErrorKind::Unsupported => "unsupported",
        std::io::ErrorKind::UnexpectedEof => "unexpected_eof",
        std::io::ErrorKind::OutOfMemory => "out_of_memory",
        _ => "other",
    }
}

const fn rustls_error_kind(error: &rustls::Error) -> &'static str {
    match error {
        rustls::Error::InvalidCertificate(certificate_error) => {
            rustls_certificate_error_kind(certificate_error)
        }
        rustls::Error::NoCertificatesPresented => "no_certificates_presented",
        rustls::Error::PeerIncompatible(_) => "peer_incompatible",
        rustls::Error::PeerMisbehaved(_) => "peer_misbehaved",
        rustls::Error::NoApplicationProtocol => "no_application_protocol",
        rustls::Error::AlertReceived(_) => "alert_received",
        _ => "tls_protocol_error",
    }
}

const fn rustls_certificate_error_kind(error: &rustls::CertificateError) -> &'static str {
    match error {
        rustls::CertificateError::BadEncoding => "certificate_bad_encoding",
        rustls::CertificateError::Expired | rustls::CertificateError::ExpiredContext { .. } => {
            "certificate_expired"
        }
        rustls::CertificateError::NotValidYet
        | rustls::CertificateError::NotValidYetContext { .. } => "certificate_not_valid_yet",
        rustls::CertificateError::Revoked => "certificate_revoked",
        rustls::CertificateError::UnhandledCriticalExtension => {
            "certificate_unhandled_critical_extension"
        }
        rustls::CertificateError::UnknownIssuer => "certificate_unknown_issuer",
        rustls::CertificateError::UnknownRevocationStatus => {
            "certificate_unknown_revocation_status"
        }
        rustls::CertificateError::ExpiredRevocationList => "certificate_expired_revocation_list",
        rustls::CertificateError::BadSignature => "certificate_bad_signature",
        rustls::CertificateError::NotValidForName
        | rustls::CertificateError::NotValidForNameContext { .. } => {
            "certificate_not_valid_for_name"
        }
        rustls::CertificateError::InvalidPurpose
        | rustls::CertificateError::InvalidPurposeContext { .. } => "certificate_invalid_purpose",
        rustls::CertificateError::InvalidOcspResponse => "certificate_invalid_ocsp_response",
        rustls::CertificateError::ApplicationVerificationFailure => {
            "certificate_application_verification_failure"
        }
        _ => "certificate_error",
    }
}

fn scrub_known_credentials(text: &str, secrets: &[&str]) -> String {
    let mut scrubbed = text.to_owned();
    for secret in secrets {
        if !secret.is_empty() && scrubbed.contains(secret) {
            scrubbed = scrubbed.replace(secret, "[REDACTED]");
        }
    }
    scrubbed
}

#[cfg(test)]
fn error_from_status(status: u16, body: &str) -> ProviderError {
    error_from_status_and_headers(status, None, body)
}

#[cfg(test)]
fn error_from_status_and_headers(
    status: u16,
    headers: Option<&HeaderMap>,
    body: &str,
) -> ProviderError {
    error_from_status_and_headers_with_secrets(status, headers, body, &[])
}

fn error_from_status_and_headers_with_secrets(
    status: u16,
    headers: Option<&HeaderMap>,
    body: &str,
    secrets: &[&str],
) -> ProviderError {
    let scrubbed_body = scrub_known_credentials(body, secrets);
    let parsed = parse_http_error(&scrubbed_body);
    let provider_detail = parsed
        .as_ref()
        .map(|error| sanitize_provider_diagnostic(&error.message));
    let message = provider_detail
        .clone()
        .unwrap_or_else(|| format!("provider request failed with HTTP status {status}"));
    let code = parsed
        .as_ref()
        .and_then(|error| error.code.clone().or_else(|| error.error_type.clone()))
        .unwrap_or_else(|| format!("http_{status}"));
    let error_type = parsed
        .as_ref()
        .and_then(|error| error.error_type.as_deref());
    let category = category_from_openai_error(status, &code, error_type, &message);
    let availability = model_availability::classify(status, &code, &message);
    let mut error = provider_error(code.clone(), category, message.clone());
    if status == 402 || is_credit_exhaustion_error(&code, &message) {
        error.retryable = false;
    }
    if matches!(category, ProviderErrorCategory::Auth) {
        error.failure = Some(Box::new(openai_failure_context_for_source(
            bcode_model::ProviderFailureCapability::Authentication,
            bcode_model::ProviderFailureSourceKind::ProviderResponse,
            format!("http_status:{status}"),
            "verify the selected auth profile or API-key source, then authenticate again",
        )));
    }
    error.provider_message.clone_from(&provider_detail);
    error.request_id = headers.and_then(openai_request_id);
    error.diagnostic_context = BTreeMap::from([
        ("http_status".to_string(), status.to_string()),
        (
            "model_availability".to_string(),
            availability.diagnostic().to_string(),
        ),
    ]);
    if let Some(error_type) = error_type {
        error
            .diagnostic_context
            .insert("error_type".to_string(), error_type.to_string());
    }
    error.sources.push(ProviderErrorSource {
        source: "openai_api".to_string(),
        code: Some(code),
        message: provider_detail,
    });
    if category == ProviderErrorCategory::RateLimit || category == ProviderErrorCategory::Overloaded
    {
        error.retry = retry_hint_from_response(headers, &scrubbed_body).map(Box::new);
    }
    error
}

fn parse_http_error(body: &str) -> Option<ParsedHttpError> {
    let value = serde_json::from_str::<serde_json::Value>(body).ok()?;
    let error = value.get("error").unwrap_or(&value);
    let message = error
        .get("message")
        .and_then(serde_json::Value::as_str)
        .or_else(|| error.get("detail").and_then(serde_json::Value::as_str))
        .or_else(|| value.get("error").and_then(serde_json::Value::as_str))
        .or_else(|| value.get("message").and_then(serde_json::Value::as_str))
        .or_else(|| value.get("detail").and_then(serde_json::Value::as_str))?;
    let parse_code = |field: &serde_json::Value| -> Option<String> {
        field.as_str().map_or_else(
            || {
                field.as_u64().map(|number| {
                    if (100..=599).contains(&number) {
                        format!("http_{number}")
                    } else {
                        number.to_string()
                    }
                })
            },
            |text| Some(text.to_string()),
        )
    };
    let code = error
        .get("code")
        .and_then(parse_code)
        .or_else(|| value.get("code").and_then(parse_code));
    let error_type = error
        .get("type")
        .and_then(serde_json::Value::as_str)
        .or_else(|| value.get("type").and_then(serde_json::Value::as_str))
        .map(str::to_string);
    Some(ParsedHttpError {
        message: message.to_string(),
        code,
        error_type,
    })
}

fn openai_request_id(headers: &HeaderMap) -> Option<String> {
    ["x-request-id", "request-id", "openai-request-id"]
        .into_iter()
        .find_map(|name| {
            headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        })
}

fn retry_hint_from_response(
    headers: Option<&HeaderMap>,
    body: &str,
) -> Option<bcode_model::ProviderRetryHint> {
    let normalized = headers.map(|headers| {
        headers
            .iter()
            .filter_map(|(key, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|value| (key.as_str().to_string(), value.to_string()))
            })
            .collect::<BTreeMap<_, _>>()
    });
    normalized.as_ref().map_or_else(
        || bcode_model_provider_runtime::retry_hint_from_body(body),
        |headers| retry_hint_from_response_parts(headers, Some(body)),
    )
}

fn category_from_openai_error(
    status: u16,
    code: &str,
    error_type: Option<&str>,
    message: &str,
) -> ProviderErrorCategory {
    if is_context_length_error(code, message) {
        return ProviderErrorCategory::ContextLength;
    }
    if is_hard_overload_error(status, code, error_type) {
        return ProviderErrorCategory::Overloaded;
    }
    if is_usage_limit_error(code, message) {
        return ProviderErrorCategory::RateLimit;
    }
    if is_soft_overload_message(status, code, message) {
        return ProviderErrorCategory::Overloaded;
    }
    category_from_status(status)
}

fn is_hard_overload_error(status: u16, code: &str, error_type: Option<&str>) -> bool {
    let code = code.to_ascii_lowercase();
    let error_type = error_type.unwrap_or_default().to_ascii_lowercase();
    status == 503
        || status == 529
        || code == "server_is_overloaded"
        || code == "overloaded"
        || code == "capacity_exceeded"
        || error_type == "server_is_overloaded"
        || error_type == "overloaded"
}

fn is_soft_overload_message(status: u16, code: &str, message: &str) -> bool {
    if !(500..=599).contains(&status) {
        return false;
    }
    let code = code.to_ascii_lowercase();
    let message = message.to_ascii_lowercase();
    code.contains("overload")
        || message.contains("overloaded")
        || message.contains("temporarily unavailable")
        || message.contains("try again later")
}

fn is_credit_exhaustion_error(code: &str, message: &str) -> bool {
    let code = code.to_ascii_lowercase();
    let message = message.to_ascii_lowercase();
    code.contains("insufficient_credit")
        || code.contains("credit_balance")
        || message.contains("insufficient credit")
        || message.contains("credit balance")
        || message.contains("out of credit")
        || message.contains("credits exhausted")
}

fn is_usage_limit_error(code: &str, message: &str) -> bool {
    let code = code.to_ascii_lowercase();
    let message = message.to_ascii_lowercase();
    code.contains("usage_limit")
        || code.contains("quota")
        || code.contains("rate_limit")
        || message.contains("usage limit")
        || message.contains("quota")
        || message.contains("rate limit")
        || is_credit_exhaustion_error(&code, &message)
}

const fn category_from_status(status: u16) -> ProviderErrorCategory {
    match status {
        401 | 403 => ProviderErrorCategory::Auth,
        402 | 429 => ProviderErrorCategory::RateLimit,
        404 => ProviderErrorCategory::ModelNotFound,
        408 => ProviderErrorCategory::Timeout,
        400..=499 => ProviderErrorCategory::InvalidRequest,
        _ => ProviderErrorCategory::ProviderInternal,
    }
}

fn is_context_length_error(code: &str, message: &str) -> bool {
    let code = code.to_ascii_lowercase();
    if code.contains("context_length") || code.contains("context_window") {
        return true;
    }

    let message = message.to_ascii_lowercase();
    message.contains("context_length_exceeded")
        || message.contains("maximum context length")
        || message.contains("prompt is too long")
        || message.contains("input is too long")
        || message.contains("too many tokens")
        || (message.contains("context length")
            && (message.contains("exceed") || message.contains("too long")))
        || (message.contains("context window")
            && (message.contains("exceed")
                || message.contains("too long")
                || message.contains("overflow")))
}

fn stream_read_error(error: &reqwest::Error) -> ProviderError {
    let code = if error.is_timeout() {
        "stream_read_timeout"
    } else {
        "stream_read_failed"
    };
    reqwest_provider_error(code, error)
}

fn provider_error(
    code: impl Into<String>,
    category: ProviderErrorCategory,
    message: impl Into<String>,
) -> ProviderError {
    ProviderError {
        code: code.into(),
        category,
        message: message.into(),
        retryable: matches!(
            category,
            ProviderErrorCategory::Network
                | ProviderErrorCategory::Timeout
                | ProviderErrorCategory::RateLimit
                | ProviderErrorCategory::ProviderInternal
                | ProviderErrorCategory::Overloaded
        ),
        provider_message: None,
        failure: None,
        request_id: None,
        diagnostic_context: BTreeMap::new(),
        sources: Vec::new(),
        retry: None,
    }
}

#[cfg(test)]
mod stream_tests;

#[cfg(test)]
mod tests {
    use super::stream_tests::decode_chat_chunks;
    use super::*;

    #[test]
    fn auth_failover_requires_auth_failure_before_output_and_cancellation() {
        let turn = TurnState::default();
        let error = provider_error("token_revoked", ProviderErrorCategory::Auth, "revoked");
        assert!(safe_to_switch(&turn));
        assert!(can_failover_auth_error(&error, &turn));
        for category in [
            ProviderErrorCategory::InvalidRequest,
            ProviderErrorCategory::ProviderInternal,
            ProviderErrorCategory::RateLimit,
        ] {
            assert!(!can_failover_auth_error(
                &provider_error("other", category, "other"),
                &turn
            ));
        }
        turn.push(ProviderTurnEvent::TextDelta {
            text: "partial".into(),
        });
        turn.drain();
        assert!(!can_failover_auth_error(&error, &turn));
        assert!(!safe_to_switch(&turn));
        let tool_turn = TurnState::default();
        tool_turn.push(ProviderTurnEvent::ToolCallStarted {
            call_id: "call".into(),
            name: "tool".into(),
        });
        tool_turn.drain();
        assert!(!can_failover_auth_error(&error, &tool_turn));
        assert!(!safe_to_switch(&tool_turn));
        let cancelled = TurnState::default();
        cancelled.cancel();
        assert!(!can_failover_auth_error(&error, &cancelled));
        assert!(!safe_to_switch(&cancelled));
    }

    #[tokio::test]
    async fn auth_failure_with_no_alternative_reports_pool_without_promising_retry() {
        let mut request = test_request(Vec::new());
        request.provider_context.auth_pool = Some("single".into());
        request.provider_context.auth_profile = Some("revoked".into());
        request.provider_context.auth_candidates = vec![ProviderAuthCandidate {
            profile: Some("revoked".into()),
            ..Default::default()
        }];
        let turn = TurnState::default();
        let error = provider_error("token_revoked", ProviderErrorCategory::Auth, "revoked");
        let returned = try_auth_candidates_after_selected_failure(&request, &turn, error)
            .await
            .unwrap_err();
        assert_eq!(returned.code, "token_revoked");
        let events = turn.drain();
        assert!(
            matches!(&events[..], [ProviderTurnEvent::Warning { message }] if message.contains("single") && message.contains("no alternative profiles") && !message.contains("trying"))
        );
    }

    fn credential_sensitive_subscription_server(
        listener: TcpListener,
    ) -> thread::JoinHandle<Vec<(String, serde_json::Value)>> {
        thread::spawn(move || {
            let mut observed = Vec::new();
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while observed.len() < 2 {
                let (mut stream, _) = match listener.accept() {
                    Ok(connection) => connection,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "missing fallback request"
                        );
                        thread::sleep(Duration::from_millis(1));
                        continue;
                    }
                    Err(error) => panic!("accept: {error}"),
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = std::io::BufReader::new(&mut stream);
                let mut headers = String::new();
                loop {
                    let mut line = String::new();
                    std::io::BufRead::read_line(&mut reader, &mut line).unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    assert_ne!(line, "");
                    headers.push_str(&line);
                }
                let length = headers
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length: ")
                            .and_then(|value| value.trim().parse::<usize>().ok())
                    })
                    .unwrap();
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let headers = headers.to_ascii_lowercase();
                let healthy = headers.contains("authorization: bearer healthy-access")
                    && headers.contains("chatgpt-account-id: healthy-account");
                observed.push((
                    headers,
                    serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                ));
                if healthy {
                    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                } else {
                    let body = r#"{"error":{"code":"token_revoked","message":"revoked"}}"#;
                    write!(stream, "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                }
            }
            observed
        })
    }

    #[tokio::test]
    async fn subscription_failover_switches_wire_credentials_and_drops_reuse() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let worker = credential_sensitive_subscription_server(listener);
        let mut request = test_request(Vec::new());
        request.provider_context.auth_profile = Some("revoked".into());
        request.conversation_reuse.previous_provider_response_id = Some("old-response".into());
        let candidates: Vec<_> = [
            ("revoked", "revoked-access", "revoked-account"),
            ("healthy", "healthy-access", "healthy-account"),
        ]
        .into_iter()
        .map(|(profile, access, account)| ProviderAuthCandidate {
            profile: Some(profile.into()),
            auth: bcode_model::ProviderAuthContext {
                profile: Some(profile.into()),
                scheme: Some("chatgpt".into()),
                credentials: [("access_token", access), ("account_id", account)]
                    .into_iter()
                    .map(|(name, value)| {
                        (
                            name.into(),
                            bcode_model::ProviderAuthCredential {
                                value: value.into(),
                                source: None,
                            },
                        )
                    })
                    .collect(),
                ..Default::default()
            },
            ..Default::default()
        })
        .collect();
        let client = Client::new();
        let turn = TurnState::default();
        for (index, candidate) in candidates.iter().enumerate() {
            let attempt = auth_candidate_request(&request, candidate);
            let settings = settings_for_context(&attempt.provider_context);
            let AuthSettings::ChatGpt { access_token, .. } = &settings.auth else {
                panic!("subscription auth");
            };
            let result = send_responses_request_to(
                &client,
                &settings,
                access_token,
                &attempt,
                "model",
                Some(&turn),
                &format!("http://{address}/responses"),
            )
            .await;
            if index == 0 {
                let error = result.unwrap_err();
                assert!(can_failover_auth_error(&error, &turn));
            } else {
                assert!(result.is_ok());
                assert!(
                    attempt
                        .conversation_reuse
                        .previous_provider_response_id
                        .is_none()
                );
            }
        }
        let observed = worker.join().unwrap();
        assert!(
            observed[0]
                .0
                .contains("authorization: bearer revoked-access")
        );
        assert!(
            observed[1]
                .0
                .contains("authorization: bearer healthy-access")
        );
        assert!(observed[1].1.get("previous_response_id").is_none());
    }

    fn failover_server(
        listener: TcpListener,
        worker_stop: Arc<AtomicBool>,
        fallback_succeeds: bool,
        quota_after_output: bool,
    ) -> thread::JoinHandle<usize> {
        thread::spawn(move || {
            let mut attempts = 0;
            while !worker_stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        stream
                            .set_read_timeout(Some(Duration::from_secs(5)))
                            .unwrap();
                        read_http_request_body(&mut stream);
                        attempts += 1;
                        if quota_after_output {
                            let body = r#"{"error":{"code":"usage_limit","message":"quota"}}"#;
                            write!(stream, "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                            continue;
                        }
                        if fallback_succeeds && attempts >= 2 {
                            let body = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                            continue;
                        }
                        let body = r#"{"error":{"code":"token_revoked","message":"revoked"}}"#;
                        write!(stream, "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err(error) => panic!("accept: {error}"),
                }
            }
            attempts
        })
    }

    #[tokio::test]
    async fn auth_failover_tries_remaining_profiles_and_preserves_exhausted_error() {
        for (selected, fallback_succeeds, quota_after_output) in [
            (false, false, false),
            (true, false, false),
            (false, true, false),
            (true, true, false),
            (true, false, true),
            (false, false, true),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let address = listener.local_addr().unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let worker = failover_server(
                listener,
                stop.clone(),
                fallback_succeeds,
                quota_after_output,
            );
            let mut request = test_request(Vec::new());
            request.session_id = bcode_session_models::SessionId::new().into();
            request.provider_context.auth_pool = Some(format!(
                "session-retry-{selected}-{fallback_succeeds}-{quota_after_output}"
            ));
            request
                .provider_context
                .settings
                .insert("base_url".into(), format!("http://{address}/v1"));
            request
                .provider_context
                .settings
                .insert("dialect".into(), "chat_completions".into());
            request
                .provider_context
                .env
                .insert("BCODE_OPENAI_API_KEY".into(), "test-key".into());
            request.provider_context.auth_candidates = (0..2)
                .map(|index| ProviderAuthCandidate {
                    profile: Some(format!("revoked-{selected}-{index}")),
                    env: request.provider_context.env.clone(),
                    ..ProviderAuthCandidate::default()
                })
                .collect();
            if selected {
                request.provider_context.auth_profile =
                    request.provider_context.auth_candidates[0].profile.clone();
            }
            let turn = TurnState::default();
            if quota_after_output {
                turn.push(ProviderTurnEvent::TextDelta {
                    text: "partial".into(),
                });
                turn.drain();
            }
            let outcome = tokio::time::timeout(
                Duration::from_secs(10),
                stream_chat_completion_with_failover(&request, &turn),
            )
            .await;
            let repeated = if fallback_succeeds {
                Some(
                    tokio::time::timeout(
                        Duration::from_secs(10),
                        stream_chat_completion_with_failover(&request, &TurnState::default()),
                    )
                    .await,
                )
            } else {
                None
            };
            stop.store(true, Ordering::Release);
            let attempts = worker.join().unwrap();
            if quota_after_output {
                assert_eq!(
                    outcome.unwrap().unwrap_err().category,
                    ProviderErrorCategory::RateLimit
                );
                assert_eq!(attempts, 1);
                assert!(!auth_pool_state::is_profile_available(
                    request.provider_context.auth_pool.as_deref(),
                    request.provider_context.auth_candidates[0]
                        .profile
                        .as_deref(),
                ));
            } else if fallback_succeeds {
                assert!(matches!(outcome.unwrap().unwrap(), StreamOutcome::Finished));
                assert!(matches!(
                    repeated.unwrap().unwrap().unwrap(),
                    StreamOutcome::Finished
                ));
                assert_eq!(attempts, 3);
            } else {
                let error = outcome.unwrap().unwrap_err();
                assert_eq!(error.category, ProviderErrorCategory::Auth);
                assert_eq!(error.code, "token_revoked");
                assert_eq!(attempts, 2);
            }
        }
    }

    #[test]
    fn subscription_enrollment_requires_new_refresh_authority() {
        for refresh_token in [None, Some(String::new())] {
            let response = auth_flow_success(
                OpenAiAuthTokenResponse {
                    access_token: "synthetic-access".into(),
                    refresh_token,
                    id_token: None,
                    expires_in: Some(3600),
                },
                "test-profile",
            );
            assert_eq!(response.status, AuthFlowStatus::Failed);
            assert!(response.credentials.is_empty());
            assert!(!format!("{:?}", response.diagnostics).contains("synthetic-access"));
        }
        let response = auth_flow_success(
            OpenAiAuthTokenResponse {
                access_token: "synthetic-access".into(),
                refresh_token: Some("synthetic-refresh".into()),
                id_token: None,
                expires_in: Some(3600),
            },
            "test-profile",
        );
        assert_eq!(response.status, AuthFlowStatus::Succeeded);
        assert_eq!(response.credentials["auth_mode"], "chatgpt");
        assert_eq!(response.credentials["refresh_token"], "synthetic-refresh");
    }

    #[tokio::test]
    async fn provider_runtime_survives_host_overlap_and_reopens_after_discovery() {
        // Each host scope creates a fresh shared instance; shutting down a
        // discovery instance must not affect a concurrently active login instance.
        let discovery = OpenAiCompatibleProviderPlugin::default();
        discovery.runtime.get().expect("discovery runtime");
        let login = OpenAiCompatibleProviderPlugin::default();
        login.runtime.get().expect("login runtime");
        discovery.release().await.expect("discovery shutdown");
        let result = login
            .runtime
            .get()
            .expect("runtime")
            .execute(async { 42 })
            .await
            .expect("runtime must be live");
        assert_eq!(result, 42);
        login.release().await.expect("login shutdown");
    }

    #[tokio::test]
    async fn cancellation_interrupts_pending_response_headers() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let turn = TurnState::default();
        let server_turn = turn.clone();
        let (release, released) = std::sync::mpsc::channel();
        let (arrived, arrival) = tokio::sync::oneshot::channel();
        let server = thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let (mut stream, _) = loop {
                match listener.accept() {
                    Ok(connection) => break connection,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "request never arrived"
                        );
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err(error) => panic!("accept failed: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut byte = [0];
            assert_eq!(stream.read(&mut byte).unwrap(), 1);
            let _ = arrived.send(());
            server_turn.cancel();
            // Do not send headers until the cancelled attempt has returned.
            let _ = released.recv_timeout(Duration::from_secs(5));
        });
        let mut request = test_request(Vec::new());
        request
            .provider_context
            .settings
            .insert("base_url".into(), format!("http://{address}/v1"));
        request
            .provider_context
            .settings
            .insert("dialect".into(), "chat_completions".into());
        request
            .provider_context
            .env
            .insert("BCODE_OPENAI_API_KEY".into(), "test-key".into());
        let attempt = stream_chat_completion(&request, &turn);
        tokio::pin!(attempt);
        // Connection setup is not cancellation latency. Start the strict deadline
        // only once the server has received request data and cancelled the turn.
        let mut arrival = Box::pin(tokio::time::timeout(Duration::from_secs(10), arrival));
        let completed = tokio::select! {
            biased;
            result = &mut arrival => {
                result.expect("request setup deadline").expect("server arrival signal");
                false
            }
            () = &mut attempt => {
                // Cancellation may complete between polling arrival and attempt.
                arrival.await.expect("request setup deadline").expect("server arrival signal");
                true
            }
        };
        if !completed {
            tokio::time::timeout(Duration::from_secs(2), &mut attempt)
                .await
                .expect("cancelled turn must finish while headers are withheld");
        }
        let _ = release.send(());
        server.join().unwrap();
        let events = turn.drain();
        assert!(matches!(
            events.last(),
            Some(ProviderTurnEvent::TurnFinished {
                stop_reason: StopReason::Cancelled
            })
        ));
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, ProviderTurnEvent::Cancelled))
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, ProviderTurnEvent::TurnFinished { .. }))
                .count(),
            1
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, ProviderTurnEvent::Error { .. }))
        );
    }

    #[tokio::test]
    async fn cancelled_priming_usage_refresh_returns_without_output() {
        let mut request = test_request(Vec::new());
        request.provider_context.auth_pool_selection_reason = Some("priming".into());
        request.provider_context.auth_profile = Some("cancelled-refresh".into());
        let turn = TurnState::default();
        turn.cancel();
        tokio::time::timeout(
            Duration::from_secs(1),
            refresh_priming_auth_profile_usage(&request, &turn),
        )
        .await
        .unwrap();
        assert_eq!(turn.drain(), [] as [bcode_model::ProviderTurnEvent; 0]);
    }

    #[tokio::test]
    async fn cancelled_empty_pool_is_not_reported_as_exhausted() {
        let request = test_request(Vec::new());
        let turn = TurnState::default();
        turn.cancel();
        assert!(matches!(
            try_auth_candidates_once(&request, &turn).await,
            Ok(CandidateAttemptOutcome::Finished(StreamOutcome::Cancelled))
        ));
        assert!(matches!(
            stream_chat_completion_with_failover(&request, &turn).await,
            Ok(StreamOutcome::Cancelled)
        ));
        assert_eq!(turn.drain(), [] as [bcode_model::ProviderTurnEvent; 0]);
    }

    #[tokio::test]
    async fn cancelled_auth_candidate_returns_cancelled_without_output() {
        let request = test_request(Vec::new());
        let turn = TurnState::default();
        turn.cancel();
        let candidate = ProviderAuthCandidate::default();
        let result = try_auth_candidate(
            &request,
            &turn,
            CandidateSelection {
                candidate: &candidate,
                reason: CandidateSelectionReason::Priming,
            },
        )
        .await;
        assert!(matches!(
            result,
            Ok(CandidateTryOutcome::Finished(StreamOutcome::Cancelled))
        ));
        assert_eq!(turn.drain(), [] as [bcode_model::ProviderTurnEvent; 0]);
    }

    #[tokio::test]
    async fn cancelled_attempt_skips_request_setup() {
        let request = test_request(Vec::new());
        let turn = TurnState::default();
        turn.cancel();
        assert!(matches!(
            stream_chat_completion_inner(&request, &turn).await,
            Ok(StreamOutcome::Cancelled)
        ));
        assert!(
            turn.drain().is_empty(),
            "cancelled setup must not emit auth metadata"
        );
    }

    #[tokio::test]
    async fn cancellation_wait_retains_requests_and_wakes_registered_waiters() {
        let turn = TurnState::default();
        turn.cancel();
        tokio::time::timeout(Duration::from_secs(5), turn.cancelled())
            .await
            .unwrap();
        assert!(wait_for_retry_or_cancel(&turn, 0).await);
        assert!(wait_for_retry_or_cancel(&turn, 60).await);
        let turn = TurnState::default();
        assert!(!wait_for_retry_or_cancel(&turn, 0).await);
        let wait = turn.cancelled();
        tokio::pin!(wait);
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(
                std::future::Future::poll(wait.as_mut(), cx).is_pending()
            ))
            .await
        );
        turn.cancel();
        tokio::time::timeout(Duration::from_secs(5), wait)
            .await
            .unwrap();
    }

    #[test]
    fn push_turn_cleanup_releases_registry_on_unwind() {
        let state = Mutex::new(OpenAiCompatibleProviderState::default());
        let turn = TurnState::default();
        state.lock().unwrap().turns.insert(1, turn.clone());
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _cleanup = PushTurnCleanup {
                state: &state,
                id: 1,
                turn: turn.clone(),
            };
            panic!("failed invocation");
        }));
        assert!(outcome.is_err());
        assert!(turn.is_cancelled());
        assert!(state.lock().unwrap().turns.is_empty());
    }

    #[test]
    fn rejected_stream_admission_has_terminal_error() {
        let runtime = ProviderRuntime::new().unwrap();
        runtime.shutdown(Duration::from_secs(5)).unwrap();
        let turn = TurnState::default();
        start_chat_completion(&runtime, test_request(Vec::new()), &turn);
        let events = turn.drain();
        assert!(matches!(
            events.as_slice(),
            [
                ProviderTurnEvent::Error { .. },
                ProviderTurnEvent::TurnFinished {
                    stop_reason: StopReason::Error
                }
            ]
        ));
    }

    #[tokio::test]
    async fn deactivation_releases_retained_oauth_listener() {
        let plugin = OpenAiCompatibleProviderPlugin::default();
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
        let address = listener.local_addr().unwrap();
        let turn = TurnState::default();
        {
            let mut state = plugin.state.lock().unwrap();
            state.turns.insert(1, turn.clone());
            state.auth_flows.insert(
                "flow".to_owned(),
                OpenAiAuthFlowState::Browser {
                    profile: "test".to_owned(),
                    oauth_state: "state".to_owned(),
                    verifier: "verifier".to_owned(),
                    redirect_uri: "http://localhost".to_owned(),
                    listeners: vec![listener],
                    polls: 0,
                },
            );
        }
        plugin.release().await.expect("deactivation");
        assert!(turn.is_cancelled());
        let rebound = TcpListener::bind(address).expect("OAuth listener released");
        drop(rebound);
        let state = plugin.state.lock().unwrap();
        assert!(state.turns.is_empty());
        assert!(state.auth_flows.is_empty());
        drop(state);
    }

    #[tokio::test]
    async fn pool_compatibility_is_plugin_owned_and_excludes_api_keys() {
        use auth_contract::v1::Auth as _;
        let plugin = OpenAiCompatibleProviderPlugin::default();
        let call = Call::detached();
        let answer = |schema_version, provider_id: &str| {
            let request = bcode_provider_auth_models::AuthPoolCompatibilityRequest {
                schema_version,
                provider_id: provider_id.to_owned(),
            };
            plugin.pool_compatibility(&call, request)
        };
        let capability = answer(1, "openai").await.unwrap();
        capability.validate().unwrap();
        assert_eq!(capability.methods, ["chatgpt", "device"]);
        assert_eq!(capability.group, "subscription");
        for (schema_version, provider_id) in [(2, "openai"), (1, "xai")] {
            let refused = answer(schema_version, provider_id).await.unwrap_err();
            assert_eq!(refused.service_code(), Some("unsupported_provider"));
        }
    }

    #[tokio::test]
    async fn auth_flows_refuse_other_providers_and_methods() {
        use auth_contract::v1::Auth as _;
        let plugin = OpenAiCompatibleProviderPlugin::default();
        for (schema_version, provider_id, method_id, code) in [
            (0, "openai", "chatgpt", "invalid_auth_flow"),
            (
                AUTH_FLOW_SCHEMA_VERSION,
                "xai",
                "chatgpt",
                "unsupported_auth_method",
            ),
            (
                AUTH_FLOW_SCHEMA_VERSION,
                "openai",
                "api_key",
                "unsupported_auth_method",
            ),
        ] {
            let request = AuthFlowRequest {
                schema_version,
                provider_id: provider_id.to_owned(),
                method_id: method_id.to_owned(),
                profile: "test".to_owned(),
                operation: AuthFlowOperation::Begin,
                state: None,
                input: None,
                verify: false,
                revoke: false,
            };
            let refused = plugin.flow(&Call::detached(), request).await.unwrap_err();
            assert_eq!(refused.service_code(), Some(code));
        }
    }

    #[tokio::test]
    async fn deactivation_stops_provider_runtime() {
        let plugin = OpenAiCompatibleProviderPlugin::default();
        let task = plugin
            .runtime
            .get()
            .expect("runtime")
            .spawn(std::future::pending::<()>());
        plugin.release().await.expect("shutdown");
        assert!(task.is_finished());
        assert!(
            plugin
                .runtime
                .get()
                .unwrap()
                .execute(async {})
                .await
                .is_err()
        );
        plugin.release().await.expect("idempotent shutdown");
    }

    /// One failed runtime start fails the calls that needed it, not the plugin.
    #[tokio::test]
    async fn a_failed_runtime_start_is_retried_by_the_next_call() {
        static FAILED: AtomicBool = AtomicBool::new(false);
        let plugin = OpenAiCompatibleProviderPlugin {
            state: Arc::default(),
            app_sign_ins: Arc::default(),
            refresh_backoff: Arc::default(),
            runtime: RetainedRuntime::starting_with(|| {
                if FAILED.swap(true, AtomicOrdering::SeqCst) {
                    ProviderRuntime::new()
                } else {
                    Err(ProviderRuntimeError::StartupDropped)
                }
            }),
        };
        let events = TurnEvents::new(|_| Ok(()));
        let turn = || {
            let mut request = test_request(Vec::new());
            // Nothing listens there, so a started turn ends with an error.
            request.provider_context.settings = BTreeMap::from([
                ("base_url".into(), "http://127.0.0.1:9/v1".into()),
                ("api_key".into(), "test".into()),
            ]);
            request
        };
        let cancellation = ServiceCancellation::default();
        let failed = plugin
            .run_turn(
                &Call::detached(),
                turn(),
                events.clone(),
                cancellation.clone(),
            )
            .await
            .unwrap_err();
        assert_eq!(failed.service_code(), Some("runtime_error"));
        let served = plugin
            .run_turn(&Call::detached(), turn(), events, cancellation)
            .await
            .expect("the next call starts the runtime");
        assert_eq!(served.stop_reason, Some(StopReason::Error));
        assert!(plugin.state.lock().unwrap().turns.is_empty());
        plugin.release().await.unwrap();
    }

    /// However a worker stops, its turn's stream ends: the call serving it waits for that.
    #[tokio::test]
    async fn every_way_a_worker_ends_finishes_its_turn() {
        async fn end(turn: &TurnState) -> RunTurnResponse {
            tokio::time::timeout(
                Duration::from_secs(5),
                forward_turn(
                    &turn.queue,
                    &ServiceCancellation::default(),
                    &TurnEvents::new(|_| Ok(())),
                    |_| {},
                ),
            )
            .await
            .expect("the turn ends")
        }
        let completion = |turn: &TurnState| TurnCompletion {
            turn: turn.clone(),
            completed: false,
        };
        let runtime = ProviderRuntime::new().unwrap();
        for cancelled in [false, true] {
            let stopped = if cancelled {
                StopReason::Cancelled
            } else {
                StopReason::Error
            };
            // Aborted while it runs.
            let turn = TurnState::default();
            let worker = completion(&turn);
            let (started, start) = tokio::sync::oneshot::channel();
            let mut task = runtime.spawn(async move {
                let _worker = worker;
                started.send(()).unwrap();
                std::future::pending::<()>().await;
            });
            start.await.unwrap();
            if cancelled {
                turn.cancel();
            }
            task.cancel_and_wait().await.unwrap();
            assert_eq!(end(&turn).await.stop_reason, Some(stopped));
            // Dropped before it ran.
            let turn = TurnState::default();
            if cancelled {
                turn.cancel();
            }
            drop(completion(&turn));
            assert_eq!(end(&turn).await.stop_reason, Some(stopped));
        }
        // Panicked, holding turn state it then needs to publish the end.
        let turn = TurnState::default();
        let worker = completion(&turn);
        let task = runtime.spawn(async move {
            let _recorder = lock(&worker.turn.usage_recorder);
            let _timing = lock(&worker.turn.timing);
            panic!("private worker panic");
        });
        assert!(task.await.is_err());
        let events = turn.drain();
        assert!(!format!("{events:?}").contains("private"));
        assert!(matches!(
            events.as_slice(),
            [
                ProviderTurnEvent::Error { .. },
                ProviderTurnEvent::TurnFinished {
                    stop_reason: StopReason::Error
                }
            ]
        ));
        runtime.shutdown_wait().await.unwrap();
        // Refused by a runtime that is shutting down.
        let turn = TurnState::default();
        start_chat_completion(&runtime, test_request(Vec::new()), &turn);
        assert_eq!(end(&turn).await.stop_reason, Some(StopReason::Error));
    }

    #[test]
    fn provider_api_pricing_preserves_provider_owned_revision() {
        let metadata = BTreeMap::from([
            (
                "input_price_micros".to_string(),
                serde_json::json!(3_000_000),
            ),
            (
                "output_price_micros".to_string(),
                serde_json::json!(15_000_000),
            ),
            (
                "pricing_effective_at".to_string(),
                serde_json::json!("2026-08-28"),
            ),
        ]);

        let pricing = pricing_from_provider_api(&metadata).expect("pricing");

        assert_eq!(pricing.source, ModelPricingSource::ProviderApi);
        assert_eq!(pricing.revision.as_deref(), Some("2026-08-28"));
    }

    use bcode_model_provider_runtime::{
        InProcessProvider, ProviderConformanceOptions, ProviderConformanceOutcome,
        run_provider_conformance_suite,
    };
    use bcode_openai_responses::{ResponsesContent, responses_tool_items};
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
    use std::thread;

    /// Read one request with the body its headers announce, which may arrive separately.
    pub fn read_http_request(stream: &mut std::net::TcpStream) -> String {
        let mut request = Vec::new();
        loop {
            let text = String::from_utf8_lossy(&request).into_owned();
            if let Some((head, body)) = text.split_once("\r\n\r\n") {
                let length = head
                    .lines()
                    .filter_map(|line| line.split_once(": "))
                    .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                    .map_or(0, |(_, value)| value.parse().expect("content length"));
                if body.len() >= length {
                    return text;
                }
            }
            let mut chunk = [0_u8; 4096];
            let size = stream.read(&mut chunk).expect("read auth request");
            assert!(size > 0, "request ended early");
            request.extend_from_slice(&chunk[..size]);
        }
    }

    #[derive(Clone)]
    struct AuthMockServer {
        base_url: String,
        requests: Arc<Mutex<Vec<String>>>,
        thread: Arc<Mutex<Option<thread::JoinHandle<()>>>>,
    }

    impl AuthMockServer {
        fn start(responses: Vec<(&'static str, &'static str)>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind auth server");
            let address = listener.local_addr().expect("auth server address");
            let requests = Arc::new(Mutex::new(Vec::new()));
            let worker_requests = Arc::clone(&requests);
            let thread = thread::spawn(move || {
                for (status, body) in responses {
                    let (mut stream, _) = listener.accept().expect("accept auth request");
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .expect("auth read timeout");
                    let request = read_http_request(&mut stream);
                    worker_requests.lock().expect("auth requests").push(request);
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    stream
                        .write_all(response.as_bytes())
                        .expect("write auth response");
                }
            });
            Self {
                base_url: format!("http://{address}"),
                requests,
                thread: Arc::new(Mutex::new(Some(thread))),
            }
        }

        fn endpoint(&self, path: &str) -> String {
            format!("{}{path}", self.base_url)
        }

        fn finish(&self) {
            let thread = self.thread.lock().expect("auth thread").take();
            if let Some(thread) = thread {
                thread.join().expect("auth server thread");
            }
        }
    }

    fn browser_auth_state(
        listeners: Vec<TcpListener>,
        oauth_state: &str,
    ) -> Arc<Mutex<OpenAiCompatibleProviderState>> {
        let state = Arc::new(Mutex::new(OpenAiCompatibleProviderState::default()));
        state.lock().expect("auth state").auth_flows.insert(
            "browser-state".to_owned(),
            OpenAiAuthFlowState::Browser {
                profile: "openai".to_owned(),
                oauth_state: oauth_state.to_owned(),
                verifier: "verifier-1".to_owned(),
                redirect_uri: "http://localhost:1455/auth/callback".to_owned(),
                listeners,
                polls: 0,
            },
        );
        state
    }

    #[test]
    fn browser_auth_mistaken_paste_keeps_flow_pending_and_reoffers_paste() {
        let state = browser_auth_state(Vec::new(), "expected-state");
        let runtime = ProviderRuntime::new().expect("runtime");
        let pasted = "http://localhost:1455/auth/callback?code=secret-code&state=other";
        let response = runtime
            .block_on(
                OpenAiCompatibleProviderPlugin::continue_openai_browser_auth(
                    Arc::clone(&state),
                    "browser-state".to_owned(),
                    Some(bcode_provider_auth_models::AuthFlowInput {
                        prompt_id: OPENAI_BROWSER_PROMPT_ID.to_owned(),
                        value: pasted.to_owned(),
                    }),
                    "http://127.0.0.1:9/unused".to_owned(),
                ),
            )
            .expect("browser runtime")
            .expect("pending after mistaken paste");
        response.validate().expect("valid pending response");
        assert_eq!(response.status, AuthFlowStatus::Pending);
        assert_eq!(response.state.as_deref(), Some("browser-state"));
        assert!(matches!(
            response.effects.as_slice(),
            [
                AuthFlowEffect::Message { message },
                AuthFlowEffect::PasteInput { prompt_id, .. },
                AuthFlowEffect::Wait { .. },
            ] if prompt_id == OPENAI_BROWSER_PROMPT_ID
                && !message.contains("secret-code")
        ));
        assert!(
            state
                .lock()
                .expect("auth state")
                .auth_flows
                .contains_key("browser-state")
        );
    }

    #[test]
    fn browser_auth_waiting_response_offers_cross_device_paste() {
        let state = browser_auth_state(Vec::new(), "expected-state");
        let runtime = ProviderRuntime::new().expect("runtime");
        let response = runtime
            .block_on(
                OpenAiCompatibleProviderPlugin::continue_openai_browser_auth(
                    Arc::clone(&state),
                    "browser-state".to_owned(),
                    None,
                    "http://127.0.0.1:9/unused".to_owned(),
                ),
            )
            .expect("browser runtime")
            .expect("pending");
        response.validate().expect("valid pending response");
        assert!(matches!(
            response.effects.as_slice(),
            [AuthFlowEffect::PasteInput { prompt_id, .. }, AuthFlowEffect::Wait { .. }]
                if prompt_id == OPENAI_BROWSER_PROMPT_ID
        ));
    }

    #[test]
    fn browser_auth_manual_callback_validates_state_and_normalizes_credentials() {
        assert!(
            parse_oauth_callback(
                "http://localhost:1455/auth/callback?code=wrong&state=other",
                "expected",
            )
            .is_err()
        );
        let server = AuthMockServer::start(vec![(
            "200 OK",
            r#"{"access_token":"browser-access","refresh_token":"browser-refresh","expires_in":3600}"#,
        )]);
        let state = browser_auth_state(Vec::new(), "expected-state");
        let runtime = ProviderRuntime::new().expect("runtime");
        let response = runtime
            .block_on(OpenAiCompatibleProviderPlugin::continue_openai_browser_auth(
                Arc::clone(&state),
                "browser-state".to_owned(),
                Some(bcode_provider_auth_models::AuthFlowInput {
                    prompt_id: OPENAI_BROWSER_PROMPT_ID.to_owned(),
                    value: "http://localhost:1455/auth/callback?code=browser-code&state=expected-state"
                        .to_owned(),
                }),
                server.endpoint("/token"),
            ))
            .expect("browser runtime")
            .expect("browser completion");
        server.finish();
        response.validate().expect("valid browser success");
        assert_eq!(response.status, AuthFlowStatus::Succeeded);
        assert_eq!(
            response.credentials.get("access_token"),
            Some(&"browser-access".to_owned())
        );
        assert!(state.lock().expect("auth state").auth_flows.is_empty());
        let requests = server.requests.lock().expect("auth requests");
        assert!(requests[0].contains("code=browser-code"));
        assert!(!requests[0].contains("browser-access"));
        drop(requests);
    }

    #[test]
    fn oauth_callback_accepts_delayed_fragmented_request_on_nonblocking_socket() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let client = thread::spawn(move || {
            let mut stream = TcpStream::connect(address).unwrap();
            thread::sleep(Duration::from_millis(30));
            stream
                .write_all(b"GET /auth/callback?code=fragmented&state=fixture")
                .unwrap();
            thread::sleep(Duration::from_millis(30));
            stream
                .write_all(b" HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).unwrap();
            assert!(response.starts_with("HTTP/1.1 200"));
        });
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(1));
                }
                Err(error) => panic!("accept: {error}"),
            }
        };
        stream.set_nonblocking(true).unwrap();
        assert_eq!(
            handle_oauth_callback_stream(&mut stream, "fixture").unwrap(),
            Some(BTreeMap::from([
                ("code".to_owned(), "fragmented".to_owned()),
                ("state".to_owned(), "fixture".to_owned()),
            ]))
        );
        drop(stream);
        client.join().unwrap();
    }

    #[test]
    fn browser_auth_delayed_callback_keeps_polling_without_terminal_input() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("callback listener");
        listener
            .set_nonblocking(true)
            .expect("nonblocking callback");
        let address = listener.local_addr().expect("callback address");
        let state = browser_auth_state(vec![listener], "delayed-state");
        let runtime = ProviderRuntime::new().expect("runtime");
        let server = AuthMockServer::start(vec![(
            "200 OK",
            r#"{"access_token":"delayed-access","refresh_token":"delayed-refresh","expires_in":3600}"#,
        )]);
        for _ in 0..3 {
            let pending = runtime
                .block_on(
                    OpenAiCompatibleProviderPlugin::continue_openai_browser_auth(
                        Arc::clone(&state),
                        "browser-state".to_owned(),
                        None,
                        server.endpoint("/token"),
                    ),
                )
                .expect("runtime")
                .expect("pending callback");
            pending.validate().expect("valid pending response");
            assert_eq!(pending.status, AuthFlowStatus::Pending);
            // Only the optional, non-blocking paste offer; never a blocking prompt.
            assert!(
                !pending
                    .effects
                    .iter()
                    .any(|effect| matches!(effect, AuthFlowEffect::Prompt { .. }))
            );
            assert_eq!(
                pending.effects.last(),
                Some(&AuthFlowEffect::Wait {
                    millis: OPENAI_BROWSER_WAIT_MILLIS,
                })
            );
        }
        // Queue the request only after several empty polls, matching a user who takes
        // time to select an account. No frontend answer is needed to service it.
        let mut callback = TcpStream::connect(address).expect("connect callback");
        callback
            .write_all(b"GET /auth/callback?code=delayed-code&state=delayed-state HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .expect("write callback");
        let completed = runtime
            .block_on(
                OpenAiCompatibleProviderPlugin::continue_openai_browser_auth(
                    Arc::clone(&state),
                    "browser-state".to_owned(),
                    None,
                    server.endpoint("/token"),
                ),
            )
            .expect("runtime")
            .expect("complete callback");
        server.finish();
        completed.validate().expect("valid completion");
        assert_eq!(completed.status, AuthFlowStatus::Succeeded);
        assert_eq!(completed.credentials["access_token"], "delayed-access");
        assert!(state.lock().expect("auth state").auth_flows.is_empty());
    }

    #[test]
    fn browser_auth_automatic_localhost_callback_completes_without_manual_input() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("callback listener");
        listener
            .set_nonblocking(true)
            .expect("nonblocking callback");
        let address = listener.local_addr().expect("callback address");
        let state = browser_auth_state(vec![listener], "automatic-state");
        let callback = thread::spawn(move || {
            let mut stream = TcpStream::connect(address).expect("connect callback");
            // A browser that never gets an answer must fail this test, not hang the suite.
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .expect("callback read timeout");
            stream
                .write_all(
                    b"GET /auth/callback?code=automatic-code&state=automatic-state HTTP/1.1\r\nHost: localhost\r\n\r\n",
                )
                .expect("write callback");
            let mut response = String::new();
            stream
                .read_to_string(&mut response)
                .expect("read callback response");
            response
        });
        let server = AuthMockServer::start(vec![(
            "200 OK",
            r#"{"access_token":"automatic-access","refresh_token":"automatic-refresh","expires_in":3600}"#,
        )]);
        let runtime = ProviderRuntime::new().expect("runtime");
        // Poll as the host does: the browser may call back after any number of continuations,
        // each of which reports `Pending` with a wait until it does.
        let response = (0..OPENAI_BROWSER_MAX_POLLS)
            .find_map(|_| {
                let response = runtime
                    .block_on(
                        OpenAiCompatibleProviderPlugin::continue_openai_browser_auth(
                            Arc::clone(&state),
                            "browser-state".to_owned(),
                            None,
                            server.endpoint("/token"),
                        ),
                    )
                    .expect("browser runtime")
                    .expect("browser continuation");
                if response.status == AuthFlowStatus::Pending {
                    thread::sleep(Duration::from_millis(10));
                    None
                } else {
                    Some(response)
                }
            })
            .expect("automatic completion before the poll limit");
        server.finish();
        let callback_response = callback.join().expect("callback thread");
        assert!(callback_response.contains("received OpenAI authorization"));
        response.validate().expect("valid automatic success");
        assert_eq!(response.status, AuthFlowStatus::Succeeded);
        assert_eq!(
            response.credentials.get("access_token"),
            Some(&"automatic-access".to_owned())
        );
        assert!(state.lock().expect("auth state").auth_flows.is_empty());
    }

    #[test]
    fn device_auth_timeout_clears_transient_state_without_network_or_credentials() {
        let state = Arc::new(Mutex::new(OpenAiCompatibleProviderState::default()));
        state.lock().expect("auth state").auth_flows.insert(
            "failure-state".to_owned(),
            OpenAiAuthFlowState::Device {
                profile: "openai".to_owned(),
                device_auth_id: "device".to_owned(),
                user_code: "code".to_owned(),
                interval_millis: 1_000,
                polls: OPENAI_AUTH_MAX_POLLS,
            },
        );
        let runtime = ProviderRuntime::new().expect("runtime");
        let error = runtime
            .block_on(OpenAiCompatibleProviderPlugin::openai_device_auth_flow(
                Arc::clone(&state),
                AuthFlowRequest {
                    schema_version: AUTH_FLOW_SCHEMA_VERSION,
                    provider_id: "openai".to_owned(),
                    method_id: "device".to_owned(),
                    profile: "openai".to_owned(),
                    operation: AuthFlowOperation::Continue,
                    state: Some("failure-state".to_owned()),
                    input: None,
                    verify: false,
                    revoke: false,
                },
            ))
            .expect("failure runtime")
            .expect_err("device timeout");
        assert!(error.contains("timed out"));
        assert!(state.lock().expect("auth state").auth_flows.is_empty());
    }

    fn acknowledged(
        schema_version: u16,
        names: &[&str],
    ) -> bcode_provider_auth_models::AuthCredentialUpdateResponse {
        bcode_provider_auth_models::AuthCredentialUpdateResponse {
            schema_version,
            updated_credentials: names.iter().map(ToString::to_string).collect(),
        }
    }

    #[test]
    fn credential_update_acknowledgments_require_supported_schema() {
        const SUPPORTED: u16 = bcode_provider_auth_models::AUTH_CREDENTIAL_UPDATE_SCHEMA_VERSION;
        let expected = BTreeSet::from(["access_token".to_owned()]);
        for version in [0, SUPPORTED + 1] {
            let answer = acknowledged(version, &["access_token"]);
            let error =
                credential_update_result(Ok(answer), &expected).expect_err("unsupported schema");
            assert_eq!(error.code, "token_refresh_persist_failed");
            assert_eq!(
                error.message,
                "host returned an invalid credential update response"
            );
        }
        let answer = acknowledged(SUPPORTED, &["access_token"]);
        assert!(credential_update_result(Ok(answer), &expected).is_ok());
    }

    #[test]
    fn credential_update_acknowledgments_require_exact_credential_set() {
        let expected = BTreeSet::from(["access_token".to_owned(), "refresh_token".to_owned()]);
        for (names, accepted) in [
            (&["refresh_token", "access_token"][..], true),
            (&[], false),
            (&["access_token"], false),
            (&["access_token", "access_token"], false),
            (&["access_token", "refresh_token", "unexpected"], false),
        ] {
            let answer = acknowledged(
                bcode_provider_auth_models::AUTH_CREDENTIAL_UPDATE_SCHEMA_VERSION,
                names,
            );
            let result = credential_update_result(Ok(answer), &expected);
            assert_eq!(result.is_ok(), accepted, "{names:?}");
        }
    }

    #[test]
    fn credential_update_preserves_safe_custody_categories() {
        for code in [
            "auth_vault_unavailable",
            "auth_device_seal_required",
            "auth_credential_write_failed",
        ] {
            let refusal = NestedServiceError::Failed {
                code: code.to_owned(),
                message: "private-host-detail".to_owned(),
            };
            let error = credential_update_result(Err(refusal), &BTreeSet::new())
                .expect_err("custody failure");
            assert_eq!(error.code, code);
            assert!(!error.message.contains("private-host-detail"));
        }
    }

    #[test]
    fn credential_update_errors_do_not_expose_host_payloads() {
        let refusal = NestedServiceError::Failed {
            code: "private-token-in-code".to_owned(),
            message: "private-token-in-message".to_owned(),
        };
        let error =
            credential_update_result(Err(refusal), &BTreeSet::new()).expect_err("host failure");
        assert_eq!(error.code, "token_refresh_persist_failed");
        assert_eq!(error.message, "host credential update failed");
        let lost = NestedServiceError::Host("private-transport-detail".to_owned());
        let error = credential_update_result(Err(lost), &BTreeSet::new()).expect_err("lost call");
        assert_eq!(error.code, "token_refresh_requires_reconnect");
        assert!(!error.message.contains("private-transport-detail"));
        let cancelled =
            credential_update_result(Err(NestedServiceError::Cancelled), &BTreeSet::new())
                .expect_err("cancelled");
        assert_eq!(cancelled.code, "token_refresh_persist_cancelled");
        assert_eq!(cancelled.category, ProviderErrorCategory::Cancelled);
        assert!(cancelled.retry.is_none());
    }

    #[tokio::test]
    async fn usage_with_expired_credentials_requires_custody_before_network_work() {
        let provider_context = ProviderRequestContext {
            auth: Some(bcode_model::ProviderAuthContext {
                profile: Some("history-profile".into()),
                scheme: Some("chatgpt".into()),
                credentials: [
                    ("access_token", "expired-access"),
                    ("refresh_token", "saved-refresh"),
                    ("expires_at", "1"),
                ]
                .into_iter()
                .map(|(key, value)| {
                    (
                        key.into(),
                        bcode_model::ProviderAuthCredential {
                            value: value.into(),
                            source: None,
                        },
                    )
                })
                .collect(),
                ..bcode_model::ProviderAuthContext::default()
            }),
            ..ProviderRequestContext::default()
        };
        let error = tokio::time::timeout(
            Duration::from_secs(1),
            auth_usage_inner(bcode_model::AuthUsageRequest {
                provider_context,
                meter_ids: Vec::new(),
            }),
        )
        .await
        .expect("expired usage must not wait for network refresh")
        .unwrap_err();
        assert_eq!(error.code, "token_refresh_required");
        assert_eq!(error.category, ProviderErrorCategory::Auth);
        assert!(!format!("{error:?}").contains("saved-refresh"));
        assert!(!format!("{error:?}").contains("expired-access"));
    }

    #[test]
    fn validation_requires_refresh_without_rotating_credentials() {
        let settings = test_settings(
            AuthSettings::ChatGpt {
                access_token: "expired-access".into(),
                refresh_token: Some("saved-refresh".into()),
                expires_at: Some(1),
                account_id: None,
                profile: Some("test-profile".into()),
            },
            OpenAiCompatibleDialect::ChatGptCodex,
        );
        let error =
            OpenAiCompatibleProviderPlugin::validate_chatgpt_refresh(&settings).unwrap_err();
        assert_eq!(error.code, "token_refresh_required");
        let failures = validation_failures(&settings, Some(&error));
        assert_eq!(failures.len(), 1);
        assert_eq!(
            failures[0].capability,
            bcode_model::ProviderFailureCapability::TokenRefresh
        );
        let message = validation_failure_message(&settings, Some(&error));
        assert!(message.contains("validation did not rotate credentials"));
        assert!(!message.contains("expired-access"));
        assert!(!message.contains("saved-refresh"));
        assert!(matches!(
            &settings.auth,
            AuthSettings::ChatGpt { access_token, refresh_token: Some(refresh), expires_at: Some(1), .. }
                if access_token == "expired-access" && refresh == "saved-refresh"
        ));
    }

    #[test]
    fn chatgpt_account_claim_never_substitutes_an_organization_identity() {
        for (claims, expected) in [
            (
                serde_json::json!({"organizations": [{"id": "organization"}]}),
                None,
            ),
            (serde_json::json!({"chatgpt_account_id": " "}), None),
            (
                serde_json::json!({"chatgpt_account_id": "account"}),
                Some("account"),
            ),
            (
                serde_json::json!({"https://api.openai.com/auth": {"chatgpt_account_id": "account"}}),
                Some("account"),
            ),
        ] {
            let token = format!(
                "header.{}.signature",
                URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap())
            );
            assert_eq!(
                chatgpt_account_id_from_access_token(&token).as_deref(),
                expected
            );
        }
    }

    #[test]
    fn refreshed_token_expiry_preserves_lifetime_and_rejects_overflow() {
        assert_eq!(refreshed_token_expiry(1000, Some(3600)).unwrap(), 4600);
        assert_eq!(refreshed_token_expiry(1000, Some(30)).unwrap(), 1030);
        assert!(refreshed_token_expiry(1000, None).is_err());
        assert!(refreshed_token_expiry(1000, Some(0)).is_err());
        assert_eq!(
            refreshed_token_expiry(1000, Some(u64::MAX))
                .unwrap_err()
                .code,
            "token_refresh_decode_failed"
        );
        assert!(refreshed_token_expiry(u64::MAX, None).is_err());
    }

    #[test]
    fn refresh_challenges_do_not_imply_invalid_credentials_or_expose_body() {
        let mut headers = HeaderMap::new();
        headers.insert("cf-mitigated", "challenge".parse().unwrap());
        for status in [200, 401, 403, 429, 503] {
            let error = refresh_error_from_response(status, &headers, "private-challenge-body");
            assert_eq!(error.code, "token_refresh_access_challenge");
            assert!(error.retry.is_none());
            assert!(error.provider_message.is_none());
            assert!(!format!("{error:?}").contains("private-challenge-body"));
        }
    }

    #[test]
    fn refresh_failures_are_actionable_without_remote_diagnostics() {
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", "7".parse().unwrap());
        for (status, body, code) in [
            (
                400,
                r#"{"error":"invalid_grant","error_description":"private-marker"}"#,
                "token_refresh_requires_reconnect",
            ),
            (401, "private-marker", "token_refresh_requires_reconnect"),
            (403, "private-marker", "token_refresh_access_denied"),
            (429, "private-marker", "token_refresh_rate_limited"),
            (503, "private-marker", "token_refresh_transient"),
            (
                400,
                r#"{"error":"private-marker"}"#,
                "token_refresh_rejected",
            ),
            (418, "private-marker", "token_refresh_failed"),
        ] {
            let error = refresh_error_from_response(status, &headers, body);
            assert_eq!(error.code, code);
            assert!(!format!("{error:?}").contains("private-marker"));
            assert!(error.provider_message.is_none());
            if matches!(status, 429 | 503) {
                assert_eq!(
                    error.retry.as_ref().and_then(|hint| hint.retry_after_ms),
                    Some(7000)
                );
            }
        }
    }

    #[test]
    fn refresh_transport_classifies_challenge_before_reading_body() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/token", listener.local_addr().unwrap());
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let worker = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = [0; 4096];
            assert!(stream.read(&mut request).unwrap() > 0);
            stream.write_all(b"HTTP/1.1 200 OK\r\ncf-mitigated: challenge\r\nContent-Length: 999999\r\nConnection: close\r\n\r\n").unwrap();
            // Deliberately withhold the body longer than the client's deadline.
            // Allow client setup under full-suite contention without weakening
            // the assertion that classification finishes before body delivery.
            let _ = wait.recv_timeout(Duration::from_mins(1));
        });
        let runtime = ProviderRuntime::new().unwrap();
        let result = runtime
            .block_on(async move {
                tokio::time::timeout(
                    Duration::from_secs(30),
                    refresh_openai_codex_token_at(
                        &endpoint,
                        "synthetic-refresh",
                        refresh::DispatchGate::open(),
                    ),
                )
                .await
            })
            .unwrap();
        let _ = release.send(());
        worker.join().unwrap();
        let error = result
            .expect("challenge must not wait for the body")
            .unwrap_err();
        assert_eq!(error.code, "token_refresh_access_challenge");
    }

    #[test]
    fn refresh_transport_preserves_status_and_retry_despite_oversized_error_body() {
        for (status, code) in [
            ("401 Unauthorized", "token_refresh_requires_reconnect"),
            ("403 Forbidden", "token_refresh_access_denied"),
            (
                "429 Too Many Requests\r\nRetry-After: 7",
                "token_refresh_rate_limited",
            ),
            (
                "503 Service Unavailable\r\nRetry-After: 7",
                "token_refresh_transient",
            ),
        ] {
            // Error status and retry headers take precedence over body size.
            let body = Box::leak("x".repeat(65 * 1024).into_boxed_str());
            let server = AuthMockServer::start(vec![(status, body)]);
            let endpoint = server.endpoint("/token");
            let runtime = ProviderRuntime::new().unwrap();
            let error = runtime
                .block_on(async move {
                    refresh_openai_codex_token_at(
                        &endpoint,
                        "synthetic-refresh",
                        refresh::DispatchGate::open(),
                    )
                    .await
                })
                .unwrap()
                .unwrap_err();
            server.finish();
            assert_eq!(error.code, code);
            if matches!(
                code,
                "token_refresh_rate_limited" | "token_refresh_transient"
            ) {
                assert_eq!(
                    error.retry.as_ref().and_then(|hint| hint.retry_after_ms),
                    Some(7000)
                );
            }
        }
    }

    #[test]
    fn refresh_transport_rejects_redirects_and_oversized_responses() {
        let oversized: &'static str = Box::leak("x".repeat(65 * 1024).into_boxed_str());
        for (status, body) in [("302 Found", "private-marker"), ("200 OK", oversized)] {
            let server = AuthMockServer::start(vec![(status, body)]);
            let endpoint = server.endpoint("/token");
            let runtime = ProviderRuntime::new().expect("runtime");
            let error = runtime
                .block_on(async move {
                    refresh_openai_codex_token_at(
                        &endpoint,
                        "refresh-token",
                        refresh::DispatchGate::open(),
                    )
                    .await
                })
                .expect("runtime")
                .unwrap_err();
            server.finish();
            assert_eq!(error.code, "token_refresh_decode_failed");
            assert!(!error.message.contains("private-marker"));
            assert!(!error.message.contains("refresh-token"));
        }
    }

    #[test]
    fn refresh_response_rejects_unusable_credentials_without_exposing_body() {
        for body in [
            r#"{"access_token":""}"#,
            r#"{"access_token":"  "}"#,
            r#"{"access_token":"private-marker","refresh_token":" "}"#,
            r#"{"access_token":"private-marker","expires_in":0}"#,
            r#"{"access_token":"private-marker","expires_in":"private-marker"}"#,
            r#"{"error":"private-marker"}"#,
        ] {
            let error = decode_refreshed_token_response(body).unwrap_err();
            assert_eq!(error.code, "token_refresh_decode_failed");
            assert!(!error.message.contains("private-marker"));
        }
        let response = decode_refreshed_token_response(
            r#"{"access_token":"access","refresh_token":"rotated","expires_in":3600}"#,
        )
        .unwrap();
        assert_eq!(response.refresh_token.as_deref(), Some("rotated"));
        let response = decode_refreshed_token_response(r#"{"access_token":"access"}"#).unwrap();
        assert!(response.refresh_token.is_none());
        assert!(response.expires_in.is_none());
    }

    #[test]
    fn refreshed_credentials_debug_omits_tokens_and_identity() {
        let credentials = RefreshedChatGptAuth {
            access_token: "private-access-token".into(),
            refresh_token: "private-refresh-token".into(),
            expires_at: 123_456_789,
            id_token: Some("private-id-token".into()),
            account_id: Some("private-account".into()),
        };
        for diagnostic in [format!("{credentials:?}"), format!("{credentials:#?}")] {
            for private in [
                "private-access-token",
                "private-refresh-token",
                "private-id-token",
                "private-account",
                "123456789",
            ] {
                assert!(!diagnostic.contains(private));
            }
        }
        assert_eq!(credentials.access_token, "private-access-token");
    }

    #[test]
    fn expired_auth_without_refresh_material_requires_reconnect() {
        let runtime = ProviderRuntime::new().expect("runtime");
        for refresh_token in [None, Some(String::new()), Some("  ".to_owned())] {
            let mut settings = settings_for_context(&ProviderRequestContext::default());
            settings.auth = AuthSettings::ChatGpt {
                access_token: "expired-access".to_owned(),
                refresh_token,
                expires_at: Some(1),
                account_id: None,
                profile: Some("openai".to_owned()),
            };
            let result = runtime
                .block_on(async move {
                    refresh_chatgpt_auth_if_needed_at(
                        &mut settings,
                        "not-a-network-url",
                        refresh::DispatchGate::open(),
                    )
                    .await
                })
                .expect("runtime");
            let Err(error) = result else {
                panic!("reconnect required");
            };
            assert_eq!(error.code, "token_refresh_requires_reconnect");
            assert!(!error.message.contains("expired-access"));
        }
    }

    #[test]
    fn malformed_saved_expiry_does_not_become_non_expiring_auth() {
        for expiry in ["", "not-a-timestamp", "-1", "18446744073709551616"] {
            let saved = SavedOpenAiAuth {
                values: BTreeMap::from([
                    (
                        "BCODE_OPENAI_CODEX_ACCESS_TOKEN".into(),
                        "private-access".into(),
                    ),
                    ("BCODE_OPENAI_CODEX_EXPIRES_AT".into(), expiry.into()),
                ]),
                profile: Some("openai".into()),
                ..SavedOpenAiAuth::default()
            };
            let (auth, _) = saved_chatgpt_auth_settings(&saved);
            let mut settings = settings_for_context(&ProviderRequestContext::default());
            settings.auth = auth;
            let error = OpenAiCompatibleProviderPlugin::validate_chatgpt_refresh(&settings)
                .expect_err("invalid expiry must require authentication recovery");
            assert!(!error.message.contains("private-access"));
        }
    }

    #[test]
    fn expired_auth_without_an_owner_is_rejected_before_refresh() {
        let runtime = ProviderRuntime::new().expect("runtime");
        for profile in [None, Some(String::new()), Some("  ".to_owned())] {
            let mut settings = settings_for_context(&ProviderRequestContext::default());
            settings.auth = AuthSettings::ChatGpt {
                access_token: "expired-access".to_owned(),
                refresh_token: Some("unowned-refresh".to_owned()),
                expires_at: Some(1),
                account_id: None,
                profile,
            };
            let (settings, result) = runtime
                .block_on(async move {
                    let result = refresh_chatgpt_auth_if_needed_at(
                        &mut settings,
                        "not-a-network-url",
                        refresh::DispatchGate::open(),
                    )
                    .await;
                    (settings, result)
                })
                .expect("runtime");
            let Err(error) = result else {
                panic!("unowned refresh must fail");
            };
            assert_eq!(error.code, "token_refresh_persist_failed");
            assert!(!error.message.contains("unowned-refresh"));
            let AuthSettings::ChatGpt {
                access_token,
                refresh_token,
                ..
            } = settings.auth
            else {
                panic!("expected ChatGPT auth");
            };
            assert_eq!(access_token, "expired-access");
            assert_eq!(refresh_token.as_deref(), Some("unowned-refresh"));
        }
    }

    #[test]
    fn forced_expiry_refresh_updates_current_auth_and_emits_complete_host_update() {
        let server = AuthMockServer::start(vec![(
            "200 OK",
            r#"{"access_token":"new-access","refresh_token":"new-refresh","id_token":"new-id","expires_in":3600}"#,
        )]);
        let settings = settings_for_context(&ProviderRequestContext {
            auth: Some(bcode_model::ProviderAuthContext {
                profile: Some("openai".to_owned()),
                scheme: Some("chatgpt".to_owned()),
                credentials: BTreeMap::from([
                    (
                        "access_token".to_owned(),
                        bcode_model::ProviderAuthCredential {
                            value: "expired-access".to_owned(),
                            source: None,
                        },
                    ),
                    (
                        "refresh_token".to_owned(),
                        bcode_model::ProviderAuthCredential {
                            value: "old-refresh".to_owned(),
                            source: None,
                        },
                    ),
                    (
                        "expires_at".to_owned(),
                        bcode_model::ProviderAuthCredential {
                            value: "1".to_owned(),
                            source: None,
                        },
                    ),
                ]),
                ..bcode_model::ProviderAuthContext::default()
            }),
            ..ProviderRequestContext::default()
        });
        let runtime = ProviderRuntime::new().expect("runtime");
        let endpoint = server.endpoint("/token");
        let (settings, refreshed) = runtime
            .block_on(async move {
                let mut settings = settings;
                let refreshed = refresh_chatgpt_auth_if_needed_at(
                    &mut settings,
                    &endpoint,
                    refresh::DispatchGate::open(),
                )
                .await?;
                Ok::<_, ProviderError>((settings, refreshed))
            })
            .expect("runtime")
            .expect("refresh");
        let refreshed = refreshed.expect("forced refresh");
        server.finish();

        let AuthSettings::ChatGpt {
            access_token,
            refresh_token,
            expires_at,
            ..
        } = &settings.auth
        else {
            panic!("expected ChatGPT auth");
        };
        assert_eq!(access_token, "new-access");
        assert_eq!(refresh_token.as_deref(), Some("new-refresh"));
        assert_eq!(*expires_at, Some(refreshed.expires_at));
        assert_eq!(refreshed.access_token, "new-access");
        assert_eq!(refreshed.refresh_token, "new-refresh");
        assert_eq!(refreshed.id_token.as_deref(), Some("new-id"));
        let request = server.requests.lock().expect("requests")[0].clone();
        assert!(request.contains("refresh_token=old-refresh"));
    }

    #[test]
    fn device_auth_cancel_removes_transient_state_without_credentials() {
        let state = Arc::new(Mutex::new(OpenAiCompatibleProviderState::default()));
        state.lock().expect("auth state").auth_flows.insert(
            "cancel-state".to_owned(),
            OpenAiAuthFlowState::Device {
                profile: "openai".to_owned(),
                device_auth_id: "device".to_owned(),
                user_code: "code".to_owned(),
                interval_millis: 1_000,
                polls: 0,
            },
        );
        let runtime = ProviderRuntime::new().expect("runtime");
        let response = runtime
            .block_on(OpenAiCompatibleProviderPlugin::openai_device_auth_flow(
                Arc::clone(&state),
                AuthFlowRequest {
                    schema_version: AUTH_FLOW_SCHEMA_VERSION,
                    provider_id: "openai".to_owned(),
                    method_id: "device".to_owned(),
                    profile: "openai".to_owned(),
                    operation: AuthFlowOperation::Cancel,
                    state: Some("cancel-state".to_owned()),
                    input: None,
                    verify: false,
                    revoke: false,
                },
            ))
            .expect("cancel runtime")
            .expect("cancel flow");
        response.validate().expect("valid cancellation");
        assert_eq!(response.status, AuthFlowStatus::Cancelled);
        assert!(response.credentials.is_empty());
        assert!(state.lock().expect("auth state").auth_flows.is_empty());
    }

    #[test]
    fn device_auth_flow_normalizes_pending_success_credentials_and_cancel() {
        let server = AuthMockServer::start(vec![
            (
                "200 OK",
                r#"{"device_auth_id":"device-1","user_code":"CODE-1","interval":"1"}"#,
            ),
            ("403 Forbidden", r#"{"error":"pending"}"#),
            (
                "200 OK",
                r#"{"authorization_code":"authorization-1","code_verifier":"verifier-1"}"#,
            ),
            (
                "200 OK",
                r#"{"access_token":"access-1","refresh_token":"refresh-1","expires_in":3600}"#,
            ),
        ]);
        let state = Arc::new(Mutex::new(OpenAiCompatibleProviderState::default()));
        let runtime = ProviderRuntime::new().expect("runtime");
        let begin = runtime
            .block_on(OpenAiCompatibleProviderPlugin::begin_openai_device_auth_at(
                Arc::clone(&state),
                "openai".to_owned(),
                server.endpoint("/usercode"),
            ))
            .expect("begin runtime")
            .expect("begin flow");
        begin.validate().expect("valid begin response");
        assert_eq!(begin.status, AuthFlowStatus::Pending);
        assert!(matches!(
            begin.effects.first(),
            Some(AuthFlowEffect::DisplayDeviceCode { user_code, .. }) if user_code == "CODE-1"
        ));
        let state_id = begin.state.expect("flow state");

        let pending = runtime
            .block_on(
                OpenAiCompatibleProviderPlugin::continue_openai_device_auth_at(
                    Arc::clone(&state),
                    state_id.clone(),
                    server.endpoint("/poll"),
                    server.endpoint("/token"),
                ),
            )
            .expect("pending runtime")
            .expect("pending flow");
        pending.validate().expect("valid pending response");
        assert_eq!(pending.status, AuthFlowStatus::Pending);

        let success = runtime
            .block_on(
                OpenAiCompatibleProviderPlugin::continue_openai_device_auth_at(
                    Arc::clone(&state),
                    state_id.clone(),
                    server.endpoint("/poll"),
                    server.endpoint("/token"),
                ),
            )
            .expect("success runtime")
            .expect("success flow");
        success.validate().expect("valid success response");
        assert_eq!(success.status, AuthFlowStatus::Succeeded);
        assert_eq!(
            success.credentials.get("access_token"),
            Some(&"access-1".to_owned())
        );
        assert_eq!(
            success.credentials.get("refresh_token"),
            Some(&"refresh-1".to_owned())
        );
        assert_eq!(
            success.credentials.get("auth_mode"),
            Some(&"chatgpt".to_owned())
        );
        assert!(
            !state
                .lock()
                .expect("auth state")
                .auth_flows
                .contains_key(&state_id)
        );
        server.finish();
        let requests = server.requests.lock().expect("auth requests");
        assert_eq!(requests.len(), 4);
        assert!(requests[0].contains("deviceauth") || requests[0].contains("/usercode"));
        assert!(requests[3].contains("code=authorization-1"));
        assert!(!requests.iter().any(|request| request.contains("access-1")));
        drop(requests);
    }

    #[test]
    fn auth_providers_register_openai_and_xai_api_key_methods() {
        let contributions = auth_provider_contributions();
        assert_eq!(contributions.len(), 5);
        let for_the_broker = contributions
            .iter()
            .filter(|provider| {
                provider.purpose == bcode_provider_auth_models::AuthProviderPurpose::AuthBroker
            })
            .map(|provider| provider.provider_id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(for_the_broker, [chatgpt_app::PROVIDER]);
        let go = contributions
            .iter()
            .find(|provider| provider.provider_id == "opencode-go")
            .expect("OpenCode Go auth provider");
        assert_eq!(go.display_name, "OpenCode Go");
        assert!(
            matches!(&go.methods[..], [AuthMethodContribution::SecretFields { method_id, fields, .. }]
            if method_id == "api_key" && fields.len() == 1
                && fields[0].storage_key == "BCODE_OPENCODE_GO_API_KEY")
        );
        let openai = contributions
            .iter()
            .find(|provider| provider.provider_id == "openai")
            .expect("OpenAI auth provider");
        assert_eq!(openai.methods.len(), 3);
        assert!(
            openai
                .methods
                .iter()
                .any(|method| method.method_id() == "chatgpt")
        );
        assert!(
            openai
                .methods
                .iter()
                .any(|method| method.method_id() == "device")
        );
        for (provider_id, storage_key) in [
            ("openai", "BCODE_OPENAI_API_KEY"),
            ("openrouter", "BCODE_OPENROUTER_API_KEY"),
            ("xai", "BCODE_XAI_API_KEY"),
            ("opencode-go", "BCODE_OPENCODE_GO_API_KEY"),
        ] {
            let contribution = contributions
                .iter()
                .find(|provider| provider.provider_id == provider_id)
                .expect("registered auth provider");
            contribution.validate().expect("valid contribution");
            assert_eq!(contribution.provider_id, provider_id);
            let AuthMethodContribution::SecretFields {
                method_id, fields, ..
            } = &contribution.methods[0]
            else {
                panic!("API-key registration must use generic secret fields");
            };
            assert_eq!(method_id, "api_key");
            assert_eq!(fields[0].credential_id, "api_key");
            assert_eq!(fields[0].storage_key, storage_key);
            assert_eq!(
                fields[0].invocation_env,
                api_key_invocation_env(storage_key)
            );
        }
    }

    #[test]
    fn history_capabilities_are_credential_free_and_do_not_overclaim_coverage() {
        use bcode_model::contract::client::{
            HistoryCapabilitiesEndpoint, HistoryCapabilitiesRequest as Call,
        };
        use bcode_model::{HistoryCapabilitiesRequest, HistoryScopeSupport};
        let mut invoker = InProcessProvider(OpenAiCompatibleProviderPlugin::default());
        let result =
            bcode_model_provider_runtime::invoke_endpoint::<HistoryCapabilitiesEndpoint, _>(
                &mut invoker,
                None,
                &Call {
                    request: HistoryCapabilitiesRequest { schema_version: 1 },
                },
            )
            .unwrap();
        assert_eq!(result.schema_version, 1);
        assert_eq!(result.auth_schemes, ["chatgpt".to_owned()]);
        assert_eq!(result.ordinary, HistoryScopeSupport::Unverified);
        assert_eq!(result.archived, HistoryScopeSupport::Unverified);
        assert_eq!(result.projects, HistoryScopeSupport::Unsupported);
        let result = bcode_model_provider_runtime::invoke_endpoint::<HistoryCapabilitiesEndpoint, _>(
            &mut invoker,
            None,
            &Call {
                request: HistoryCapabilitiesRequest { schema_version: 2 },
            },
        );
        assert!(result.unwrap_err().contains("history_unsupported_version"));
    }

    #[test]
    fn history_page_service_rejects_version_and_missing_auth_before_network() {
        let mut invoker = InProcessProvider(OpenAiCompatibleProviderPlugin::default());
        for (schema_version, expected) in [
            (2, "history_unsupported_version"),
            (1, "history_auth_required"),
        ] {
            let request = bcode_model::ListHistoryPageRequest {
                schema_version,
                provider_context: bcode_model::ProviderRequestContext::default(),
                offset: 0,
                limit: 20,
                archived: false,
            };
            let result = bcode_model_provider_runtime::invoke_endpoint::<
                bcode_model::contract::client::ListHistoryPageEndpoint,
                _,
            >(
                &mut invoker,
                None,
                &bcode_model::contract::client::ListHistoryPageRequest { request },
            );
            assert!(result.unwrap_err().contains(expected));
        }
    }

    #[test]
    fn history_service_rejects_unknown_version_before_auth_or_network() {
        let mut invoker = InProcessProvider(OpenAiCompatibleProviderPlugin::default());
        for schema_version in [2, 1] {
            let request = bcode_model::LoadHistorySnapshotRequest {
                schema_version,
                provider_context: bcode_model::ProviderRequestContext::default(),
                conversation_id: "synthetic".into(),
                selected_node: None,
            };
            let result = bcode_model_provider_runtime::invoke_endpoint::<
                bcode_model::contract::client::LoadHistorySnapshotEndpoint,
                _,
            >(
                &mut invoker,
                None,
                &bcode_model::contract::client::LoadHistorySnapshotRequest { request },
            );
            let expected = if schema_version == 1 {
                "history_auth_required"
            } else {
                "history_unsupported_version"
            };
            assert!(result.unwrap_err().contains(expected));
        }
    }

    struct OpenAiConformanceServer {
        base_url: String,
        stop: Arc<AtomicBool>,
        thread: Option<thread::JoinHandle<()>>,
    }

    impl OpenAiConformanceServer {
        fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind conformance server");
            listener
                .set_nonblocking(true)
                .expect("configure conformance server");
            let address = listener.local_addr().expect("conformance server address");
            let stop = Arc::new(AtomicBool::new(false));
            let worker_stop = Arc::clone(&stop);
            let thread = thread::spawn(move || {
                while !worker_stop.load(AtomicOrdering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => serve_openai_conformance_request(stream),
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(1));
                        }
                        Err(error) => panic!("accept conformance request: {error}"),
                    }
                }
            });
            Self {
                base_url: format!("http://{address}/v1"),
                stop,
                thread: Some(thread),
            }
        }
    }

    impl Drop for OpenAiConformanceServer {
        fn drop(&mut self) {
            self.stop.store(true, AtomicOrdering::Release);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    /// Structured conformance output; a strict provider sends `null` for an optional field it
    /// leaves out.
    fn conformance_structured_delta(format: &serde_json::Value) -> &'static str {
        if format.pointer("/schema/properties/note").is_some() {
            "{\"ok\":true,\"note\":null}"
        } else {
            "{\"ok\":true}"
        }
    }

    fn serve_openai_conformance_request(mut stream: TcpStream) {
        stream
            .set_nonblocking(false)
            .expect("configure conformance connection");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("set conformance read timeout");
        let body = read_http_request_body(&mut stream);
        let body: serde_json::Value =
            serde_json::from_slice(&body).expect("decode provider request");
        if body
            .get("tools")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|tools| {
                tools.iter().any(|tool| {
                    tool.get("type").and_then(serde_json::Value::as_str)
                        == Some("web_search_preview")
                })
            })
        {
            let response_body = serde_json::json!({
                "output": [{
                    "content": [{
                        "text": "Bcode provider conformance result",
                        "annotations": [{
                            "type": "url_citation",
                            "title": "Bcode",
                            "url": "https://github.com/BSteffaniak/bcode"
                        }]
                    }]
                }]
            })
            .to_string();
            write_http_response(&mut stream, "application/json", &response_body);
            return;
        }
        let mut events = Vec::new();
        if let Some(format) = body.get("text").and_then(|text| text.get("format")) {
            events.push(serde_json::json!({
                "type": "response.output_text.delta",
                "delta": conformance_structured_delta(format)
            }));
        } else if body.get("response_format").is_some() {
            events.push(serde_json::json!({
                "type": "response.output_text.delta",
                "delta": "{\"ok\":true}"
            }));
        } else if body.get("tool_choice") == Some(&serde_json::json!("required")) {
            let parallel = body.get("parallel_tool_calls") == Some(&serde_json::Value::Bool(true));
            let tools = if parallel {
                vec![
                    ("call-conformance-first", "conformance_first"),
                    ("call-conformance-second", "conformance_second"),
                ]
            } else {
                vec![("call-conformance", "filesystem_read")]
            };
            events.extend(
                tools
                    .into_iter()
                    .enumerate()
                    .map(|(index, (call_id, name))| {
                        serde_json::json!({
                            "type": "response.output_item.added",
                            "output_index": index,
                            "item": {
                                "type": "function_call",
                                "call_id": call_id,
                                "name": name,
                                "arguments": if name == "filesystem_read" {
                                    "{\"path\":\"/tmp/bcode-provider-conformance\",\"note\":null}"
                                } else {
                                    "{}"
                                }
                            }
                        })
                    }),
            );
        } else {
            events.push(serde_json::json!({
                "type": "response.output_text.delta",
                "delta": "openai conformance"
            }));
        }
        events.push(serde_json::json!({
            "type": "response.completed",
            "response": {
                "id": "response-conformance",
                "usage": {"input_tokens": 3, "output_tokens": 2, "total_tokens": 5}
            }
        }));
        let response_body = events.into_iter().fold(String::new(), |mut output, event| {
            use std::fmt::Write as _;
            write!(output, "data: {event}\n\n").expect("write SSE event");
            output
        });
        write_http_response(&mut stream, "text/event-stream", &response_body);
    }

    #[test]
    fn provider_priming_targets_allow_weekly_only_accounts() {
        let response = bcode_model::AuthUsageResponse {
            supported: true,
            priming_windows: Some(BTreeMap::from([("codex".into(), vec!["primary".into()])])),
            meters: vec![bcode_model::AuthUsageMeterSnapshot {
                meter_id: "codex".into(),
                windows: vec![bcode_model::AuthUsageWindowSnapshot {
                    window_id: "primary".into(),
                    used_percent: Some(10),
                    resets_at_unix: Some(unix_timestamp() + 604_800),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(usage_response_satisfies_required_windows(
            &response,
            &BTreeMap::new()
        ));
        assert!(!usage_response_satisfies_required_windows(
            &response,
            &BTreeMap::from([("codex".into(), vec!["primary".into(), "secondary".into()])])
        ));
    }

    #[tokio::test]
    async fn verification_requires_terminal_stream_completion() {
        for (dialect, body, working) in [
            (
                "responses_api",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
                true,
            ),
            (
                "responses_api",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n",
                false,
            ),
            (
                "responses_api",
                "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"failed\",\"code\":\"server_error\"}}}\n\n",
                false,
            ),
            (
                "chat_completions",
                "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                true,
            ),
            (
                "chat_completions",
                "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"},\"finish_reason\":null}]}\n\n",
                false,
            ),
            (
                "chat_completions",
                "data: {\"choices\":[{\"delta\":{\"content\":\"cut\"},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]",
                true,
            ),
            (
                "chat_completions",
                "data: {\"choices\":[{\"delta\":{\"content\":\"no marker\"},\"finish_reason\":\"stop\"}]}\n\n",
                true,
            ),
            (
                "chat_completions",
                "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\ndata: {\"choices\":[{\"del",
                false,
            ),
            (
                "responses_api",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\ndata: {\"type\":\"response.completed\"}",
                true,
            ),
            (
                "chat_completions",
                "data: {\"error\":{\"message\":\"failed\",\"type\":\"server_error\"}}\n\n",
                false,
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let worker = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                read_http_request_body(&mut stream);
                write_http_response(&mut stream, "text/event-stream", body);
            });
            let mut context = ProviderRequestContext::default();
            context
                .settings
                .insert("base_url".into(), format!("http://{address}/v1"));
            context.settings.insert("dialect".into(), dialect.into());
            context
                .env
                .insert("BCODE_OPENAI_API_KEY".into(), "test-key".into());
            let result = verify_model_inner(bcode_model::VerifyModelRequest {
                model_id: "test-model".into(),
                prompt: "say ok".into(),
                timeout_seconds: Some(5),
                provider_context: context,
                metadata: BTreeMap::new(),
            })
            .await;
            assert_eq!(result.is_ok(), working, "{result:?}");
            worker.join().unwrap();
        }
    }

    fn write_http_response(stream: &mut TcpStream, content_type: &str, body: &str) {
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        stream
            .write_all(response.as_bytes())
            .expect("write conformance response");
    }

    fn read_http_request_body(stream: &mut TcpStream) -> Vec<u8> {
        let mut request = Vec::new();
        let mut buffer = [0_u8; 4096];
        loop {
            let read = stream.read(&mut buffer).expect("read conformance request");
            assert!(read > 0, "conformance request ended before headers");
            request.extend_from_slice(&buffer[..read]);
            if let Some(header_end) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                let body_start = header_end + 4;
                let headers = std::str::from_utf8(&request[..header_end]).expect("HTTP headers");
                if headers.lines().any(|line| {
                    line.eq_ignore_ascii_case("expect: 100-continue")
                        || line.eq_ignore_ascii_case("expect:100-continue")
                }) {
                    stream
                        .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
                        .expect("send HTTP continue response");
                }
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(str::trim)
                            .and_then(|value| value.parse::<usize>().ok())
                    })
                    .expect("content length");
                while request.len() < body_start + content_length {
                    let read = stream.read(&mut buffer).expect("read conformance body");
                    assert!(read > 0, "conformance request body ended early");
                    request.extend_from_slice(&buffer[..read]);
                }
                return request[body_start..body_start + content_length].to_vec();
            }
        }
    }

    #[test]
    fn openai_adapter_passes_public_deterministic_conformance_suite() {
        let server = OpenAiConformanceServer::start();
        let options = ProviderConformanceOptions {
            provider_context: ProviderRequestContext {
                settings: BTreeMap::from([
                    ("base_url".to_string(), server.base_url.clone()),
                    ("dialect".to_string(), "responses_api".to_string()),
                    (
                        bcode_model::CATALOG_PROVIDER_ID_SETTING.to_string(),
                        "openai".to_string(),
                    ),
                    ("live_discovery".to_string(), "false".to_string()),
                ]),
                env: BTreeMap::from([
                    ("BCODE_OPENAI_API_KEY".to_string(), "test-key".to_string()),
                    ("BCODE_OPENAI_MODEL".to_string(), "test-model".to_string()),
                    ("BCODE_OPENAI_MODELS".to_string(), "test-model".to_string()),
                ]),
                ..ProviderRequestContext::default()
            },
            model_id: Some("test-model".to_string()),
            turn_timeout: Duration::from_secs(10),
            ..ProviderConformanceOptions::default()
        };

        let report = run_provider_conformance_suite(
            &mut InProcessProvider(OpenAiCompatibleProviderPlugin::default()),
            &options,
        )
        .expect("OpenAI-compatible adapter should satisfy deterministic conformance");

        assert_eq!(report.provider.provider_id, PROVIDER_ID);
        assert!(report.cases.iter().all(|case| {
            case.outcome == ProviderConformanceOutcome::Passed
                || matches!(case.outcome, ProviderConformanceOutcome::Skipped { .. })
        }));
        for required_case in [
            "baseline turn",
            "tool calling",
            "parallel tool calling",
            "prompt caching",
            "native web search",
            "optional tool arguments",
            "structured output",
            "structured output optional fields",
            "cancellation",
        ] {
            assert!(report.cases.iter().any(|case| {
                case.name == required_case && case.outcome == ProviderConformanceOutcome::Passed
            }));
        }
    }

    #[test]
    fn strict_schema_preserves_numeric_bounds_without_rust_format_annotations() {
        let schema = strict_openai_schema(&serde_json::json!({
            "type": "object",
            "required": ["iteration", "threshold", "timestamp", "note"],
            "properties": {
                "iteration": {"type": "integer", "format": "uint32", "minimum": 0},
                "threshold": {"type": "integer", "format": "uint8", "minimum": 0, "maximum": 255},
                "timestamp": {"type": "string", "format": "date-time"},
                "note": {"type": "string", "default": {"format": "uint32"}}
            }
        }))
        .unwrap();
        assert_eq!(
            schema["properties"]["iteration"],
            serde_json::json!({"type":"integer", "minimum":0})
        );
        assert_eq!(
            schema["properties"]["threshold"],
            serde_json::json!({"type":"integer", "minimum":0, "maximum":255})
        );
        assert_eq!(schema["properties"]["timestamp"]["format"], "date-time");
        assert!(schema["properties"]["note"].get("default").is_none());
    }

    #[test]
    fn structured_map_wire_schema_and_stream_preserve_canonical_files() {
        let schema = serde_json::json!({"type":"object","properties":{"files":{"type":"object","additionalProperties":{"type":"string"}}},"required":["files"],"additionalProperties":false});
        let encoding = bcode_model_schema::ObjectMapEncoding::compile(&schema).unwrap();
        let mut request = test_request(Vec::new());
        request.structured_output = Some(bcode_model::StructuredOutputRequest {
            name: "result".into(),
            schema: encoding.schema().clone(),
            strict: true,
        });
        let chat = serde_json::to_value(chat_response_format(&request).unwrap()).unwrap();
        assert_eq!(
            chat["json_schema"]["schema"]["properties"]["files"]["type"],
            "array"
        );
        let settings = test_settings(test_api_key_auth(), OpenAiCompatibleDialect::ResponsesApi);
        let responses =
            serde_json::to_value(responses_text_options(&settings, &request).unwrap()).unwrap();
        assert_eq!(responses["format"]["schema"], chat["json_schema"]["schema"]);
        let turn = TurnState::default();
        turn.capture_structured_output(
            bcode_model_provider_runtime::StructuredOutputWireEncoding::compile(&schema, true)
                .unwrap(),
        );
        turn.push(ProviderTurnEvent::TextDelta {
            text: "{\"files\":[{\"key\":\"src/main.rs\",".into(),
        });
        assert!(
            turn.drain().is_empty(),
            "wire fragments must not enter canonical history"
        );
        turn.push(ProviderTurnEvent::TextDelta {
            text: "\"value\":\"fn main() {}\"}]}".into(),
        });
        turn.push(ProviderTurnEvent::TurnFinished {
            stop_reason: StopReason::EndTurn,
        });
        let events = turn.drain();
        let [
            ProviderTurnEvent::TextDelta { text },
            ProviderTurnEvent::TurnFinished { .. },
        ] = events.as_slice()
        else {
            panic!("expected decoded text then end of turn, got {events:?}");
        };
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(text).unwrap(),
            serde_json::json!({"files":{"src/main.rs":"fn main() {}"}})
        );
        assert!(
            strict_openai_schema(&schema).is_err(),
            "unencoded maps must never be silently closed"
        );
    }

    #[test]
    fn encoded_output_buffer_is_bounded_and_cancellation_remains_visible() {
        let encoding = bcode_model_provider_runtime::StructuredOutputWireEncoding::compile(
            &serde_json::json!({"type": "string"}),
            true,
        )
        .unwrap();
        let oversized =
            "x".repeat(bcode_model_provider_runtime::MAX_STRUCTURED_OUTPUT_WIRE_BYTES + 1);
        let turn = TurnState::default();
        turn.capture_structured_output(encoding.clone());
        turn.push(ProviderTurnEvent::TextDelta {
            text: oversized.clone(),
        });
        turn.push(ProviderTurnEvent::TurnFinished {
            stop_reason: StopReason::EndTurn,
        });
        assert!(matches!(
            turn.drain().as_slice(),
            [
                ProviderTurnEvent::Error { error },
                ProviderTurnEvent::TurnFinished { stop_reason: StopReason::Error }
            ] if error.code == "invalid_structured_output"
        ));

        let turn = TurnState::default();
        turn.capture_structured_output(encoding);
        turn.push(ProviderTurnEvent::TextDelta { text: oversized });
        turn.push(ProviderTurnEvent::Cancelled);
        assert!(matches!(
            turn.drain().as_slice(),
            [ProviderTurnEvent::Cancelled]
        ));
    }

    #[test]
    fn strict_structured_output_schema_is_normalized_for_openai() {
        let settings = test_settings(test_api_key_auth(), OpenAiCompatibleDialect::ResponsesApi);
        let mut request = test_request(Vec::new());
        request.structured_output = Some(bcode_model::StructuredOutputRequest {
            name: "ConformanceResult".to_string(),
            schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "ok": {"const": true},
                    "nested": {
                        "type": "object",
                        "properties": {"value": {"type": "string"}},
                        "required": []
                    }
                },
                "required": ["ok"]
            }),
            strict: true,
        });

        let body = build_responses_request(&settings, &request, "model").expect("request");
        let schema = &body["text"]["format"]["schema"];
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(schema["required"], serde_json::json!(["nested", "ok"]));
        let nested = &schema["properties"]["nested"];
        assert_eq!(nested["anyOf"][1], serde_json::json!({"type": "null"}));
        assert_eq!(nested["anyOf"][0]["additionalProperties"], false);
        assert_eq!(nested["anyOf"][0]["required"], serde_json::json!(["value"]));
        assert_eq!(
            nested["anyOf"][0]["properties"]["value"],
            serde_json::json!({"anyOf": [{"type": "string"}, {"type": "null"}]})
        );
    }

    #[test]
    fn strict_schema_collapses_documented_enum_and_removes_ref_annotations() {
        let settings = test_settings(test_api_key_auth(), OpenAiCompatibleDialect::ResponsesApi);
        let mut request = test_request(Vec::new());
        request.structured_output = Some(bcode_model::StructuredOutputRequest {
            name: "ConformanceResult".to_string(),
            schema: serde_json::json!({
                "$defs": {
                    "confidence": {
                        "oneOf": [
                            {"type": "string", "const": "high", "description": "High confidence"},
                            {"type": "string", "const": "low", "description": "Low confidence"}
                        ]
                    }
                },
                "type": "object",
                "required": ["confidence"],
                "properties": {
                    "confidence": {
                        "$ref": "#/$defs/confidence",
                        "description": "Model-reported confidence"
                    }
                }
            }),
            strict: true,
        });

        let body = build_responses_request(&settings, &request, "model").expect("request");
        assert_eq!(
            body.pointer("/text/format/schema/properties/confidence"),
            Some(&serde_json::json!({"enum": ["high", "low"]}))
        );
        assert!(body.pointer("/text/format/schema/$defs").is_none());
    }

    #[test]
    fn nested_output_references_are_inlined_on_both_wire_surfaces() {
        let mut request = test_request(Vec::new());
        request.structured_output = Some(bcode_model::StructuredOutputRequest {
            name: "NestedCheck".into(),
            strict: true,
            schema: serde_json::json!({"type":"object","required":["check"],"properties":{"check":{"$ref":"#/$defs/Check"}},"$defs":{"Check":{"type":"object","properties":{"execution":{"anyOf":[{"$ref":"#/$defs/Execution"},{"type":"null"}]}}},"Execution":{"type":"object","required":["argv"],"properties":{"argv":{"type":"array","minItems":1,"items":{"type":"string"}}}}}}),
        });
        let canonical = request.structured_output.as_ref().unwrap().schema.clone();
        let chat = serde_json::to_value(chat_response_format(&request).unwrap()).unwrap();
        for dialect in [
            OpenAiCompatibleDialect::ResponsesApi,
            OpenAiCompatibleDialect::ChatGptCodex,
        ] {
            let settings = test_settings(test_api_key_auth(), dialect);
            let responses =
                serde_json::to_value(responses_text_options(&settings, &request).unwrap()).unwrap();
            assert_eq!(responses["format"]["schema"], chat["json_schema"]["schema"]);
            let execution = &responses["format"]["schema"]["properties"]["check"]["properties"]["execution"]
                ["anyOf"][0];
            assert_eq!(execution["properties"]["argv"]["minItems"], 1);
            assert_eq!(execution["required"], serde_json::json!(["argv"]));
            assert_eq!(execution["additionalProperties"], false);
            assert!(execution.get("$ref").is_none());
        }
        assert_eq!(request.structured_output.unwrap().schema, canonical);
    }

    #[tokio::test]
    async fn scalar_structured_result_streams_through_an_object_wire_envelope() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let worker = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let body: serde_json::Value =
                serde_json::from_slice(&read_http_request_body(&mut stream)).unwrap();
            let schema = &body["response_format"]["json_schema"]["schema"];
            assert_eq!(schema["type"], "object");
            assert_eq!(schema["properties"]["result"]["type"], "string");
            write_http_response(
                &mut stream,
                "text/event-stream",
                "data: {\"choices\":[{\"delta\":{\"content\":\"{\\\"result\\\":\\\"verified contribution\\\"}\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
            );
        });
        let mut request = test_request(Vec::new());
        request
            .provider_context
            .settings
            .insert("base_url".into(), format!("http://{address}/v1"));
        request
            .provider_context
            .settings
            .insert("dialect".into(), "chat_completions".into());
        request
            .provider_context
            .env
            .insert("BCODE_OPENAI_API_KEY".into(), "test-key".into());
        request.structured_output = Some(bcode_model::StructuredOutputRequest {
            name: "contribution".into(),
            schema: serde_json::json!({"type":"string","minLength":1}),
            strict: true,
        });
        let turn = TurnState::default();
        stream_chat_completion(&request, &turn).await;
        let events = turn.drain();
        assert!(matches!(
            events.last(),
            Some(ProviderTurnEvent::TurnFinished {
                stop_reason: StopReason::EndTurn
            })
        ));
        let text: String = events
            .iter()
            .filter_map(|event| match event {
                ProviderTurnEvent::TextDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&text).unwrap(),
            serde_json::json!("verified contribution")
        );
        worker.join().unwrap();
    }

    #[test]
    fn structured_wire_envelope_preserves_scalar_array_and_map_results() {
        for (schema, value) in [
            (
                serde_json::json!({"type":"string", "minLength":1}),
                serde_json::json!("concrete contribution"),
            ),
            (
                serde_json::json!({"type":"boolean"}),
                serde_json::json!(false),
            ),
            (
                serde_json::json!({"type":"array","items":{"type":"integer"}}),
                serde_json::json!([1, 2]),
            ),
            (
                serde_json::json!({"anyOf":[{"type":"string"},{"type":"null"}]}),
                serde_json::Value::Null,
            ),
        ] {
            let encoding =
                bcode_model_provider_runtime::StructuredOutputWireEncoding::compile(&schema, true)
                    .unwrap();
            assert!(encoding.is_adapted());
            let wire = strict_openai_schema(encoding.schema()).unwrap();
            assert_eq!(wire["type"], "object");
            assert_eq!(
                encoding
                    .decode(serde_json::json!({"result":value}))
                    .unwrap(),
                value
            );
            assert!(encoding.decode(serde_json::json!({"wrong":value})).is_err());
            assert!(
                encoding
                    .decode(serde_json::json!({"result":value,"extra":true}))
                    .is_err()
            );
        }
        let schema = serde_json::json!({"type":"array","items":{"$ref":"#/$defs/Map"},"$defs":{"Map":{"type":"object","additionalProperties":{"type":"string"}}}});
        let encoding =
            bcode_model_provider_runtime::StructuredOutputWireEncoding::compile(&schema, true)
                .unwrap();
        assert!(strict_openai_schema(encoding.schema()).is_ok());
        assert_eq!(
            encoding
                .decode(serde_json::json!({"result":[[{"key":"a","value":"b"}]]}))
                .unwrap(),
            serde_json::json!([{"a":"b"}])
        );
        let object = serde_json::json!({
            "type":"object","required":["ok"],"properties":{"ok":{"type":"boolean"}}
        });
        let encoding =
            bcode_model_provider_runtime::StructuredOutputWireEncoding::compile(&object, true)
                .unwrap();
        assert!(!encoding.is_adapted());
        assert_eq!(encoding.schema(), &object);
    }

    #[test]
    fn structured_wire_optional_properties_accept_null_and_decode_as_omitted() {
        let schema = serde_json::json!({
            "type":"object",
            "required":["verdict"],
            "properties":{
                "verdict":{"type":"string"},
                "reason":{"type":"string"},
                "details":{"type":"object","properties":{"line":{"type":"integer"}}}
            }
        });
        let encoding =
            bcode_model_provider_runtime::StructuredOutputWireEncoding::compile(&schema, true)
                .unwrap();
        assert!(encoding.is_adapted());
        let wire = strict_openai_schema(encoding.schema()).unwrap();
        assert_eq!(
            wire["properties"]["reason"],
            serde_json::json!({"anyOf":[{"type":"string"},{"type":"null"}]})
        );
        let model_output =
            serde_json::json!({"verdict":"ok","reason":null,"details":{"line":null}});
        assert!(
            jsonschema::validator_for(&wire)
                .unwrap()
                .is_valid(&model_output)
        );

        let decoded = encoding.decode(model_output).unwrap();

        assert_eq!(decoded, serde_json::json!({"verdict":"ok","details":{}}));
        assert!(
            jsonschema::validator_for(&schema)
                .unwrap()
                .is_valid(&decoded)
        );
    }

    #[test]
    fn strict_tool_schemas_let_optional_arguments_be_null() {
        let mut request = test_request(Vec::new());
        request.tool_schema_mode = Some(bcode_model::ToolSchemaMode::Strict);
        request.tools = vec![bcode_model::ToolDefinition {
            name: "worktree.create".to_string(),
            description: "Create a worktree".to_string(),
            input_schema: serde_json::json!({
                "type":"object",
                "required":["name"],
                "properties":{
                    "name":{"type":"string"},
                    "branch":{"type":"string"},
                    "detach":{"type":"boolean"}
                }
            }),
        }];

        let tools = model_tools_to_responses_tools(&request, OpenAiCompatibleDialect::ResponsesApi)
            .expect("strict tools");

        let parameters = &tools[0].parameters;
        assert_eq!(tools[0].strict, Some(true));
        assert_eq!(
            parameters["required"],
            serde_json::json!(["branch", "detach", "name"])
        );
        assert_eq!(
            parameters["properties"]["name"],
            serde_json::json!({"type":"string"})
        );
        for optional in ["branch", "detach"] {
            assert_eq!(
                parameters["properties"][optional]["anyOf"][1],
                serde_json::json!({"type":"null"})
            );
        }
        assert!(
            jsonschema::validator_for(parameters)
                .unwrap()
                .is_valid(&serde_json::json!({"name":"x","branch":null,"detach":null}))
        );
    }

    fn map_tool_request() -> ModelTurnRequest {
        let mut request = test_request(Vec::new());
        request.tool_schema_mode = Some(bcode_model::ToolSchemaMode::Strict);
        request.tools = vec![
            bcode_model::ToolDefinition {
                name: "feedback.record".to_string(),
                description: "Record feedback".to_string(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "required": ["text"],
                    "properties": {
                        "text": {"type": "string"},
                        "facets": {"type": "object", "additionalProperties": {"type": "string"}}
                    },
                    "additionalProperties": false
                }),
            },
            bcode_model::ToolDefinition {
                name: "mixed.map".to_string(),
                description: "Fixed and dynamic properties".to_string(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {"fixed": {"type": "string"}},
                    "additionalProperties": {"type": "string"}
                }),
            },
        ];
        request
    }

    #[test]
    fn strict_tools_with_maps_are_encoded_and_inexpressible_tools_sent_non_strict() {
        let request = map_tool_request();
        for dialect in [
            OpenAiCompatibleDialect::ResponsesApi,
            OpenAiCompatibleDialect::ChatGptCodex,
        ] {
            let tools = model_tools_to_responses_tools(&request, dialect).expect("tools project");
            let facets = &tools[0].parameters["properties"]["facets"];
            assert_eq!(facets["anyOf"][0]["type"], "array");
            assert!(
                jsonschema::validator_for(&tools[0].parameters)
                    .unwrap()
                    .is_valid(&serde_json::json!({
                        "text": "x",
                        "facets": [{"key": "bcode.model", "value": "luna"}]
                    }))
            );
            assert_eq!(tools[1].parameters, request.tools[1].input_schema);
            assert_ne!(tools[1].strict, Some(true));
        }
        let tools = model_tools_to_chat_tools(&request, OpenAiCompatibleDialect::ChatCompletions)
            .expect("chat tools project");
        assert_eq!(tools[0].function.strict, Some(true));
        assert_eq!(tools[1].function.strict, None);
    }

    #[test]
    fn map_encoded_tool_calls_publish_canonical_arguments_without_wire_deltas() {
        let request = map_tool_request();
        let turn = TurnState::default();
        turn.install_tool_schemas(&request);
        let wire = r#"{"text":"x","facets":[{"key":"bcode.model","value":"luna"}]}"#;
        turn.push(ProviderTurnEvent::ToolCallStarted {
            call_id: "call-1".into(),
            name: "feedback.record".into(),
        });
        turn.push(ProviderTurnEvent::ToolCallDelta {
            call_id: "call-1".into(),
            delta: wire.into(),
        });
        let calls = BTreeMap::from([(
            0,
            ToolCallAccumulator {
                id: Some("call-1".to_owned()),
                name: Some("feedback.record".to_owned()),
                arguments: wire.to_owned(),
                emitted_argument_bytes: 0,
                started: true,
                contradicted: false,
            },
        )]);
        finish_tool_calls(
            &TurnEventSink(&turn),
            &calls,
            &BTreeMap::new(),
            OpenAiCompatibleDialect::ResponsesApi,
        )
        .expect("tool call finishes");
        let events = turn.drain();
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, ProviderTurnEvent::ToolCallDelta { .. }))
        );
        let finished = events
            .iter()
            .find_map(|event| match event {
                ProviderTurnEvent::ToolCallFinished { call } => Some(call),
                _ => None,
            })
            .expect("finished call");
        assert_eq!(
            finished.arguments,
            serde_json::json!({"text": "x", "facets": {"bcode.model": "luna"}})
        );
    }

    #[test]
    fn strict_empty_object_schema_includes_empty_properties_and_required() {
        let settings = test_settings(test_api_key_auth(), OpenAiCompatibleDialect::ResponsesApi);
        let mut request = test_request(Vec::new());
        request.structured_output = Some(bcode_model::StructuredOutputRequest {
            name: "ConformanceResult".to_string(),
            schema: serde_json::json!({"type": "object"}),
            strict: true,
        });

        let body = build_responses_request(&settings, &request, "model").expect("request");
        let schema = &body["text"]["format"]["schema"];
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(schema["properties"], serde_json::json!({}));
        assert_eq!(schema["required"], serde_json::json!([]));
    }

    #[test]
    fn non_object_strict_structured_output_schema_is_rejected() {
        let settings = test_settings(test_api_key_auth(), OpenAiCompatibleDialect::ResponsesApi);
        let mut request = test_request(Vec::new());
        request.structured_output = Some(bcode_model::StructuredOutputRequest {
            name: "ConformanceResult".to_string(),
            schema: serde_json::json!(["not", "an", "object"]),
            strict: true,
        });

        let error = build_responses_request(&settings, &request, "model")
            .expect_err("invalid schema must fail before transport");
        assert_eq!(error.code, "invalid_structured_output_schema");
    }

    #[test]
    fn structured_output_name_must_be_openai_portable() {
        let settings = test_settings(test_api_key_auth(), OpenAiCompatibleDialect::ResponsesApi);
        let mut request = test_request(Vec::new());
        request.structured_output = Some(bcode_model::StructuredOutputRequest {
            name: "bcode_loop_plugin::LoopIteration".to_string(),
            schema: serde_json::json!({"type": "object"}),
            strict: true,
        });
        let error = validate_openai_request(&settings, &request)
            .expect_err("invalid name must fail before transport");
        assert_eq!(error.code, "invalid_structured_output_name");

        request.structured_output.as_mut().expect("request").name =
            "bcode_loop_plugin__LoopIteration".to_string();
        validate_openai_request(&settings, &request).expect("portable name");
        let body = build_responses_request(&settings, &request, "model").expect("request");
        assert_eq!(
            body["text"]["format"]["name"],
            "bcode_loop_plugin__LoopIteration"
        );

        let chat_settings = test_settings(
            test_api_key_auth(),
            OpenAiCompatibleDialect::ChatCompletions,
        );
        let chat = serde_json::to_value(
            build_chat_completion_request(&chat_settings, &request, "model").expect("chat request"),
        )
        .expect("chat JSON");
        assert_eq!(
            chat["response_format"]["json_schema"]["name"],
            "bcode_loop_plugin__LoopIteration"
        );
    }

    #[test]
    fn responses_request_projects_typed_openai_extension() {
        let settings = test_settings(test_api_key_auth(), OpenAiCompatibleDialect::ResponsesApi);
        let mut request = test_request(Vec::new());
        request.tool_call_policy.parallel = Some(false);
        request
            .provider_context
            .set_extension(&OpenAiResponsesRequestOptions {
                service_tier: Some(OpenAiServiceTier::Priority),
                truncation: Some(OpenAiTruncation::Disabled),
                safety_identifier: Some("user-123".to_string()),
                prompt_cache_retention: Some(OpenAiPromptCacheRetention::TwentyFourHours),
            })
            .expect("typed extension should encode");

        let body = build_responses_request(&settings, &request, "model")
            .expect("typed extension should project");

        assert_eq!(body["service_tier"], "priority");
        assert_eq!(body["truncation"], "disabled");
        assert_eq!(body["safety_identifier"], "user-123");
        assert_eq!(body["prompt_cache_retention"], "24h");
    }

    #[test]
    fn ultrafast_tier_is_requested_but_billed_only_when_confirmed() {
        let settings = test_settings(test_api_key_auth(), OpenAiCompatibleDialect::ResponsesApi);
        let mut request = test_request(Vec::new());
        request
            .provider_context
            .set_extension(&OpenAiResponsesRequestOptions {
                service_tier: Some(OpenAiServiceTier::Ultrafast),
                ..OpenAiResponsesRequestOptions::default()
            })
            .expect("typed extension should encode");

        let body = build_responses_request(&settings, &request, "gpt-6.2-sol")
            .expect("ultrafast request should build");
        assert_eq!(body["service_tier"], "ultrafast");
        // OpenAI may serve the request at another tier, so the request alone selects no tariff.
        assert_eq!(openai_usage_context(&request).service_tier, None);

        let event = serde_json::json!({"response": {
            "service_tier":"ultrafast", "usage":{"input_tokens":100,"output_tokens":10}
        }});
        let usage = token_usage_from_responses_event(&event, OpenAiCompatibleDialect::ResponsesApi)
            .unwrap();
        assert_eq!(
            usage.pricing_context.service_tier.as_deref(),
            Some("ultrafast")
        );
    }

    #[test]
    fn typed_openai_extension_rejects_malformed_payload() {
        let settings = test_settings(test_api_key_auth(), OpenAiCompatibleDialect::ResponsesApi);
        let mut request = test_request(Vec::new());
        request.tool_call_policy.parallel = Some(false);
        request.provider_context.request.insert(
            format!("bcode.extension/{PROVIDER_ID}"),
            bcode_model::ProviderRequestValue::String {
                value: "not-an-object".to_string(),
            },
        );

        let error = validate_openai_request(&settings, &request)
            .expect_err("malformed typed extension must fail");
        assert_eq!(error.code, "invalid_openai_request_extension");
    }

    #[test]
    fn typed_openai_extension_rejects_wrong_surface_and_foreign_owner() {
        let chat = test_settings(
            test_api_key_auth(),
            OpenAiCompatibleDialect::ChatCompletions,
        );
        let mut request = test_request(Vec::new());
        request.tool_call_policy.parallel = Some(false);
        request
            .provider_context
            .set_extension(&OpenAiResponsesRequestOptions::default())
            .expect("extension should encode");
        let error =
            validate_openai_request(&chat, &request).expect_err("chat must reject extension");
        assert_eq!(error.code, "chat_provider_extensions_unsupported");

        let responses = test_settings(test_api_key_auth(), OpenAiCompatibleDialect::ResponsesApi);
        request.provider_context.request.insert(
            "bcode.extension/other.provider".to_string(),
            bcode_model::ProviderRequestValue::Object {
                value: BTreeMap::new(),
            },
        );
        let error =
            validate_openai_request(&responses, &request).expect_err("foreign owner must fail");
        assert_eq!(error.code, "foreign_provider_extension");
    }

    #[test]
    fn openai_preflight_rejects_unmapped_controls() {
        let chat = test_settings(
            test_api_key_auth(),
            OpenAiCompatibleDialect::ChatCompletions,
        );
        let mut request = test_request(Vec::new());
        request.tool_call_policy.parallel = Some(false);
        request.parameters.reasoning_budget_tokens = Some(128);
        let error = validate_openai_request(&chat, &request).expect_err("budget must fail");
        assert_eq!(error.code, "reasoning_budget_unsupported");

        request.parameters = bcode_model::ModelParameters::default();
        request.parameters.reasoning_summary = Some("auto".to_string());
        let error = validate_openai_request(&chat, &request).expect_err("summary must fail");
        assert_eq!(error.code, "reasoning_controls_unsupported");
        assert!(
            error
                .message
                .contains("chat_completions dialect via provider_setting"),
            "rejection must explain how the dialect was selected: {}",
            error.message
        );
        for (key, expected) in [
            ("dialect", "chat_completions"),
            ("dialect_source", "provider_setting"),
            ("auth_kind", "api_key"),
            ("auth_source", "test"),
            ("context_auth_credentials", "absent"),
            ("requested_reasoning_summary", "auto"),
        ] {
            assert_eq!(
                error.diagnostic_context.get(key).map(String::as_str),
                Some(expected),
                "diagnostic_context[{key}]"
            );
        }
        assert!(
            !error
                .diagnostic_context
                .values()
                .any(|value| value == "token"),
            "resolution diagnostics must never carry credential values"
        );

        request.parameters = bcode_model::ModelParameters::default();
        request.provider_context.request.insert(
            "custom".to_string(),
            bcode_model::ProviderRequestValue::Bool { value: true },
        );
        let error = validate_openai_request(&chat, &request).expect_err("options must fail");
        assert_eq!(error.code, "chat_provider_options_unsupported");
    }

    #[test]
    fn dialect_resolution_reports_its_source() {
        let api_key = test_api_key_auth();
        let (dialect, source) =
            resolve_dialect(&test_chatgpt_auth(), &ProviderRequestContext::default());
        assert_eq!(dialect, OpenAiCompatibleDialect::ChatGptCodex);
        assert_eq!(source, DialectSource::ChatGptAuth);

        let mut context = ProviderRequestContext::default();
        assert_eq!(
            resolve_dialect(&api_key, &context),
            (
                OpenAiCompatibleDialect::ChatCompletions,
                DialectSource::Default
            )
        );

        context
            .settings
            .insert("dialect".to_string(), "responses_api".to_string());
        assert_eq!(
            resolve_dialect(&api_key, &context),
            (
                OpenAiCompatibleDialect::ResponsesApi,
                DialectSource::ProviderSetting
            )
        );

        context
            .settings
            .insert("dialect".to_string(), "not-a-dialect".to_string());
        assert_eq!(
            resolve_dialect(&api_key, &context),
            (
                OpenAiCompatibleDialect::ChatCompletions,
                DialectSource::UnrecognizedSetting
            )
        );

        context.settings.clear();
        context
            .env
            .insert("BCODE_OPENAI_DIALECT".to_string(), "responses".to_string());
        assert_eq!(
            resolve_dialect(&api_key, &context),
            (
                OpenAiCompatibleDialect::ResponsesApi,
                DialectSource::Environment
            )
        );
    }

    #[test]
    fn responses_surfaces_accept_text_projected_tool_image_references() {
        let message = ModelMessage {
            role: MessageRole::Tool,
            content: vec![ContentBlock::ToolResult {
                result: bcode_model::ToolResult {
                    call_id: "call-1".to_string(),
                    output: "read image".to_string(),
                    is_error: false,
                    content: vec![bcode_model::ToolResultContent::ImageRef {
                        image: bcode_model::ImageRefContent {
                            path: "/tmp/image.png".to_string(),
                            mime_type: "image/png".to_string(),
                            artifact_id: None,
                            reference_key: None,
                            metadata: bcode_model::ImageMetadata {
                                width: Some(100),
                                height: Some(50),
                                byte_len: Some(1234),
                                source_path: Some("/tmp/image.png".to_string()),
                            },
                        },
                    }],
                },
            }],
        };
        let mut request = test_request(vec![message.clone()]);
        request.tool_call_policy.parallel = Some(false);

        for settings in [
            test_settings(test_api_key_auth(), OpenAiCompatibleDialect::ResponsesApi),
            test_settings(test_chatgpt_auth(), OpenAiCompatibleDialect::ChatGptCodex),
        ] {
            validate_openai_request(&settings, &request)
                .expect("Responses surfaces project image references as text");
        }
        let chat = test_settings(
            test_api_key_auth(),
            OpenAiCompatibleDialect::ChatCompletions,
        );
        let error = validate_openai_request(&chat, &request)
            .expect_err("Chat Completions cannot project structured image references");
        assert_eq!(error.code, "openai_feature_unsupported");

        let items = responses_tool_items(&message);
        assert!(items.iter().any(|item| matches!(
            item,
            ResponsesInputItem::Message { content, .. }
                if content.iter().any(|content| matches!(
                    content,
                    ResponsesContent::InputText { text, prompt_cache_breakpoint: None }
                        if text.contains("/tmp/image.png") && text.contains("100x50")
                ))
        )));
    }

    #[test]
    fn openai_preflight_negotiates_reuse_by_dialect() {
        let mut request = test_request(Vec::new());
        request.tool_call_policy.parallel = Some(false);
        request.conversation_reuse.mode = bcode_model::ConversationReuseMode::Auto;

        let chat = test_settings(
            test_api_key_auth(),
            OpenAiCompatibleDialect::ChatCompletions,
        );
        let error = validate_openai_request(&chat, &request)
            .expect_err("chat completions must reject native reuse");
        assert_eq!(error.code, "conversation_reuse_unsupported");

        let codex = test_settings(test_chatgpt_auth(), OpenAiCompatibleDialect::ChatGptCodex);
        validate_openai_request(&codex, &request).expect("Codex supports provider-state reuse");

        let responses = test_settings(test_api_key_auth(), OpenAiCompatibleDialect::ResponsesApi);
        validate_openai_request(&responses, &request)
            .expect("Responses supports previous-response reuse");
    }

    #[test]
    fn openai_preflight_validates_reuse_and_tool_choice() {
        let responses = test_settings(test_api_key_auth(), OpenAiCompatibleDialect::ResponsesApi);
        let mut request = test_request(Vec::new());
        request.tool_call_policy.parallel = Some(false);
        request.conversation_reuse.previous_provider_response_id = Some("response".to_string());
        let error = validate_openai_request(&responses, &request).expect_err("disabled reuse");
        assert_eq!(error.code, "conversation_reuse_disabled");

        request.conversation_reuse.mode = bcode_model::ConversationReuseMode::Auto;
        request.conversation_reuse.previous_provider_response_id = None;
        request.conversation_reuse.new_messages_start_index = Some(1);
        let error = validate_openai_request(&responses, &request).expect_err("missing response id");
        assert_eq!(error.code, "conversation_reuse_index_without_response");

        request.conversation_reuse = bcode_model::ConversationReuseHints::default();
        request.tool_call_policy.choice = bcode_model::ToolChoice::Required;
        let error = validate_openai_request(&responses, &request).expect_err("missing tools");
        assert_eq!(error.code, "tool_choice_without_tools");
    }

    /// A cancelled turn reports the usage its worker had received when it stopped.
    #[tokio::test]
    async fn a_cancelled_turn_reports_its_billed_usage() {
        let mut request = test_request(Vec::new());
        request.metadata.insert(
            bcode_model::CAPTURE_ORIGINAL_USAGE_METADATA_KEY.to_owned(),
            "true".to_owned(),
        );
        let turn = TurnState::default();
        turn.configure_original_usage(
            &request,
            OpenAiCompatibleDialect::ChatCompletions,
            "test-model",
        );
        let (taken, mut first) = tokio::sync::mpsc::unbounded_channel();
        let events = TurnEvents::new(move |event| {
            let _ = taken.send(event);
            Ok(())
        });
        let cancellation = ServiceCancellation::default();
        turn.push(ProviderTurnEvent::TurnStarted);
        let worker = async {
            assert_eq!(first.recv().await, Some(ProviderTurnEvent::TurnStarted));
            turn.observe_usage(
                r#"{"choices":[],"usage":{"prompt_tokens":17,"completion_tokens":4,"total_tokens":21}}"#,
            );
            cancellation.cancel();
            turn.cancelled().await;
            turn.push(ProviderTurnEvent::Cancelled);
            turn.push(ProviderTurnEvent::TurnFinished {
                stop_reason: StopReason::Cancelled,
            });
        };
        let (response, ()) = tokio::join!(
            forward_turn(&turn.queue, &cancellation, &events, |_| {}),
            worker
        );
        assert_eq!(response.stop_reason, Some(StopReason::Cancelled));
        assert_eq!(
            response.final_usage.expect("billing").total_tokens,
            Some(21)
        );
        assert!(response.final_original_usage.is_some());
    }

    #[test]
    fn granular_capabilities_are_dialect_specific_and_do_not_assume_model_support() {
        use bcode_model::{
            CapabilitySupport, ModelFeatureSupport, ModelParameterKey, RequestedModelFeature,
            StructuredOutputMode,
        };
        let chat = openai_feature_support(OpenAiCompatibleDialect::ChatCompletions);
        let responses = openai_feature_support(OpenAiCompatibleDialect::ResponsesApi);
        let codex = openai_feature_support(OpenAiCompatibleDialect::ChatGptCodex);

        assert!(chat.has_complete_inventory());
        assert!(responses.has_complete_inventory());
        assert!(codex.has_complete_inventory());
        assert!(
            chat.parameter(ModelParameterKey::StopSequences)
                .is_guaranteed()
        );
        assert!(matches!(
            responses.parameter(ModelParameterKey::StopSequences),
            CapabilitySupport::Unsupported { .. }
        ));
        assert!(matches!(
            codex.parameter(ModelParameterKey::Temperature),
            CapabilitySupport::Unsupported { .. }
        ));
        // As the request shape has it: the limit is left out for Codex.
        for (dialect, support) in [
            (OpenAiCompatibleDialect::ChatCompletions, &chat),
            (OpenAiCompatibleDialect::ResponsesApi, &responses),
            (OpenAiCompatibleDialect::ChatGptCodex, &codex),
        ] {
            assert_eq!(
                support
                    .parameter(ModelParameterKey::MaxOutputTokens)
                    .is_guaranteed(),
                dialect
                    .responses_request_capabilities()
                    .supports_max_output_tokens
            );
        }
        assert!(
            responses
                .structured_output(StructuredOutputMode::StrictJsonSchema)
                .is_guaranteed()
        );
        assert!(matches!(
            responses.negotiate(
                &ModelFeatureSupport::default(),
                RequestedModelFeature::StructuredOutput(StructuredOutputMode::StrictJsonSchema)
            ),
            bcode_model::NegotiatedFeatureSupport::Unknown {
                scope: bcode_model::CapabilityScope::Model
            }
        ));
    }

    #[test]
    fn capabilities_advertise_parallel_tool_transport_support() {
        assert!(
            capabilities()
                .capabilities
                .contains(&ProviderCapability::ParallelToolCalls)
        );
    }

    #[test]
    fn openai_model_candidates_advertise_parallel_tool_support() {
        let settings = test_settings(test_api_key_auth(), OpenAiCompatibleDialect::ResponsesApi);
        let models = apply_provider_static_metadata(
            &settings,
            model_infos_from_ids(&["model".to_owned()], Some("model")),
        );

        assert!(
            models[0]
                .capabilities
                .contains(&ModelCapability::ParallelToolCalls)
        );
    }

    #[test]
    fn unknown_xai_candidates_do_not_assume_documented_tool_capabilities() {
        let mut settings = test_settings(
            test_api_key_auth(),
            OpenAiCompatibleDialect::ChatCompletions,
        );
        settings.base_url = DEFAULT_XAI_BASE_URL.to_owned();
        settings.model_ids = vec!["fixture-unknown-xai".to_owned()];
        settings.default_model = Some("fixture-unknown-xai".to_owned());
        let models =
            apply_provider_static_metadata(&settings, discovery::offline_models(&settings, None));
        let unknown = models
            .iter()
            .find(|model| model.model_id == "fixture-unknown-xai")
            .unwrap();
        assert_eq!(unknown.capabilities, Vec::new());
        assert!(unknown.pricing.is_none());
        assert!(unknown.context_window.is_none());
    }

    #[test]
    fn custom_backend_model_candidates_do_not_assume_parallel_tool_support() {
        let mut settings =
            test_settings(test_api_key_auth(), OpenAiCompatibleDialect::ResponsesApi);
        settings.base_url = "https://custom.example/v1".to_owned();
        let models = apply_provider_static_metadata(
            &settings,
            model_infos_from_ids(&["model".to_owned()], Some("model")),
        );

        assert!(
            !models[0]
                .capabilities
                .contains(&ModelCapability::ParallelToolCalls)
        );
    }

    fn model_item(id: &str, created: i64) -> ModelResponseItem {
        ModelResponseItem {
            id: id.to_string(),
            created: Some(created),
            metadata: BTreeMap::new(),
        }
    }

    #[test]
    fn gzip_request_builder_sets_encoding_and_measures_transmitted_body() {
        use std::io::Read as _;
        let mut request = test_request(vec![]);
        request
            .provider_context
            .settings
            .insert("request_compression".to_string(), "gzip".to_string());
        let original = "AQID".repeat(4096).into_bytes();
        let turn = TurnState::default();
        let http = prepare_http_body(
            Client::new().post("http://localhost/test"),
            original.clone(),
            &request,
            ProviderRequestProjection {
                context_representation: None,
                serialized_body_bytes: Some(original.len() as u64),
                ..Default::default()
            },
            Some(&turn),
        )
        .expect("prepare")
        .build()
        .expect("HTTP request");
        assert_eq!(http.headers()[reqwest::header::CONTENT_ENCODING], "gzip");
        let body = http.body().expect("body").as_bytes().expect("bytes");
        let mut decoded = Vec::new();
        flate2::read::GzDecoder::new(body)
            .read_to_end(&mut decoded)
            .expect("decode");
        assert_eq!(decoded, original);
        let events = turn.drain();
        let ProviderTurnEvent::RequestProjection { projection } = &events[0] else {
            panic!("projection")
        };
        assert_eq!(projection.encoded_body_bytes, Some(body.len() as u64));
        assert!(body.len() < original.len());
    }

    fn assert_single_body_measurement(turn: &TurnState, bytes: usize) {
        let events = turn.drain();
        let projections: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                ProviderTurnEvent::RequestProjection { projection } => Some(projection),
                _ => None,
            })
            .collect();
        assert_eq!(projections.len(), 1);
        assert_eq!(projections[0].serialized_body_bytes, Some(bytes as u64));
    }

    /// The body of the one request that `request` makes when the whole plugin serves it.
    async fn served_body(mut request: ModelTurnRequest) -> serde_json::Value {
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
        let address = listener.local_addr().expect("address");
        let worker = thread::spawn(move || {
            let (stream, _) = listener.accept().expect("connection");
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .expect("timeout");
            let mut reader = std::io::BufReader::new(stream);
            let mut length = 0;
            loop {
                let mut line = String::new();
                let read = std::io::BufRead::read_line(&mut reader, &mut line).expect("header");
                if read == 0 || line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().expect("length");
                }
            }
            let mut body = vec![0; length];
            std::io::Read::read_exact(&mut reader, &mut body).expect("body");
            std::io::Write::write_all(
                reader.get_mut(),
                b"HTTP/1.1 400 Bad Request\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
            )
            .expect("response");
            serde_json::from_slice(&body).expect("JSON body")
        });
        request
            .provider_context
            .settings
            .insert("base_url".into(), format!("http://{address}"));
        let plugin = OpenAiCompatibleProviderPlugin::default();
        let served = plugin
            .run_turn(
                &Call::detached(),
                request,
                TurnEvents::new(|_| Ok(())),
                ServiceCancellation::default(),
            )
            .await
            .expect("turn is served");
        assert_eq!(served.stop_reason, Some(StopReason::Error));
        plugin.release().await.unwrap();
        // A turn that made no request fails here instead of leaving the listener waiting.
        drop(std::net::TcpStream::connect(address));
        worker.join().expect("request captured")
    }

    fn codex_body(request: &ModelTurnRequest) -> serde_json::Value {
        let request = prepare_session_request(request).expect("request prepares");
        let settings = settings_for_context(&request.provider_context);
        assert_eq!(settings.dialect, OpenAiCompatibleDialect::ChatGptCodex);
        build_responses_request(&settings, &request, "model").expect("request builds")
    }

    #[tokio::test]
    async fn a_turn_with_caching_off_sends_no_cache_mark_in_any_dialect() {
        for (dialect, marks) in [
            ("chat_completions", [].as_slice()),
            (
                "responses_api",
                &[
                    "prompt_cache_breakpoint",
                    "prompt_cache_key",
                    "prompt_cache_options",
                    "prompt_cache_retention",
                ],
            ),
            (
                "chatgpt_codex",
                &["prompt_cache_breakpoint", "prompt_cache_key"],
            ),
        ] {
            // The ChatGPT dialect always calls the real service, so only its body is built.
            let codex = dialect == "chatgpt_codex";
            let mut request = test_request(vec![ModelMessage {
                role: MessageRole::User,
                content: vec![
                    ContentBlock::Text {
                        text: "hello".to_string(),
                    },
                    ContentBlock::CachePoint {
                        hint: bcode_model::PromptCachePoint::default(),
                    },
                ],
            }]);
            request.system_prompt = Some("stable instructions".to_string());
            request.prompt_cache.key = Some("session".to_string());
            request.prompt_cache.cache_system_prompt = true;
            request.provider_context.settings =
                BTreeMap::from([("dialect".into(), dialect.into())]);
            let credential = if codex { "access_token" } else { "api_key" };
            request.provider_context.auth = Some(bcode_model::ProviderAuthContext {
                credentials: BTreeMap::from([(
                    credential.to_string(),
                    bcode_model::ProviderAuthCredential {
                        value: "test".to_string(),
                        source: None,
                    },
                )]),
                ..bcode_model::ProviderAuthContext::default()
            });
            if dialect == "responses_api" {
                request.provider_context.request = BTreeMap::from([
                    (
                        "prompt_cache_key".into(),
                        bcode_model::ProviderRequestValue::from(serde_json::json!("configured")),
                    ),
                    (
                        "prompt_cache_options".into(),
                        bcode_model::ProviderRequestValue::from(
                            serde_json::json!({"mode": "implicit", "ttl": "30m"}),
                        ),
                    ),
                ]);
                request
                    .provider_context
                    .set_extension(&OpenAiResponsesRequestOptions {
                        prompt_cache_retention: Some(OpenAiPromptCacheRetention::TwentyFourHours),
                        ..OpenAiResponsesRequestOptions::default()
                    })
                    .expect("typed extension encodes");
            }
            let cache_marks = |body: &serde_json::Value| {
                let body = body.to_string();
                [
                    "cache_control",
                    "prompt_cache_breakpoint",
                    "prompt_cache_key",
                    "prompt_cache_options",
                    "prompt_cache_retention",
                ]
                .into_iter()
                .filter(|mark| body.contains(&format!("\"{mark}\"")))
                .collect::<Vec<_>>()
            };

            // The same hints and options do mark the request while caching is on.
            let body = if codex {
                codex_body(&request)
            } else {
                served_body(request.clone()).await
            };
            assert_eq!(cache_marks(&body), marks, "{dialect}");

            request.prompt_cache.mode = bcode_model::PromptCacheMode::Off;
            assert_eq!(openai_usage_context(&request).prompt_cache_retention, None);
            let body = if codex {
                codex_body(&request)
            } else {
                served_body(request).await
            };
            assert_eq!(cache_marks(&body), [] as [&str; 0], "{dialect}: {body}");
        }
    }

    #[test]
    fn caching_off_keeps_a_configured_opt_out_of_implicit_caching() {
        let settings = test_settings(test_api_key_auth(), OpenAiCompatibleDialect::ResponsesApi);
        let mut request = test_request(vec![text_message(MessageRole::User, "hello")]);
        request.prompt_cache = bcode_model::PromptCacheHints::off();
        request.provider_context.request = BTreeMap::from([(
            "prompt_cache_options".into(),
            bcode_model::ProviderRequestValue::from(
                serde_json::json!({"mode": "explicit", "ttl": "30m"}),
            ),
        )]);
        let body = build_responses_request(&settings, &request, "model").unwrap();
        assert_eq!(
            body["prompt_cache_options"],
            serde_json::json!({"mode": "explicit"})
        );
    }

    #[tokio::test]
    async fn image_projection_bytes_match_http_bodies_on_both_api_shapes() {
        for dialect in [
            OpenAiCompatibleDialect::ChatCompletions,
            OpenAiCompatibleDialect::ResponsesApi,
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
            let address = listener.local_addr().expect("address");
            let worker = thread::spawn(move || {
                let (mut stream, _) = listener.accept().expect("connection");
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .expect("timeout");
                let mut reader = std::io::BufReader::new(&mut stream);
                let mut headers = String::new();
                loop {
                    let mut line = String::new();
                    std::io::BufRead::read_line(&mut reader, &mut line).expect("header");
                    assert_ne!(line, "");
                    if line == "\r\n" {
                        break;
                    }
                    headers.push_str(&line);
                }
                assert!(
                    headers
                        .to_ascii_lowercase()
                        .contains("content-type: application/json")
                );
                let length = headers
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length: ")
                            .and_then(|value| value.parse::<usize>().ok())
                    })
                    .expect("length");
                let mut body = vec![0; length];
                std::io::Read::read_exact(&mut reader, &mut body).expect("body");
                drop(reader);
                std::io::Write::write_all(&mut stream, b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").expect("response");
                body
            });
            let image = bcode_model::ImageContent {
                mime_type: "image/png".to_string(),
                data_base64: "AQID".repeat(512),
                metadata: bcode_model::ImageMetadata::default(),
            };
            let request = test_request(vec![ModelMessage {
                role: MessageRole::User,
                content: vec![ContentBlock::Image {
                    image: image.clone(),
                }],
            }]);
            let mut settings = test_settings(test_api_key_auth(), dialect);
            settings.base_url = format!("http://{address}");
            let client = Client::new();
            let turn = TurnState::default();
            match dialect {
                OpenAiCompatibleDialect::ChatCompletions => {
                    send_chat_completion_request(
                        &client,
                        &settings,
                        "test",
                        &request,
                        "resolved-model",
                        Some(&turn),
                    )
                    .await
                    .expect("send");
                }
                _ => {
                    send_responses_request_to(
                        &client,
                        &settings,
                        "test",
                        &request,
                        "resolved-model",
                        Some(&turn),
                        &format!("http://{address}/responses"),
                    )
                    .await
                    .expect("send");
                }
            }
            let bytes = worker.join().expect("server");
            let body: serde_json::Value = serde_json::from_slice(&bytes).expect("JSON");
            assert_eq!(body["model"], "resolved-model");
            let url = match dialect {
                OpenAiCompatibleDialect::ChatCompletions => {
                    &body["messages"][0]["content"][0]["image_url"]["url"]
                }
                _ => &body["input"][0]["content"][0]["image_url"],
            };
            assert_eq!(url, &format!("data:image/png;base64,{}", image.data_base64));
            assert_single_body_measurement(&turn, bytes.len());
        }
    }

    #[tokio::test]
    async fn codex_replays_routing_header_across_requests_but_not_application_turns() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let worker = thread::spawn(move || {
            for expected in [false, true, false] {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let mut reader = std::io::BufReader::new(&mut stream);
                let mut headers = String::new();
                loop {
                    let mut line = String::new();
                    std::io::BufRead::read_line(&mut reader, &mut line).unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    assert_ne!(line, "");
                    headers.push_str(&line);
                }
                assert_eq!(
                    headers
                        .to_ascii_lowercase()
                        .contains("x-codex-turn-state: route-token"),
                    expected
                );
                let length = headers
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length: ")
                            .and_then(|v| v.parse::<usize>().ok())
                    })
                    .unwrap();
                let mut body = vec![0; length];
                std::io::Read::read_exact(&mut reader, &mut body).unwrap();
                drop(reader);
                std::io::Write::write_all(&mut stream, b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 0\r\nConnection: close\r\nx-codex-turn-state: route-token\r\n\r\n").unwrap();
            }
        });
        let mut settings = test_settings(
            AuthSettings::ApiKey("test".into()),
            OpenAiCompatibleDialect::ChatGptCodex,
        );
        settings.base_url = format!("http://{address}");
        let mut request = verification_turn_request(&bcode_model::VerifyModelRequest {
            model_id: "test-model".into(),
            prompt: "test".into(),
            timeout_seconds: None,
            provider_context: ProviderRequestContext::default(),
            metadata: BTreeMap::new(),
        });
        request.metadata.insert(
            bcode_model::APPLICATION_TURN_ID_METADATA_KEY.into(),
            "application-one".into(),
        );
        let client = Client::new();
        let turn = TurnState::default();
        for round in 0..3 {
            request.turn_id = format!("request-{round}");
            if round == 2 {
                request.metadata.insert(
                    bcode_model::APPLICATION_TURN_ID_METADATA_KEY.into(),
                    "application-two".into(),
                );
            }
            send_responses_request_to(
                &client,
                &settings,
                "test",
                &request,
                "test-model",
                Some(&turn),
                &format!("http://{address}/responses"),
            )
            .await
            .unwrap();
        }
        worker.join().unwrap();
    }

    pub fn test_settings(auth: AuthSettings, dialect: OpenAiCompatibleDialect) -> Settings {
        Settings {
            auth,
            auth_diagnostics: AuthDiagnostics {
                source: "test".to_string(),
                mode: "test".to_string(),
                detail: "test".to_string(),
            },
            dialect,
            dialect_source: DialectSource::ProviderSetting,
            base_url: DEFAULT_BASE_URL.to_string(),
            default_model: Some("model".to_string()),
            fallback_model: "model".to_string(),
            model_ids: vec!["model".to_string()],
            model_ids_are_explicit: true,
            catalog_provider_id: None,
            request_timeout: None,
            live_discovery_disabled: false,
            reasoning_replay: ReasoningReplay::Catalog,
        }
    }

    #[test]
    fn capabilities_include_default_retry_rules() {
        let capabilities = capabilities();

        assert!(capabilities.retry_rules.iter().any(|rule| {
            rule.id == "bcode.openai-compatible.unsupported-content-type"
                && rule.r#match.code.as_deref() == Some("http_400")
                && rule.r#match.message_contains.as_deref() == Some("Unsupported content type")
        }));
    }

    #[test]
    fn openai_overloaded_error_maps_to_overloaded_category() {
        let error = error_from_status(
            500,
            r#"{"error":{"message":"Our servers are currently overloaded. Please try again later.","code":"server_is_overloaded"}}"#,
        );

        assert_eq!(error.code, "server_is_overloaded");
        assert_eq!(error.category, ProviderErrorCategory::Overloaded);
        assert!(error.retryable);
    }

    #[test]
    fn openai_service_unavailable_maps_to_overloaded_category() {
        let error = error_from_status(
            503,
            r#"{"error":{"message":"Service unavailable","type":"server_error"}}"#,
        );

        assert_eq!(error.category, ProviderErrorCategory::Overloaded);
        assert!(error.retryable);
    }

    #[test]
    fn generic_server_errors_are_retryable_provider_internal_errors() {
        for status in [500, 502, 520, 599] {
            let error = error_from_status(status, &format!("error code: {status}"));

            assert_eq!(error.code, format!("http_{status}"));
            assert_eq!(error.category, ProviderErrorCategory::ProviderInternal);
            assert!(error.retryable);
        }
    }

    #[test]
    fn rate_limit_remains_separate_from_overload() {
        let error = error_from_status(
            429,
            r#"{"error":{"message":"Rate limit exceeded. Please try again later.","code":"rate_limit_exceeded"}}"#,
        );

        assert_eq!(error.category, ProviderErrorCategory::RateLimit);
    }

    #[test]
    fn subscription_quota_detection_matches_quota_rate_limit_only() {
        let quota = provider_error(
            "rate_limit_exceeded",
            ProviderErrorCategory::RateLimit,
            "usage limit reached for this subscription",
        );
        assert!(is_subscription_quota_error(&quota));

        let context = provider_error(
            "context_length_exceeded",
            ProviderErrorCategory::ContextLength,
            "maximum context length exceeded",
        );
        assert!(!is_subscription_quota_error(&context));
    }

    #[test]
    fn pool_cooldowns_apply_per_kind_and_only_without_a_provider_reset_time() {
        let pool = |quota| bcode_model::ProviderAuthPoolRouting {
            quota: Some(Box::new(quota)),
            ..Default::default()
        };
        let routing = pool(bcode_model::ProviderAuthPoolQuota {
            unknown_cooldown: Some("10m".to_owned()),
            rate_limit_cooldown: Some("20m".to_owned()),
            weekly_cooldown: Some("2d".to_owned()),
        });
        let refused =
            |message: &str| provider_error("refused", ProviderErrorCategory::RateLimit, message);
        let wait = |error: &ProviderError, routing: &bcode_model::ProviderAuthPoolRouting| {
            let before = unix_timestamp();
            let (retry_at, warning) = quota_error_retry_at_unix(error, routing);
            // The clock may move on by a second or two between the two readings.
            (retry_at.saturating_sub(before) / 10 * 10, warning)
        };
        let defaults = bcode_model::ProviderAuthPoolRouting::default();
        for (message, configured, default) in [
            ("quota exceeded", 600, 18_000),
            ("rate limit reached", 1_200, 18_000),
            ("weekly quota exceeded", 172_800, 604_800),
        ] {
            assert_eq!(wait(&refused(message), &routing), (configured, None));
            assert_eq!(wait(&refused(message), &defaults), (default, None));
        }

        let mut error = refused("weekly quota exceeded");
        error.retry = Some(Box::new(bcode_model::ProviderRetryHint {
            retry_after_ms: Some(90_000),
            ..Default::default()
        }));
        assert_eq!(wait(&error, &routing), (90, None));
        error.retry = Some(Box::new(bcode_model::ProviderRetryHint {
            retry_at_unix: Some(4_000_000_000),
            ..Default::default()
        }));
        assert_eq!(
            quota_error_retry_at_unix(&error, &routing),
            (4_000_000_000, None)
        );

        let invalid = pool(bcode_model::ProviderAuthPoolQuota {
            weekly_cooldown: Some("soon".to_owned()),
            ..Default::default()
        });
        let (seconds, warning) = wait(&refused("weekly quota exceeded"), &invalid);
        assert_eq!(seconds, 604_800);
        let warning = warning.expect("an unusable setting is named");
        assert!(
            warning.contains("weekly_cooldown") && warning.contains("soon"),
            "{warning}"
        );

        for (value, seconds, warns) in [
            ("1800", 1_800, false),
            ("30d", 2_592_000, false),
            ("31d", 2_592_000, true),
            ("99999999999999999d", 2_592_000, true),
        ] {
            let set = pool(bcode_model::ProviderAuthPoolQuota {
                weekly_cooldown: Some(value.to_owned()),
                ..Default::default()
            });
            let (applied, warning) = wait(&refused("weekly quota exceeded"), &set);
            assert_eq!((applied, warning.is_some()), (seconds, warns), "{value}");
        }
    }

    #[test]
    fn model_stream_client_defaults_to_no_total_timeout() {
        assert!(model_stream_client(None).is_ok());
    }

    #[test]
    fn request_timeout_setting_is_disabled_by_default() {
        let context = ProviderRequestContext::default();
        let settings = settings_for_context(&context);

        assert_eq!(settings.request_timeout, None);
    }

    #[test]
    fn request_timeout_setting_can_be_configured() {
        let mut context = ProviderRequestContext::default();
        context
            .settings
            .insert("openai.request_timeout_secs".to_string(), "17".to_string());
        let settings = settings_for_context(&context);

        assert_eq!(settings.request_timeout, Some(Duration::from_secs(17)));
    }

    fn test_chatgpt_auth() -> AuthSettings {
        AuthSettings::ChatGpt {
            access_token: "token".to_string(),
            refresh_token: None,
            expires_at: None,
            account_id: None,
            profile: None,
        }
    }

    fn test_api_key_auth() -> AuthSettings {
        AuthSettings::ApiKey("token".to_string())
    }

    #[test]
    fn declared_api_key_selection_preserves_provider_and_source_precedence() {
        let mut context = ProviderRequestContext {
            env: BTreeMap::from([
                ("BCODE_XAI_API_KEY".into(), "xai-primary".into()),
                ("XAI_API_KEY".into(), "xai-fallback".into()),
                ("BCODE_OPENAI_API_KEY".into(), "openai-primary".into()),
                ("OPENAI_API_KEY".into(), "openai-fallback".into()),
            ]),
            ..ProviderRequestContext::default()
        };
        let saved = SavedOpenAiAuth::default();
        let (auth, diagnostics) = openai_auth_settings(&saved, &context);
        assert!(matches!(auth, AuthSettings::ApiKey(value) if value == "xai-primary"));
        assert!(diagnostics.detail.contains("BCODE_XAI_API_KEY"));
        context.env.remove("BCODE_XAI_API_KEY");
        let (auth, diagnostics) = openai_auth_settings(&saved, &context);
        assert!(matches!(auth, AuthSettings::ApiKey(value) if value == "xai-fallback"));
        assert!(diagnostics.detail.contains("XAI_API_KEY"));
        context.env.remove("XAI_API_KEY");
        let (auth, diagnostics) = openai_auth_settings(&saved, &context);
        assert!(matches!(auth, AuthSettings::ApiKey(value) if value == "openai-primary"));
        assert!(diagnostics.detail.contains("BCODE_OPENAI_API_KEY"));
        context.env.remove("BCODE_OPENAI_API_KEY");
        let (auth, diagnostics) = openai_auth_settings(&saved, &context);
        assert!(matches!(auth, AuthSettings::ApiKey(value) if value == "openai-fallback"));
        assert!(diagnostics.detail.contains("OPENAI_API_KEY"));
    }

    #[test]
    fn semantic_runtime_auth_precedes_configured_and_conventional_environment_keys() {
        let context = ProviderRequestContext {
            auth: Some(bcode_model::ProviderAuthContext {
                scheme: Some("api_key".to_owned()),
                credentials: BTreeMap::from([(
                    "api_key".to_owned(),
                    bcode_model::ProviderAuthCredential {
                        value: "runtime-key".to_owned(),
                        source: Some("integrated_auth".to_owned()),
                    },
                )]),
                ..bcode_model::ProviderAuthContext::default()
            }),
            settings: BTreeMap::from([("api_key_env".to_owned(), "CUSTOM_OPENAI_KEY".to_owned())]),
            env: BTreeMap::from([
                ("CUSTOM_OPENAI_KEY".to_owned(), "configured-key".to_owned()),
                ("OPENAI_API_KEY".to_owned(), "conventional-key".to_owned()),
            ]),
            ..ProviderRequestContext::default()
        };
        let (auth, diagnostics) = openai_auth_settings(&SavedOpenAiAuth::default(), &context);
        assert!(matches!(auth, AuthSettings::ApiKey(value) if value == "runtime-key"));
        assert_eq!(diagnostics.source, "runtime_auth");
    }

    #[test]
    fn configured_api_key_environment_precedes_conventional_environment_key() {
        let context = ProviderRequestContext {
            settings: BTreeMap::from([("api_key_env".to_owned(), "CUSTOM_OPENAI_KEY".to_owned())]),
            env: BTreeMap::from([
                ("CUSTOM_OPENAI_KEY".to_owned(), "configured-key".to_owned()),
                ("OPENAI_API_KEY".to_owned(), "conventional-key".to_owned()),
            ]),
            auth: Some(bcode_model::ProviderAuthContext::default()),
            ..ProviderRequestContext::default()
        };
        let (auth, diagnostics) = openai_auth_settings(&SavedOpenAiAuth::default(), &context);
        assert!(matches!(auth, AuthSettings::ApiKey(value) if value == "configured-key"));
        assert_eq!(diagnostics.source, "runtime_context");
        assert!(diagnostics.detail.contains("CUSTOM_OPENAI_KEY"));
    }

    #[test]
    fn xai_model_never_uses_chatgpt_subscription_auth() {
        let context = ProviderRequestContext {
            auth: Some(bcode_model::ProviderAuthContext {
                profile: Some("openai".to_owned()),
                scheme: Some("chatgpt".to_owned()),
                credentials: BTreeMap::from([(
                    "access_token".to_owned(),
                    bcode_model::ProviderAuthCredential {
                        value: "chatgpt-token".to_owned(),
                        source: Some("integrated_auth".to_owned()),
                    },
                )]),
                ..bcode_model::ProviderAuthContext::default()
            }),
            env: BTreeMap::from([("BCODE_XAI_MODELS".to_owned(), "grok-4.3".to_owned())]),
            ..ProviderRequestContext::default()
        };
        let settings = settings_for_context(&context);
        assert!(matches!(settings.auth, AuthSettings::Missing));
        assert_eq!(settings.base_url, DEFAULT_XAI_BASE_URL);
        assert_eq!(settings.dialect, OpenAiCompatibleDialect::ResponsesApi);
    }

    #[test]
    fn runtime_context_chatgpt_auth_uses_context_env() {
        let context = ProviderRequestContext {
            env: BTreeMap::from([
                (
                    "BCODE_OPENAI_CODEX_ACCESS_TOKEN".to_string(),
                    "access-token".to_string(),
                ),
                (
                    "BCODE_OPENAI_CODEX_REFRESH_TOKEN".to_string(),
                    "refresh-token".to_string(),
                ),
                (
                    "BCODE_OPENAI_CODEX_EXPIRES_AT".to_string(),
                    "12345".to_string(),
                ),
                (
                    "BCODE_OPENAI_AUTH_PROFILE".to_string(),
                    "openai".to_string(),
                ),
                (
                    "BCODE_OPENAI_AUTH_VAULT".to_string(),
                    "/tmp/bcode-auth-vault".to_string(),
                ),
            ]),
            ..ProviderRequestContext::default()
        };

        let (auth, diagnostics) = openai_auth_settings(&SavedOpenAiAuth::default(), &context);

        match auth {
            AuthSettings::ChatGpt {
                access_token,
                refresh_token,
                expires_at,
                profile,
                ..
            } => {
                assert_eq!(access_token, "access-token");
                assert_eq!(refresh_token.as_deref(), Some("refresh-token"));
                assert_eq!(expires_at, Some(12_345));
                assert_eq!(profile.as_deref(), Some("openai"));
            }
            AuthSettings::Missing | AuthSettings::ApiKey(_) => panic!("expected ChatGPT auth"),
        }
        assert_eq!(diagnostics.source, "runtime_context");
        assert_eq!(diagnostics.mode, "chatgpt");
    }

    #[tokio::test]
    #[ignore = "live provider diagnostic; requires explicit schema path and selected profile"]
    async fn live_structured_schema_acceptance() {
        let Ok(path) = std::env::var("BCODE_SCHEMA_PROBE") else {
            return;
        };
        let schema: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let model =
            std::env::var("BCODE_SCHEMA_PROBE_MODEL").expect("explicit live model required");
        let profile = std::env::var("BCODE_SCHEMA_PROBE_PROFILE")
            .expect("explicit live auth profile required");
        let config = bcode_config::load_config().unwrap();
        let mut selection = config.resolved_model_selection();
        selection.provider_plugin_id = Some("bcode.openai-compatible".into());
        selection.model_id = Some(model.clone());
        selection.auth_profile = Some(profile);
        selection.auth_pool = None;
        let context = bcode_provider_auth::try_resolve_provider_request_context(
            bcode_provider_auth::ProviderRequestContextResolution {
                config: &config,
                selection,
            },
        )
        .unwrap();
        let mut request = test_request(vec![ModelMessage { role: MessageRole::User, content: vec![ContentBlock::Text { text: "Return a minimal valid result. Do not use tools. This is only a schema compatibility probe.".into() }] }]);
        request.model_id = model;
        request.provider_context = context;
        request.structured_output = Some(bcode_model::StructuredOutputRequest {
            name: "bcode_loop_plugin__LoopIteration".into(),
            schema,
            strict: true,
        });
        let turn = TurnState::default();
        let result = tokio::time::timeout(
            Duration::from_secs(45),
            stream_encoded_completion(&request, &turn),
        )
        .await;
        match result {
            Ok(Ok(outcome)) => println!("PROBE accepted {outcome:?}"),
            Ok(Err(error)) => panic!("PROBE rejected: {} {}", error.code, error.message),
            Err(error) => panic!("PROBE timed out: {error}"),
        }
    }

    fn attach_lineage(request: &mut ModelTurnRequest, references: &[(usize, usize)]) {
        use bcode_model::{ContextLineageEntry, RequestContextLineage};
        request.context_lineage = Some(RequestContextLineage {
            version: 1,
            request_ordinal: 19,
            omitted: 0,
            entries: references
                .iter()
                .enumerate()
                .map(
                    |(index, &(message_index, block_index))| ContextLineageEntry {
                        source_ordinal: index as u64,
                        operation_ordinal: 8,
                        mandatory: true,
                        message_index: u64::try_from(message_index).unwrap(),
                        block_index: u64::try_from(block_index).unwrap(),
                    },
                )
                .collect(),
        });
    }

    #[test]
    fn responses_receipt_tracks_wire_text_and_structured_tool_outputs() {
        use bcode_model::ContextRepresentationDisposition as D;
        let output = ModelMessage {
            role: MessageRole::Tool,
            content: vec![ContentBlock::ToolResult {
                result: bcode_model::ToolResult {
                    call_id: "call-1".into(),
                    output: "output".into(),
                    is_error: false,
                    content: Vec::new(),
                },
            }],
        };
        let mut request = test_request(vec![
            ModelMessage {
                role: MessageRole::User,
                content: vec![
                    ContentBlock::Text { text: "one".into() },
                    ContentBlock::Text { text: "two".into() },
                ],
            },
            ModelMessage {
                role: MessageRole::Assistant,
                content: vec![ContentBlock::ToolCall {
                    call: ToolCall {
                        id: "call-1".into(),
                        name: "lookup".into(),
                        arguments: serde_json::json!({}),
                    },
                }],
            },
            output.clone(),
        ]);
        attach_lineage(&mut request, &[(0, 0), (0, 1), (2, 0)]);
        let settings = test_settings(test_chatgpt_auth(), OpenAiCompatibleDialect::ResponsesApi);
        let (wire, receipt) =
            build_responses_request_with_representation(&settings, &request, "model").unwrap();
        let receipt = receipt.unwrap();
        assert!(
            receipt
                .entries
                .iter()
                .all(|entry| entry.disposition == D::Represented)
        );
        assert!(
            receipt
                .validate(request.context_lineage.as_ref().unwrap())
                .is_ok()
        );
        assert_eq!(wire["input"][0]["role"], "user");
        assert_eq!(wire["input"][0]["content"][0]["text"], "one\ntwo");
        assert_eq!(wire["input"][2]["type"], "function_call_output");
        assert_eq!(wire["input"][2]["output"], "output");
        assert!(wire.get("context_representation").is_none());
        request.messages = vec![output];
        attach_lineage(&mut request, &[(0, 0)]);
        let (wire, receipt) =
            build_responses_request_with_representation(&settings, &request, "model").unwrap();
        assert_eq!(receipt.unwrap().entries[0].disposition, D::Dropped);
        assert_eq!(wire["input"][0]["role"], "user");
    }

    #[test]
    fn responses_receipt_mixed_rich_tool_message_never_certifies_later_orphan() {
        use bcode_model::ContextRepresentationDisposition as D;
        let mut request = test_request(vec![
            ModelMessage {
                role: MessageRole::Assistant,
                content: vec![ContentBlock::ToolCall {
                    call: ToolCall {
                        id: "a".into(),
                        name: "lookup".into(),
                        arguments: serde_json::json!({}),
                    },
                }],
            },
            ModelMessage {
                role: MessageRole::Tool,
                content: vec![
                    ContentBlock::ToolResult {
                        result: bcode_model::ToolResult {
                            call_id: "a".into(),
                            output: "a-output".into(),
                            is_error: false,
                            content: vec![bcode_model::ToolResultContent::Text {
                                text: "a-rich".into(),
                            }],
                        },
                    },
                    ContentBlock::ToolResult {
                        result: bcode_model::ToolResult {
                            call_id: "b".into(),
                            output: "b-output".into(),
                            is_error: false,
                            content: Vec::new(),
                        },
                    },
                ],
            },
        ]);
        attach_lineage(&mut request, &[(1, 0), (1, 1)]);
        let settings = test_settings(test_chatgpt_auth(), OpenAiCompatibleDialect::ResponsesApi);
        let (wire, receipt) =
            build_responses_request_with_representation(&settings, &request, "model").unwrap();
        let receipt = receipt.unwrap();
        assert_eq!(receipt.entries[0].disposition, D::Unknown);
        assert_eq!(receipt.entries[1].disposition, D::Unknown);
        assert_eq!(wire["input"][1]["type"], "function_call_output");
        assert_eq!(wire["input"][1]["call_id"], "a");
        assert_eq!(wire["input"][2]["role"], "user");
        assert_eq!(wire["input"][3]["role"], "user");
        assert_eq!(
            wire["input"][3]["content"][0]["text"],
            "Text content returned by tool call a:\na-rich"
        );
        assert!(
            wire["input"]
                .as_array()
                .unwrap()
                .iter()
                .all(|item| !(item["type"] == "function_call_output" && item["call_id"] == "b"))
        );
        // Removing rich content permits exact simple slots: A is structured; B is demoted.
        if let ContentBlock::ToolResult { result } = &mut request.messages[1].content[0] {
            result.content.clear();
        }
        let (wire, receipt) =
            build_responses_request_with_representation(&settings, &request, "model").unwrap();
        let receipt = receipt.unwrap();
        assert_eq!(receipt.entries[0].disposition, D::Represented);
        assert_eq!(receipt.entries[1].disposition, D::Dropped);
        assert_eq!(wire["input"][2]["role"], "user");
    }

    #[test]
    fn responses_receipt_unknown_rich_and_skipped_continuation_sources() {
        use bcode_model::ContextRepresentationDisposition as D;
        let mut request = test_request(vec![
            text_message(MessageRole::User, "retained history"),
            text_message(MessageRole::User, "new input"),
            ModelMessage {
                role: MessageRole::User,
                content: vec![ContentBlock::ProviderExtension {
                    value: serde_json::json!({"type":"message","role":"user","content":[{"type":"input_text","text":"opaque"}]}),
                }],
            },
            ModelMessage {
                role: MessageRole::Tool,
                content: vec![ContentBlock::ToolResult {
                    result: bcode_model::ToolResult {
                        call_id: "orphan".into(),
                        output: "output".into(),
                        is_error: false,
                        content: vec![bcode_model::ToolResultContent::Text {
                            text: "rich".into(),
                        }],
                    },
                }],
            },
        ]);
        attach_lineage(&mut request, &[(0, 0), (1, 0), (2, 0), (3, 0)]);
        request.conversation_reuse.mode = bcode_model::ConversationReuseMode::Auto;
        request.conversation_reuse.previous_provider_response_id = Some("previous".into());
        request.conversation_reuse.new_messages_start_index = Some(1);
        let (items, receipt) = responses_input_with_representation(
            &request,
            true,
            OpenAiCompatibleDialect::ResponsesApi,
        );
        let receipt = receipt.unwrap();
        assert_eq!(receipt.entries[0].disposition, D::Unknown);
        assert_eq!(receipt.entries[1].disposition, D::Represented);
        assert_eq!(receipt.entries[2].disposition, D::Unknown);
        assert_eq!(receipt.entries[3].disposition, D::Unknown);
        assert!(matches!(&items[0], ResponsesInputItem::Message { role, .. } if role == "user"));
        let (_, full) = responses_input_with_representation(
            &request,
            false,
            OpenAiCompatibleDialect::ResponsesApi,
        );
        assert_eq!(full.unwrap().entries[0].disposition, D::Represented);
        let settings = test_settings(test_chatgpt_auth(), OpenAiCompatibleDialect::ResponsesApi);
        let (wire, receipt) =
            build_responses_request_with_representation(&settings, &request, "model").unwrap();
        assert_eq!(wire["previous_response_id"], "previous");
        assert_eq!(wire["input"][0]["content"][0]["text"], "new input");
        assert_eq!(receipt.unwrap().entries[0].disposition, D::Unknown);
        request
            .provider_context
            .request
            .insert("input".into(), serde_json::json!([]).into());
        assert!(build_responses_request_with_representation(&settings, &request, "model").is_err());
    }

    #[test]
    fn chat_conversion_lineage_tracks_text_tool_output_and_orphan_demotion() {
        use bcode_model::ContextRepresentationDisposition as D;
        let tool_output = ModelMessage {
            role: MessageRole::Tool,
            content: vec![ContentBlock::ToolResult {
                result: bcode_model::ToolResult {
                    call_id: "call-1".into(),
                    output: "output".into(),
                    is_error: false,
                    content: Vec::new(),
                },
            }],
        };
        let mut request = test_request(vec![
            text_message(MessageRole::User, "identical"),
            ModelMessage {
                role: MessageRole::Assistant,
                content: vec![ContentBlock::ToolCall {
                    call: ToolCall {
                        id: "call-1".into(),
                        name: "lookup".into(),
                        arguments: serde_json::json!({}),
                    },
                }],
            },
            tool_output.clone(),
        ]);
        attach_lineage(&mut request, &[(0, 0), (2, 0)]);
        let settings = test_settings(
            test_chatgpt_auth(),
            OpenAiCompatibleDialect::ChatCompletions,
        );
        let body = build_chat_completion_request(&settings, &request, "model").unwrap();
        let receipt = body.context_representation.as_ref().unwrap();
        assert_eq!(receipt.entries[0].disposition, D::Represented);
        assert_eq!(receipt.entries[1].disposition, D::Represented);
        assert!(
            receipt
                .validate(request.context_lineage.as_ref().unwrap())
                .is_ok()
        );
        assert_eq!(body.messages[2].role, "tool");
        let wire = serde_json::to_value(&body).unwrap();
        assert!(wire.get("context_representation").is_none());
        assert!(wire.get("context_lineage").is_none());
        request.messages = vec![tool_output];
        attach_lineage(&mut request, &[(0, 0)]);
        let body = build_chat_completion_request(&settings, &request, "model").unwrap();
        assert_eq!(body.messages[0].role, "user");
        assert_eq!(
            body.context_representation.unwrap().entries[0].disposition,
            D::Dropped
        );
    }

    #[test]
    fn lineage_unsupported_conversion_is_unknown_and_future_input_is_rejected() {
        use bcode_model::ContextRepresentationDisposition as D;
        let mut request = test_request(vec![ModelMessage {
            role: MessageRole::User,
            content: vec![ContentBlock::ProviderExtension {
                value: serde_json::json!({"opaque": true}),
            }],
        }]);
        attach_lineage(&mut request, &[(0, 0)]);
        let settings = test_settings(
            test_chatgpt_auth(),
            OpenAiCompatibleDialect::ChatCompletions,
        );
        let body = build_chat_completion_request(&settings, &request, "model").unwrap();
        assert!(body.messages.is_empty());
        assert_eq!(
            body.context_representation.unwrap().entries[0].disposition,
            D::Unknown
        );
        let settings = test_settings(test_chatgpt_auth(), OpenAiCompatibleDialect::ResponsesApi);
        request.messages = vec![text_message(MessageRole::User, "mandatory input")];
        let unsupported = build_chat_completion_request(&settings, &request, "model").unwrap();
        assert_eq!(
            unsupported.context_representation.unwrap().entries[0].disposition,
            D::Unknown
        );
        assert!(build_responses_request(&settings, &request, "model").is_ok());
        assert_eq!(
            unknown_context_representation(&request).unwrap().entries[0].disposition,
            D::Unknown
        );
        request.context_lineage.as_mut().unwrap().version = 2;
        let error = build_chat_completion_request(&settings, &request, "model").unwrap_err();
        assert_eq!(
            error.message,
            "Unsupported or invalid request context lineage"
        );
        assert!(build_responses_request(&settings, &request, "model").is_err());
        request.context_lineage.as_mut().unwrap().version = 1;
        request.context_lineage.as_mut().unwrap().entries[0].block_index = 99;
        assert!(build_chat_completion_request(&settings, &request, "model").is_err());
    }

    pub fn test_request(messages: Vec<ModelMessage>) -> ModelTurnRequest {
        ModelTurnRequest {
            context_lineage: None,
            session_id: "00000000-0000-0000-0000-000000000000"
                .parse()
                .expect("static nil UUID should parse"),
            turn_id: "turn".to_string(),
            model_id: "model".to_string(),
            provider_context: bcode_model::ProviderRequestContext::default(),
            system_prompt: None,
            messages,
            tools: Vec::new(),
            tool_call_policy: bcode_model::ToolCallRequestPolicy {
                parallel: Some(true),
                ..bcode_model::ToolCallRequestPolicy::default()
            },
            tool_schema_mode: None,
            structured_output: None,
            context_management: bcode_model::ContextManagementRequest::default(),
            parameters: bcode_model::ModelParameters::default(),
            prompt_cache: bcode_model::PromptCacheHints::default(),
            conversation_reuse: bcode_model::ConversationReuseHints::default(),
            metadata: BTreeMap::new(),
        }
    }

    fn test_request_with_tool(messages: Vec<ModelMessage>) -> ModelTurnRequest {
        let mut request = test_request(messages);
        request.tools = vec![bcode_model::ToolDefinition {
            name: "lookup".to_string(),
            description: "Lookup data".to_string(),
            input_schema: serde_json::json!({"type": "object"}),
        }];
        request
    }

    fn auth_candidate(profile: &str) -> ProviderAuthCandidate {
        ProviderAuthCandidate {
            profile: Some(profile.to_string()),
            ..ProviderAuthCandidate::default()
        }
    }

    #[test]
    fn explicit_account_routing_preserves_order_without_priming() {
        let mut request = test_request(Vec::new());
        let candidates = [auth_candidate("work"), auth_candidate("personal")];
        request.provider_context.auth_candidates = candidates.to_vec();
        request.provider_context.account_routing_frozen = true;
        request.provider_context.auth_pool_selection_reason = Some("explicit_account_route".into());
        let selections =
            order_candidate_selections_by(&request, &[&candidates[1]], &[&candidates[0]], |_| {
                panic!("explicit account routing must not consult priming")
            });
        assert_eq!(
            selections
                .iter()
                .map(|selection| selection.candidate.profile.as_deref())
                .collect::<Vec<_>>(),
            vec![Some("work"), Some("personal")]
        );
        request.provider_context.auth_candidates.truncate(1);
        let selections = order_candidate_selections_by(&request, &[&candidates[0]], &[], |_| false);
        assert_eq!(selections.len(), 1);
        assert_eq!(selections[0].candidate.profile.as_deref(), Some("work"));
    }

    #[test]
    fn provider_fallback_orders_priming_candidate_before_failover_primary() {
        let request = test_request(Vec::new());
        let candidates = [auth_candidate("openai"), auth_candidate("openai-2")];
        let available = candidates.iter().collect::<Vec<_>>();

        let selections = order_candidate_selections_by(&request, &available, &[], |candidate| {
            candidate.profile.as_deref() == Some("openai-2")
        });

        assert_eq!(selections.len(), 2);
        assert_eq!(selections[0].candidate.profile.as_deref(), Some("openai-2"));
        assert_eq!(selections[0].reason, CandidateSelectionReason::Priming);
        assert_eq!(selections[1].candidate.profile.as_deref(), Some("openai"));
        assert_eq!(selections[1].reason, CandidateSelectionReason::Strategy);
    }

    #[test]
    fn provider_fallback_keeps_cooldown_candidates_last() {
        let request = test_request(Vec::new());
        let available_candidates = [auth_candidate("openai"), auth_candidate("openai-2")];
        let cooldown_candidates = [auth_candidate("openai-3")];
        let available = available_candidates.iter().collect::<Vec<_>>();
        let cooldown = cooldown_candidates.iter().collect::<Vec<_>>();

        let selections =
            order_candidate_selections_by(&request, &available, &cooldown, |candidate| {
                candidate.profile.as_deref() == Some("openai-2")
            });

        let profiles = selections
            .iter()
            .map(|selection| selection.candidate.profile.as_deref())
            .collect::<Vec<_>>();
        assert_eq!(
            profiles,
            vec![Some("openai-2"), Some("openai"), Some("openai-3")]
        );
        assert_eq!(selections[2].reason, CandidateSelectionReason::Strategy);
    }

    #[test]
    fn responses_request_merges_generic_provider_options() {
        let mut request = test_request(vec![text_message(MessageRole::User, "hello")]);
        request
            .provider_context
            .set_extension(&OpenAiResponsesRequestOptions {
                service_tier: Some(OpenAiServiceTier::Priority),
                ..OpenAiResponsesRequestOptions::default()
            })
            .expect("typed extension should encode");
        request.provider_context.request.insert(
            "custom_boolean".to_string(),
            bcode_model::ProviderRequestValue::from(serde_json::json!(true)),
        );
        let settings = test_settings(test_chatgpt_auth(), OpenAiCompatibleDialect::ChatGptCodex);

        let body =
            build_responses_request(&settings, &request, "gpt-5.5").expect("request should build");

        assert_eq!(
            body.get("model").and_then(serde_json::Value::as_str),
            Some("gpt-5.5")
        );
        assert_eq!(
            body.get("service_tier").and_then(serde_json::Value::as_str),
            Some("priority")
        );
        assert_eq!(
            body.get("custom_boolean")
                .and_then(serde_json::Value::as_bool),
            Some(true)
        );
    }

    #[test]
    fn responses_request_projects_provider_managed_compaction_threshold() {
        let mut request = test_request(vec![text_message(MessageRole::User, "hello")]);
        request.context_management.compact_threshold = Some(80_000);
        let settings = test_settings(test_api_key_auth(), OpenAiCompatibleDialect::ResponsesApi);

        let body =
            build_responses_request(&settings, &request, "gpt-5").expect("request should build");

        assert_eq!(
            body.pointer("/context_management/0/type")
                .and_then(serde_json::Value::as_str),
            Some("compaction")
        );
        assert_eq!(
            body.pointer("/context_management/0/compact_threshold")
                .and_then(serde_json::Value::as_u64),
            Some(80_000)
        );
    }

    #[test]
    fn responses_request_omits_managed_compaction_without_capability() {
        let mut request = test_request(vec![text_message(MessageRole::User, "hello")]);
        request.context_management.compact_threshold = Some(80_000);
        let mut settings =
            test_settings(test_api_key_auth(), OpenAiCompatibleDialect::ResponsesApi);
        settings.base_url = "https://custom.example/v1".to_string();

        let body = build_responses_request(&settings, &request, "gpt-5").expect("request");
        assert!(body.get("context_management").is_none());
    }

    #[test]
    fn responses_request_projects_opted_in_custom_managed_compaction() {
        let mut request = test_request(vec![text_message(MessageRole::User, "hello")]);
        request.context_management.compact_threshold = Some(80_000);
        request
            .provider_context
            .settings
            .insert("native_context_compaction".to_string(), "true".to_string());
        let mut settings =
            test_settings(test_api_key_auth(), OpenAiCompatibleDialect::ResponsesApi);
        settings.base_url = "https://custom.example/v1".to_string();

        let body = build_responses_request(&settings, &request, "gpt-5").expect("request");
        assert_eq!(
            body.pointer("/context_management/0/compact_threshold")
                .and_then(serde_json::Value::as_u64),
            Some(80_000)
        );
    }

    #[test]
    fn responses_cache_routing_options_preserve_input_and_default_compatibility() {
        let mut request = test_request(vec![text_message(MessageRole::User, "hello")]);
        let settings = test_settings(test_api_key_auth(), OpenAiCompatibleDialect::ResponsesApi);
        let baseline = build_responses_request(&settings, &request, "gpt-6-astra").unwrap();
        assert!(baseline.get("prompt_cache_key").is_none());
        assert!(baseline.get("prompt_cache_options").is_none());
        request.provider_context.request = BTreeMap::from([
            (
                "prompt_cache_key".into(),
                bcode_model::ProviderRequestValue::from(serde_json::json!("stable-session")),
            ),
            (
                "prompt_cache_options".into(),
                bcode_model::ProviderRequestValue::from(
                    serde_json::json!({"mode":"implicit", "ttl":"30m"}),
                ),
            ),
        ]);
        let configured = build_responses_request(&settings, &request, "gpt-6-astra").unwrap();
        assert_eq!(configured["prompt_cache_key"], "stable-session");
        assert_eq!(
            configured["prompt_cache_options"],
            serde_json::json!({"mode":"implicit", "ttl":"30m"})
        );
        assert_eq!(configured["input"], baseline["input"]);
        assert_eq!(configured["instructions"], baseline["instructions"]);
        assert_eq!(configured["tools"], baseline["tools"]);
    }

    #[test]
    fn responses_request_rejects_reserved_provider_options() {
        let mut request = test_request(vec![text_message(MessageRole::User, "hello")]);
        let settings = test_settings(test_chatgpt_auth(), OpenAiCompatibleDialect::ChatGptCodex);
        for key in ["model", "service_tier"] {
            request.provider_context.request = BTreeMap::from([(
                key.to_string(),
                bcode_model::ProviderRequestValue::from(serde_json::json!("override")),
            )]);
            let error = build_responses_request(&settings, &request, "gpt-5.5")
                .expect_err("reserved field should be rejected");
            assert_eq!(error.code, "reserved_provider_request_option");
            assert_eq!(error.category, ProviderErrorCategory::InvalidRequest);
        }
    }

    fn text_message(role: MessageRole, text: &str) -> ModelMessage {
        ModelMessage {
            role,
            content: vec![ContentBlock::Text {
                text: text.to_string(),
            }],
        }
    }

    #[test]
    fn append_missing_model_items_merges_configured_models() {
        let mut models = vec![model_item("gpt-5", 100)];
        append_missing_model_items(
            &mut models,
            &["gpt-5".to_string(), "gpt-5.3-codex-spark".to_string()],
        );

        assert_eq!(models.len(), 2);
        assert!(models.iter().any(|model| model.id == "gpt-5.3-codex-spark"));
    }

    #[test]
    fn configured_default_model_does_not_make_model_list_explicit() {
        let mut context = ProviderRequestContext::default();
        context
            .env
            .insert("OPENAI_MODEL".to_string(), "gpt-5".to_string());
        context.env.insert(
            "OPENAI_EXTRA_MODELS".to_string(),
            "gpt-5.3-codex-spark".to_string(),
        );

        let settings = settings_for_context(&context);

        assert!(!settings.model_ids_are_explicit);
        assert_eq!(settings.default_model.as_deref(), Some("gpt-5"));
        assert!(
            settings
                .model_ids
                .contains(&"gpt-5.3-codex-spark".to_string())
        );
    }

    #[test]
    fn responses_request_includes_reasoning_summary_when_requested() {
        let mut request = test_request(vec![text_message(MessageRole::User, "hello")]);
        request.parameters.reasoning_summary = Some("auto".to_owned());
        let settings = test_settings(test_chatgpt_auth(), OpenAiCompatibleDialect::ResponsesApi);

        let body =
            build_responses_request(&settings, &request, "gpt-5").expect("request should build");

        assert_eq!(
            body.get("reasoning")
                .and_then(|reasoning| reasoning.get("summary"))
                .and_then(serde_json::Value::as_str),
            Some("auto")
        );
        assert_eq!(
            body.get("include")
                .and_then(serde_json::Value::as_array)
                .and_then(|include| include.first())
                .and_then(serde_json::Value::as_str),
            Some("reasoning.summary")
        );
    }

    #[test]
    fn chatgpt_codex_request_does_not_include_unsupported_reasoning_summary() {
        let mut request = test_request(vec![text_message(MessageRole::User, "hello")]);
        request.parameters.reasoning_summary = Some("auto".to_owned());
        let settings = test_settings(test_chatgpt_auth(), OpenAiCompatibleDialect::ChatGptCodex);

        let body =
            build_responses_request(&settings, &request, "gpt-5.5").expect("request should build");

        let include = body
            .get("include")
            .and_then(serde_json::Value::as_array)
            .expect("include should be an array");
        assert!(
            include
                .iter()
                .any(|value| value == "reasoning.encrypted_content")
        );
        assert!(!include.iter().any(|value| value == "reasoning.summary"));
    }

    fn requested_summary(body: &serde_json::Value) -> Option<&str> {
        body.get("reasoning")
            .and_then(|reasoning| reasoning.get("summary"))
            .and_then(serde_json::Value::as_str)
    }

    #[test]
    fn chatgpt_codex_request_defaults_reasoning_summary_when_unset() {
        let request = test_request(vec![text_message(MessageRole::User, "hello")]);
        let settings = test_settings(test_chatgpt_auth(), OpenAiCompatibleDialect::ChatGptCodex);

        let body = build_responses_request(&settings, &request, "gpt-6.1-sol")
            .expect("request should build");

        assert_eq!(requested_summary(&body), Some("auto"));
    }

    #[test]
    fn chatgpt_codex_request_keeps_selected_reasoning_summary() {
        let mut request = test_request(vec![text_message(MessageRole::User, "hello")]);
        request.parameters.reasoning_summary = Some("detailed".to_owned());
        let settings = test_settings(test_chatgpt_auth(), OpenAiCompatibleDialect::ChatGptCodex);

        let body = build_responses_request(&settings, &request, "gpt-6.1-sol")
            .expect("request should build");

        assert_eq!(requested_summary(&body), Some("detailed"));
    }

    #[test]
    fn responses_request_omits_reasoning_summary_when_unset() {
        let request = test_request(vec![text_message(MessageRole::User, "hello")]);
        let settings = test_settings(test_chatgpt_auth(), OpenAiCompatibleDialect::ResponsesApi);

        let body =
            build_responses_request(&settings, &request, "gpt-5").expect("request should build");

        assert_eq!(requested_summary(&body), None);
    }

    #[test]
    fn catalog_hints_identify_chatgpt_codex_for_explicit_models() {
        let mut settings =
            test_settings(test_chatgpt_auth(), OpenAiCompatibleDialect::ChatGptCodex);
        settings.model_ids_are_explicit = true;

        let ModelCatalogPolicy::EnrichOnly {
            target: Some(target),
            ..
        } = catalog_hints(&settings).policy
        else {
            panic!("expected target-aware explicit enrichment");
        };
        assert_eq!(target.auth_mode, "chatgpt_subscription");
        assert_eq!(target.api_surface, "chatgpt_codex");
    }

    #[test]
    fn catalog_hints_distinguish_public_responses_api() {
        let mut settings =
            test_settings(test_api_key_auth(), OpenAiCompatibleDialect::ResponsesApi);
        settings.model_ids_are_explicit = false;

        let ModelCatalogPolicy::ExpandSupported { target, .. } = catalog_hints(&settings).policy
        else {
            panic!("expected target-aware expansion");
        };
        assert_eq!(target.auth_mode, "api_key");
        assert_eq!(target.api_surface, "responses_api");
    }

    #[test]
    fn catalog_hints_describe_the_mapped_provider() {
        let mut settings = test_settings(
            test_api_key_auth(),
            OpenAiCompatibleDialect::ChatCompletions,
        );
        settings.catalog_provider_id = Some("openrouter".to_owned());
        for explicit in [false, true] {
            settings.model_ids_are_explicit = explicit;
            let (ModelCatalogPolicy::ExpandSupported {
                provider_id,
                target,
                ..
            }
            | ModelCatalogPolicy::EnrichOnly {
                provider_id,
                target: Some(target),
                ..
            }) = catalog_hints(&settings).policy
            else {
                panic!("expected a target");
            };
            assert_eq!(provider_id, "openrouter");
            assert_eq!(target.provider, "openrouter");
            assert_eq!(target.auth_mode, "api_key");
            assert_eq!(target.api_surface, "chat_completions");
        }
    }

    #[test]
    fn explicit_model_list_still_overrides_discovery() {
        let mut context = ProviderRequestContext::default();
        context
            .env
            .insert("OPENAI_MODELS".to_string(), "model-a,model-b".to_string());

        let settings = settings_for_context(&context);

        assert!(settings.model_ids_are_explicit);
        assert_eq!(settings.model_ids, ["model-a", "model-b"]);
    }

    #[test]
    fn discovered_model_infos_prefers_newest_flagship() {
        let model_infos = model_infos_from_items(
            vec![
                model_item("gpt-4.1", 100),
                model_item("gpt-5", 90),
                model_item("gpt-4.1-mini", 300),
                model_item("text-embedding-3-large", 400),
            ],
            None,
        );

        assert_eq!(
            select_default_model_info(&model_infos).map(|model| model.model_id.as_str()),
            Some("gpt-5")
        );
    }

    #[test]
    fn discovered_model_infos_prefers_flagship_over_newer_mini() {
        let model_infos = model_infos_from_items(
            vec![model_item("gpt-5-mini", 300), model_item("gpt-4.1", 100)],
            None,
        );

        assert_eq!(
            select_default_model_info(&model_infos).map(|model| model.model_id.as_str()),
            Some("gpt-4.1")
        );
    }

    #[test]
    fn model_cache_capabilities_are_dialect_specific() {
        let chat = openai_model_cache_info(OpenAiCompatibleDialect::ChatCompletions);
        assert!(
            !chat
                .capabilities
                .contains(&bcode_model::ModelCacheCapability::PreviousResponseId)
        );
        assert!(
            !chat
                .capabilities
                .contains(&bcode_model::ModelCacheCapability::ProviderState)
        );

        let codex = openai_model_cache_info(OpenAiCompatibleDialect::ChatGptCodex);
        assert!(
            !codex
                .capabilities
                .contains(&bcode_model::ModelCacheCapability::PreviousResponseId)
        );
        assert!(
            codex
                .capabilities
                .contains(&bcode_model::ModelCacheCapability::ProviderState)
        );

        let responses = openai_model_cache_info(OpenAiCompatibleDialect::ResponsesApi);
        assert!(
            responses
                .capabilities
                .contains(&bcode_model::ModelCacheCapability::PreviousResponseId)
        );
        assert!(
            !responses
                .capabilities
                .contains(&bcode_model::ModelCacheCapability::ProviderState)
        );
    }

    #[test]
    fn provider_static_metadata_applies_dialect_cache_capabilities() {
        let model = model_infos_from_ids(&["model".to_string()], Some("model"))
            .into_iter()
            .next()
            .expect("model info");
        let chat = apply_provider_static_metadata(
            &test_settings(
                test_api_key_auth(),
                OpenAiCompatibleDialect::ChatCompletions,
            ),
            vec![model.clone()],
        );
        let responses = apply_provider_static_metadata(
            &test_settings(test_api_key_auth(), OpenAiCompatibleDialect::ResponsesApi),
            vec![model],
        );

        assert!(
            !chat[0]
                .cache
                .capabilities
                .contains(&bcode_model::ModelCacheCapability::PreviousResponseId)
        );
        assert!(
            responses[0]
                .cache
                .capabilities
                .contains(&bcode_model::ModelCacheCapability::PreviousResponseId)
        );
    }

    #[test]
    fn model_infos_mark_default_and_tool_capability() {
        let model_infos = model_infos_from_ids(
            &["default-model".to_string(), "other-model".to_string()],
            Some("default-model"),
        );

        assert!(model_infos[0].is_default);
        assert!(!model_infos[1].is_default);
        assert!(
            model_infos[0]
                .capabilities
                .contains(&ModelCapability::ToolCalls)
        );
    }

    #[test]
    fn model_infos_are_raw_provider_candidates() {
        let model_infos = model_infos_from_ids(&["gpt-4.1-mini".to_string()], None);

        assert_eq!(model_infos[0].context_window, None);
        assert_eq!(model_infos[0].max_output_tokens, None);
    }

    #[test]
    fn unknown_model_infos_are_raw_provider_candidates() {
        let model_infos = model_infos_from_ids(&["custom-proxy-model".to_string()], None);

        assert_eq!(model_infos[0].context_window, None);
        assert_eq!(model_infos[0].max_output_tokens, None);
    }

    #[test]
    fn models_response_body_decodes_openai_models_payload() {
        let body = serde_json::from_str::<ModelsResponseBody>(
            r#"{"data":[{"id":"model-a"},{"id":"model-b"}]}"#,
        )
        .expect("models response body");

        assert_eq!(body.data.len(), 2);
        assert_eq!(body.data[0].id, "model-a");
    }

    #[test]
    fn chat_completion_usage_maps_to_provider_neutral_usage() {
        let usage = serde_json::from_str::<OpenAiUsage>(
            r#"{
                "prompt_tokens": 10,
                "completion_tokens": 5,
                "total_tokens": 15,
                "prompt_tokens_details": { "cached_tokens": 3, "audio_tokens": 2 },
                "completion_tokens_details": { "reasoning_tokens": 2, "audio_tokens": 1 }
            }"#,
        )
        .expect("usage should decode");

        let usage = token_usage_from_openai_usage(usage, OpenAiCompatibleDialect::ChatCompletions);

        assert_eq!(usage.input_tokens, Some(10));
        assert_eq!(usage.output_tokens, Some(5));
        assert_eq!(usage.total_tokens, Some(15));
        assert_eq!(usage.cached_input_tokens, Some(3));
        assert_eq!(usage.pricing_context.request_input_tokens, Some(10));
        assert!(usage.details.iter().any(|detail| {
            detail.modality == bcode_model::ModelTokenModality::Audio
                && detail.bucket == bcode_model::ModelPricingBucket::Input
                && detail.tokens == 2
        }));
        assert!(usage.details.iter().any(|detail| {
            detail.modality == bcode_model::ModelTokenModality::Audio
                && detail.bucket == bcode_model::ModelPricingBucket::Output
                && detail.tokens == 1
        }));
        assert_eq!(usage.reasoning_tokens, Some(2));
    }

    #[test]
    fn response_usage_uses_reported_tier_and_does_not_guess_cached_audio() {
        let event = serde_json::json!({"response": {
            "service_tier":"flex", "usage":{"input_tokens":100,"output_tokens":10,
                "input_tokens_details":{"cached_tokens":30,"audio_tokens":20}}
        }});
        let usage = token_usage_from_responses_event(&event, OpenAiCompatibleDialect::ResponsesApi)
            .unwrap();
        assert_eq!(usage.pricing_context.service_tier.as_deref(), Some("flex"));
        let pricing: bcode_model::ModelPricingInfo = serde_json::from_value(serde_json::json!({
            "currency":"USD","unit":"per_million_tokens","source":"user_override",
            "input":{"micros":1_000_000},"cached_input":{"micros":100_000},"output":{"micros":1_000_000}
        }))
        .unwrap();
        assert!(pricing.estimate_cost(&usage).is_none());
    }

    /// Credential-free original-usage normalization is an optional provider operation.
    /// The encoding of normalized usage is deliberately separate from private capture.
    #[test]
    fn normalizer_service_needs_no_provider_configuration() {
        let original = bcode_session_models::OriginalUsage { provider_id:PROVIDER_ID.into(),api_shape:"responses".into(),complete:true,
            reports:vec![bcode_session_models::OriginalUsageReport {source:"response.completed".into(),usage_json:r#"{"input_tokens":100,"output_tokens":10,"input_tokens_details":{"cached_tokens":0,"cache_write_tokens":100}}"#.into(),confirmed:BTreeMap::new()}],..Default::default() };
        let normalized = bcode_model_provider_runtime::normalize_usage_service(
            PROVIDER_ID,
            usage_decoders(),
            &original,
        )
        .unwrap();
        assert_eq!(normalized.cache_write_input_tokens, Some(100));
    }

    #[test]
    fn oversized_billing_evidence_does_not_disable_accounting_or_context() {
        let turn = TurnState::default();
        let name_map = BTreeMap::new();
        let processor = test_responses_stream_processor(&turn, &name_map);
        let frame = format!(
            r#"data: {{"type":"response.completed","response":{{"usage":{{"input_tokens":100942,"output_tokens":200,"input_tokens_details":{{"cached_tokens":90000,"cache_write_tokens":0}},"unknown":"{}"}}}}}}"#,
            "x".repeat(bcode_session_models::MAX_ORIGINAL_USAGE_BYTES + 1)
        );
        let _ = process_responses_stream_line(
            &frame,
            &processor,
            &mut BTreeMap::new(),
            &mut BTreeMap::new(),
            &mut false,
        );
        let events = turn.drain();
        assert!(events.iter().any(|event| matches!(event, ProviderTurnEvent::Usage { usage } if usage.input_tokens == Some(100_942) && usage.output_tokens == Some(200))));
        assert!(
            events
                .iter()
                .any(|event| matches!(event, ProviderTurnEvent::ExactRequestInputTokens { .. }))
        );
        assert!(events.iter().any(|event| matches!(event, ProviderTurnEvent::OriginalUsage { original } if original.reports.is_empty() && original.capture_issue == Some(bcode_session_models::UsageCaptureIssue::LimitExceeded))));
    }

    #[test]
    fn source_report_survives_typed_decode_failure() {
        let turn = TurnState::default();
        let name_map = BTreeMap::new();
        let processor = test_responses_stream_processor(&turn, &name_map);
        let _ = process_responses_stream_line(
            r#"data: {"type":"response.completed","response":{"usage":{"input_tokens":4294967296,"output_tokens":1,"input_tokens_details":{"cache_write_tokens":4294967296}}}}"#,
            &processor,
            &mut BTreeMap::new(),
            &mut BTreeMap::new(),
            &mut false,
        );
        assert!(turn.drain().iter().any(|event| matches!(event,ProviderTurnEvent::OriginalUsage {original} if original.reports[0].usage_json.contains("4294967296"))));
    }

    #[test]
    fn original_usage_is_offline_normalizable_and_debug_safe() {
        let mut recorder = bcode_model_provider_runtime::UsageRecorder::new(
            PROVIDER_ID,
            &bcode_openai_responses::ResponsesUsageDialect::OpenAi,
            BTreeMap::new(),
            true,
        );
        recorder.observe_json(r#"{"type":"response.completed","response":{"service_tier":"flex","usage":{"input_tokens":100,"output_tokens":10,"input_tokens_details":{"cached_tokens":10,"cache_write_tokens":80},"future_counter":123456789012345678901234567890},"output":[{"text":"not billing"}]}}"#);
        let mut captured = None;
        recorder.finish(true, |event| {
            if let ProviderTurnEvent::OriginalUsage { original } = event {
                captured = Some(original);
            }
        });
        let mut original = captured.unwrap();
        let usage = normalize_original_usage(&original).unwrap();
        assert_eq!(usage.cache_write_input_tokens, Some(80));
        assert_eq!(usage.uncached_input_tokens(), Some(10));
        assert_eq!(usage.pricing_context.service_tier.as_deref(), Some("flex"));
        let debug = format!(
            "{:?}",
            ProviderTurnEvent::OriginalUsage {
                original: original.clone()
            }
        );
        assert!(!debug.contains("future_counter"));
        assert!(
            !serde_json::to_string(&original)
                .unwrap()
                .contains("not billing")
        );
        original.provider_id = "foreign".into();
        assert!(normalize_original_usage(&original).is_err());
    }

    #[test]
    fn usage_preserves_cache_write_subsets_across_openai_surfaces() {
        for dialect in [
            OpenAiCompatibleDialect::ChatCompletions,
            OpenAiCompatibleDialect::ResponsesApi,
            OpenAiCompatibleDialect::ChatGptCodex,
        ] {
            for details_key in ["prompt_tokens_details", "input_tokens_details"] {
                for write_key in ["cache_write_tokens", "cache_creation_tokens"] {
                    for written in [None, Some(0), Some(30)] {
                        let mut details = serde_json::json!({"cached_tokens": 50});
                        if let Some(written) = written {
                            details[write_key] = serde_json::json!(written);
                        }
                        let payload = serde_json::json!({"input_tokens": 100, "output_tokens": 10, "total_tokens": 110, (details_key): details});
                        let usage = token_usage_from_openai_usage(
                            serde_json::from_value(payload).unwrap(),
                            dialect,
                        );
                        assert_eq!(usage.cache_write_input_tokens, written);
                        assert_eq!(usage.input_tokens, Some(100));
                        assert_eq!(usage.metered_total_tokens(), Some(110));
                        assert_eq!(
                            usage.uncached_input_tokens(),
                            Some(50 - written.unwrap_or_default())
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn missing_or_invalid_cache_write_counts_are_not_invented() {
        for value in [
            serde_json::Value::Null,
            serde_json::json!(-1),
            serde_json::json!(u64::from(u32::MAX) + 1),
            serde_json::json!("100"),
        ] {
            let payload = serde_json::json!({"input_tokens":100,"output_tokens":1,
                "input_tokens_details":{"cached_tokens":0,"cache_write_tokens":value}});
            let decoded = serde_json::from_value::<OpenAiUsage>(payload);
            if value.is_null() {
                assert_eq!(
                    token_usage_from_openai_usage(
                        decoded.unwrap(),
                        OpenAiCompatibleDialect::ResponsesApi
                    )
                    .cache_write_input_tokens,
                    None
                );
            } else {
                assert!(
                    decoded.is_err(),
                    "malformed cache writes must not price as zero"
                );
            }
        }
    }

    #[test]
    fn cache_writes_survive_response_stream_and_incomplete_outcomes() {
        for terminal in [
            "response.completed",
            "response.incomplete",
            "response.failed",
        ] {
            let turn = TurnState::default();
            let name_map = BTreeMap::new();
            let processor = test_responses_stream_processor(&turn, &name_map);
            let event = serde_json::json!({"type":terminal,"response":{
                "usage":{"input_tokens":11331,"output_tokens":13,"total_tokens":11344,
                    "input_tokens_details":{"cached_tokens":0,"cache_write_tokens":11331}}
            }});
            let _outcome = process_responses_stream_line(
                &format!("data: {event}"),
                &processor,
                &mut BTreeMap::new(),
                &mut BTreeMap::new(),
                &mut false,
            );
            let events = turn.drain();
            let usage = events
                .iter()
                .find_map(|event| match event {
                    ProviderTurnEvent::Usage { usage } => Some(usage),
                    _ => None,
                })
                .expect("terminal usage");
            assert_eq!(usage.cache_write_input_tokens, Some(11_331));
            assert_eq!(usage.input_tokens, Some(11_331));
            assert_eq!(usage.uncached_input_tokens(), Some(0));
        }
    }

    #[test]
    fn modality_details_do_not_charge_cache_writes_as_ordinary_input() {
        let usage = token_usage_from_openai_usage(serde_json::from_value(serde_json::json!({
            "input_tokens":100,"output_tokens":10,"input_tokens_details":{"cached_tokens":50,"cache_write_tokens":30},
            "output_tokens_details":{"audio_tokens":4}
        })).unwrap(), OpenAiCompatibleDialect::ResponsesApi);
        let bucket = |bucket| {
            usage
                .details
                .iter()
                .filter(|detail| detail.bucket == bucket)
                .map(|detail| detail.tokens)
                .sum::<u32>()
        };
        assert_eq!(bucket(bcode_model::ModelPricingBucket::Input), 20);
        assert_eq!(bucket(bcode_model::ModelPricingBucket::CacheReadInput), 50);
        assert_eq!(bucket(bcode_model::ModelPricingBucket::CacheWriteInput), 30);
        assert_eq!(bucket(bcode_model::ModelPricingBucket::Output), 10);
        let ambiguous = token_usage_from_openai_usage(serde_json::from_value(serde_json::json!({
            "input_tokens":100,"output_tokens":10,"input_tokens_details":{"cached_tokens":0,"cache_write_tokens":30,"audio_tokens":40}
        })).unwrap(), OpenAiCompatibleDialect::ResponsesApi);
        assert!(
            !ambiguous
                .details
                .iter()
                .any(|detail| detail.bucket == bcode_model::ModelPricingBucket::CacheWriteInput),
            "do not invent cache-write modality"
        );
    }

    #[test]
    fn responses_completed_usage_maps_to_provider_neutral_usage() {
        let event = serde_json::json!({
            "type": "response.completed",
            "response": {
                "usage": {
                    "input_tokens": 20,
                    "output_tokens": 7,
                    "total_tokens": 27,
                    "input_tokens_details": { "cached_tokens": 4 },
                    "output_tokens_details": { "reasoning_tokens": 6 }
                }
            }
        });

        let usage = token_usage_from_responses_event(&event, OpenAiCompatibleDialect::ChatGptCodex)
            .expect("usage should parse");

        assert_eq!(usage.input_tokens, Some(20));
        assert_eq!(usage.output_tokens, Some(7));
        assert_eq!(usage.total_tokens, Some(27));
        assert_eq!(usage.cached_input_tokens, Some(4));
        assert_eq!(usage.pricing_context.request_input_tokens, Some(20));
        assert_eq!(usage.reasoning_tokens, Some(6));
    }

    #[test]
    fn codex_tool_continuation_preserves_full_instruction_prefix() {
        let settings = test_settings(test_chatgpt_auth(), OpenAiCompatibleDialect::ChatGptCodex);
        let mut request = test_request(vec![
            text_message(MessageRole::User, "inspect the repository"),
            text_message(MessageRole::System, "Current turn repository context"),
        ]);
        let first = build_responses_request(&settings, &request, "model").unwrap();
        request.messages.extend([
            ModelMessage {
                role: MessageRole::Assistant,
                content: vec![ContentBlock::ToolCall {
                    call: bcode_model::ToolCall {
                        id: "prefix-call".into(),
                        name: "lookup".into(),
                        arguments: serde_json::json!({}),
                    },
                }],
            },
            ModelMessage {
                role: MessageRole::Tool,
                content: vec![ContentBlock::ToolResult {
                    result: bcode_model::ToolResult {
                        call_id: "prefix-call".into(),
                        output: "repository contents".into(),
                        content: Vec::new(),
                        is_error: false,
                    },
                }],
            },
        ]);
        let next = build_responses_request(&settings, &request, "model").unwrap();
        let prefix = first["input"].as_array().unwrap();
        let input = next["input"].as_array().unwrap();
        assert_eq!(&input[..prefix.len()], prefix);
        assert_eq!(input[1]["role"], "developer");
        assert_eq!(input[2]["type"], "function_call");
        assert_eq!(input[3]["type"], "function_call_output");
        assert_eq!(input[2]["call_id"], input[3]["call_id"]);
        assert_eq!(first["instructions"], next["instructions"]);
    }

    #[test]
    fn codex_growing_history_keeps_prior_items_without_accumulating_context() {
        let settings = test_settings(test_chatgpt_auth(), OpenAiCompatibleDialect::ChatGptCodex);
        let mut request = test_request(vec![text_message(MessageRole::User, "start")]);
        request.system_prompt = Some("stable application instructions".into());
        let mut previous_history = Vec::new();
        for round in 0..12 {
            let context = format!("Current round facts: {round}");
            request
                .messages
                .push(text_message(MessageRole::System, &context));
            let encoded = build_responses_request(&settings, &request, "model").unwrap();
            let input = encoded["input"].as_array().unwrap();
            assert_eq!(
                &input[..previous_history.len()],
                previous_history.as_slice()
            );
            assert_eq!(
                input
                    .iter()
                    .filter(|item| item["role"] == "developer")
                    .count(),
                1
            );
            assert!(input.last().unwrap().to_string().contains(&context));
            assert_eq!(encoded["instructions"], "stable application instructions");
            previous_history = input[..input.len() - 1].to_vec();
            request.messages.pop();
            request
                .messages
                .push(text_message(MessageRole::Assistant, "done"));
            request
                .messages
                .push(text_message(MessageRole::User, "continue"));
        }
    }

    #[test]
    fn codex_preserves_system_only_instructions_without_top_level_prompt() {
        let settings = test_settings(test_chatgpt_auth(), OpenAiCompatibleDialect::ChatGptCodex);
        let request = test_request(vec![
            text_message(MessageRole::User, "hello"),
            text_message(MessageRole::System, "Do not modify files"),
        ]);
        let encoded = build_responses_request(&settings, &request, "model").unwrap();
        let input = encoded["input"].as_array().unwrap();
        assert_eq!(input.len(), 2);
        assert_eq!(input[0]["role"], "user");
        assert_eq!(input[1]["role"], "developer");
        assert!(input[1].to_string().contains("Do not modify files"));
        assert!(
            encoded
                .get("instructions")
                .is_none_or(serde_json::Value::is_null)
        );
    }

    #[test]
    fn codex_instruction_tail_preserves_tool_pairs_and_current_facts() {
        let settings = test_settings(test_chatgpt_auth(), OpenAiCompatibleDialect::ChatGptCodex);
        let mut request = test_request_with_tool(vec![
            text_message(MessageRole::User, "Read the file"),
            ModelMessage {
                role: MessageRole::Assistant,
                content: vec![ContentBlock::ToolCall {
                    call: ToolCall {
                        id: "call-1".into(),
                        name: "lookup".into(),
                        arguments: serde_json::json!({}),
                    },
                }],
            },
            ModelMessage {
                role: MessageRole::Tool,
                content: vec![ContentBlock::ToolResult {
                    result: bcode_model::ToolResult {
                        call_id: "call-1".into(),
                        output: "file contents".into(),
                        content: Vec::new(),
                        is_error: false,
                    },
                }],
            },
            text_message(MessageRole::System, "Current repository status: modified"),
        ]);
        request.system_prompt = Some("Application instructions".into());
        request.conversation_reuse.provider_state = Some(serde_json::json!({
            "reasoning_items": [{"id":"rs_1", "summary":[], "encrypted_content":"opaque-test-state"}]
        }));
        let encoded = build_responses_request(&settings, &request, "model").unwrap();
        let input = encoded["input"].as_array().unwrap();
        assert_eq!(input[1]["type"], "reasoning");
        assert_eq!(input[2]["type"], "function_call");
        assert_eq!(input[3]["type"], "function_call_output");
        assert_eq!(input[2]["call_id"], input[3]["call_id"]);
        assert_eq!(input.last().unwrap()["role"], "developer");
        assert!(
            input
                .last()
                .unwrap()
                .to_string()
                .contains("Current repository status: modified")
        );
    }

    #[test]
    fn codex_dynamic_context_preserves_instructions_and_history_prefix() {
        let settings = test_settings(test_chatgpt_auth(), OpenAiCompatibleDialect::ChatGptCodex);
        let history = "Stable conversation content. ".repeat(4_096);
        let mut request = test_request(vec![
            text_message(MessageRole::User, &history),
            text_message(MessageRole::Assistant, "Previous answer"),
            text_message(MessageRole::User, "Continue"),
            text_message(
                MessageRole::System,
                "Current date: 2026-09-24T10:00:00\nGit status: clean",
            ),
        ]);
        request.system_prompt = Some("Stable application instructions".into());
        let before = build_responses_request(&settings, &request, "model").unwrap();
        request.messages[3] = text_message(
            MessageRole::System,
            "Current date: 2026-09-24T10:01:00\nGit status: modified src/lib.rs",
        );
        let after = build_responses_request(&settings, &request, "model").unwrap();

        // Fresh request-only facts follow the unchanged canonical history.
        let before_input = before["input"].as_array().unwrap();
        let after_input = after["input"].as_array().unwrap();
        assert_eq!(&before_input[..3], &after_input[..3]);
        assert_eq!(before["prompt_cache_key"], after["prompt_cache_key"]);
        assert!(before["prompt_cache_key"].is_string());
        assert_eq!(before["instructions"], after["instructions"]);
        assert_eq!(after_input[3]["role"], "developer");
        let context = after_input[3].to_string();
        assert!(context.contains("modified src/lib.rs"));
        assert!(context.contains("10:01:00"));
        assert_eq!(before_input.len(), 4);
    }

    #[test]
    fn responses_top_level_strategy_omits_system_messages_and_uses_instructions() {
        let request = ModelTurnRequest {
            context_lineage: None,
            session_id: "00000000-0000-0000-0000-000000000000"
                .parse()
                .expect("static nil UUID should parse"),
            turn_id: "turn".to_string(),
            model_id: "model".to_string(),
            provider_context: bcode_model::ProviderRequestContext::default(),
            system_prompt: Some("top-level".to_string()),
            messages: vec![
                ModelMessage {
                    role: MessageRole::System,
                    content: vec![ContentBlock::Text {
                        text: "dynamic system".to_string(),
                    }],
                },
                ModelMessage {
                    role: MessageRole::User,
                    content: vec![ContentBlock::Text {
                        text: "hello".to_string(),
                    }],
                },
            ],
            tools: Vec::new(),
            tool_call_policy: bcode_model::ToolCallRequestPolicy::default(),
            tool_schema_mode: None,
            structured_output: None,
            context_management: bcode_model::ContextManagementRequest::default(),
            parameters: bcode_model::ModelParameters::default(),
            prompt_cache: bcode_model::PromptCacheHints::default(),
            conversation_reuse: bcode_model::ConversationReuseHints::default(),
            metadata: BTreeMap::new(),
        };

        let projection = responses_projection(
            &request,
            ResponsesInstructionStrategy::TopLevelInstructions,
            false,
            OpenAiCompatibleDialect::ChatGptCodex,
        );
        let instructions = projection.instructions.expect("instructions should exist");
        let encoded_items =
            serde_json::to_value(&projection.input).expect("input should serialize");

        assert!(instructions.contains("top-level"));
        assert!(!instructions.contains("dynamic system"));
        assert_eq!(projection.input.len(), 2);
        assert!(encoded_items.to_string().contains("dynamic system"));
        assert!(!encoded_items.to_string().contains(r#""role":"system""#));
    }

    #[test]
    fn final_responses_request_has_required_instructions_without_system_input() {
        let request = ModelTurnRequest {
            context_lineage: None,
            session_id: "00000000-0000-0000-0000-000000000000"
                .parse()
                .expect("static nil UUID should parse"),
            turn_id: "turn".to_string(),
            model_id: "model".to_string(),
            provider_context: bcode_model::ProviderRequestContext::default(),
            system_prompt: Some("top-level".to_string()),
            messages: vec![
                ModelMessage {
                    role: MessageRole::System,
                    content: vec![ContentBlock::Text {
                        text: "dynamic system".to_string(),
                    }],
                },
                ModelMessage {
                    role: MessageRole::User,
                    content: vec![ContentBlock::Text {
                        text: "hello".to_string(),
                    }],
                },
            ],
            tools: Vec::new(),
            tool_call_policy: bcode_model::ToolCallRequestPolicy::default(),
            tool_schema_mode: None,
            structured_output: None,
            context_management: bcode_model::ContextManagementRequest::default(),
            parameters: bcode_model::ModelParameters::default(),
            prompt_cache: bcode_model::PromptCacheHints::default(),
            conversation_reuse: bcode_model::ConversationReuseHints {
                mode: bcode_model::ConversationReuseMode::Auto,
                key: Some("key".to_string()),
                previous_provider_response_id: Some("resp_previous".to_string()),
                new_messages_start_index: Some(0),
                provider_state: None,
            },
            metadata: BTreeMap::new(),
        };
        let settings = test_settings(test_chatgpt_auth(), OpenAiCompatibleDialect::ChatGptCodex);

        let encoded =
            build_responses_request(&settings, &request, "model").expect("request should build");
        let encoded_text = encoded.to_string();

        assert!(
            encoded
                .get("instructions")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|text| text.contains("top-level") && !text.contains("dynamic system"))
        );
        assert!(!encoded_text.contains(r#""role":"system""#));
        assert!(encoded.get("instructions").is_some());
        assert_eq!(
            encoded.get("store").and_then(serde_json::Value::as_bool),
            Some(false)
        );
        assert!(encoded.get("previous_response_id").is_none());
        assert!(encoded.get("prompt_cache_retention").is_none());
        assert_eq!(
            encoded
                .get("reasoning")
                .and_then(|reasoning| reasoning.get("context"))
                .and_then(serde_json::Value::as_str),
            Some("current_turn")
        );
    }

    /// Runs one Codex response through the stream processor and returns the provider state it
    /// reports for the next request.
    fn codex_response_provider_state(
        request: &ModelTurnRequest,
        stream_lines: &[String],
    ) -> Option<serde_json::Value> {
        let turn = TurnState::default();
        let name_map = BTreeMap::new();
        let processor = ResponsesStreamProcessor {
            sink: TurnEventSink(&turn),
            dialect: OpenAiCompatibleDialect::ChatGptCodex,
            context_format: ProviderContextFormat {
                version: 1,
                compatibility_key: "test".to_string(),
            },
            name_map: &name_map,
            suppress_provider_reuse_state: false,
            previous_provider_state: OpenAiProviderState::from_request(request),
            uses_previous_response: false,
            instructions_digest: None,
            saw_assistant_text: std::cell::Cell::new(false),
            saw_refusal: std::cell::Cell::new(false),
            completed_compaction_items: std::cell::RefCell::new(BTreeSet::new()),
        };
        let mut tool_calls = BTreeMap::new();
        let mut reasoning_items = BTreeMap::new();
        let mut saw_tool_call = false;
        for line in stream_lines {
            process_responses_stream_line(
                line,
                &processor,
                &mut tool_calls,
                &mut reasoning_items,
                &mut saw_tool_call,
            )
            .expect("stream line should process");
        }
        turn.drain().into_iter().find_map(|event| match event {
            ProviderTurnEvent::ProviderMetadata {
                metadata: bcode_model::ProviderMetadata { key, value },
            } if key == "provider_state" => {
                Some(serde_json::from_str(&value).expect("provider state should be JSON"))
            }
            _ => None,
        })
    }

    fn codex_tool_round_lines(round: usize, call_ids: &[String]) -> Vec<String> {
        let mut lines = vec![format!(
            r#"data: {{"type":"response.output_item.done","output_index":0,"item":{{"type":"reasoning","id":"rs_{round}","encrypted_content":"encrypted-{round}","summary":[]}}}}"#
        )];
        for (offset, call_id) in call_ids.iter().enumerate() {
            lines.push(format!(
                r#"data: {{"type":"response.output_item.done","output_index":{},"item":{{"type":"function_call","call_id":"{call_id}","name":"lookup","arguments":"{{}}"}}}}"#,
                offset + 1
            ));
        }
        lines.push(r#"data: {"type":"response.completed","response":{"id":"resp"}}"#.to_string());
        lines
    }

    fn codex_tool_loop_messages(rounds: &[Vec<String>]) -> Vec<ModelMessage> {
        let mut messages = vec![
            text_message(MessageRole::User, "Write the guide"),
            text_message(MessageRole::System, "Turn environment snapshot"),
        ];
        for call_ids in rounds {
            messages.push(ModelMessage {
                role: MessageRole::Assistant,
                content: call_ids
                    .iter()
                    .map(|id| ContentBlock::ToolCall {
                        call: ToolCall {
                            id: id.clone(),
                            name: "lookup".into(),
                            arguments: serde_json::json!({}),
                        },
                    })
                    .collect(),
            });
            messages.push(ModelMessage {
                role: MessageRole::Tool,
                content: call_ids
                    .iter()
                    .map(|id| ContentBlock::ToolResult {
                        result: bcode_model::ToolResult {
                            call_id: id.clone(),
                            output: format!("result of {id}"),
                            content: Vec::new(),
                            is_error: false,
                        },
                    })
                    .collect(),
            });
        }
        // Turn-static request context follows the canonical projection.
        messages.push(text_message(MessageRole::System, "Session identity"));
        messages
    }

    #[test]
    fn codex_tool_loop_requests_extend_the_previous_request_input() {
        let settings = test_settings(test_chatgpt_auth(), OpenAiCompatibleDialect::ChatGptCodex);
        let mut completed_rounds: Vec<Vec<String>> = Vec::new();
        let mut provider_state = None;
        let mut previous_input: Option<Vec<serde_json::Value>> = None;
        for round in 0..6 {
            let mut request = test_request_with_tool(codex_tool_loop_messages(&completed_rounds));
            request.system_prompt = Some("Application instructions".into());
            request.conversation_reuse.mode = bcode_model::ConversationReuseMode::Auto;
            request.conversation_reuse.provider_state = provider_state.clone();
            let encoded = build_responses_request(&settings, &request, "model").unwrap();
            let input = encoded["input"].as_array().unwrap().clone();

            // Every reasoning item of the loop is replayed before the calls it preceded.
            for earlier in 0..round {
                let position = input
                    .iter()
                    .position(|item| item["id"] == format!("rs_{earlier}"))
                    .unwrap_or_else(|| panic!("round {round} must replay rs_{earlier}"));
                assert_eq!(input[position + 1]["type"], "function_call");
                assert_eq!(input[position + 1]["call_id"], format!("call_{earlier}_0"));
            }
            if let Some(previous) = &previous_input {
                // Only the trailing request-only context may differ; the provider's cached
                // prefix covers everything the previous request sent before it.
                let stable = &previous[..previous.len() - 1];
                let first_divergence = stable
                    .iter()
                    .zip(&input)
                    .position(|(before, after)| before != after);
                assert_eq!(
                    first_divergence, None,
                    "round {round} rewrote earlier input at index {first_divergence:?}"
                );
                assert!(input.len() > previous.len());
            }

            let call_ids = (0..=round % 3)
                .map(|call| format!("call_{round}_{call}"))
                .collect::<Vec<_>>();
            provider_state = Some(
                codex_response_provider_state(&request, &codex_tool_round_lines(round, &call_ids))
                    .expect("response should report provider state"),
            );
            completed_rounds.push(call_ids);
            previous_input = Some(input);
        }
    }

    #[test]
    fn codex_response_without_reasoning_keeps_earlier_reasoning_in_place() {
        let first_calls = vec!["call_a".to_string()];
        let request = test_request_with_tool(codex_tool_loop_messages(&[]));
        let state =
            codex_response_provider_state(&request, &codex_tool_round_lines(0, &first_calls))
                .expect("state");
        let mut request =
            test_request_with_tool(codex_tool_loop_messages(std::slice::from_ref(&first_calls)));
        request.conversation_reuse.provider_state = Some(state);
        let state = codex_response_provider_state(
            &request,
            &[
                r#"data: {"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","call_id":"call_b","name":"lookup","arguments":"{}"}}"#.to_string(),
                r#"data: {"type":"response.completed","response":{"id":"resp"}}"#.to_string(),
            ],
        )
        .expect("state is restated");
        let mut request = test_request_with_tool(codex_tool_loop_messages(&[
            first_calls,
            vec!["call_b".to_string()],
        ]));
        request.conversation_reuse.mode = bcode_model::ConversationReuseMode::Auto;
        request.conversation_reuse.provider_state = Some(state);
        let settings = test_settings(test_chatgpt_auth(), OpenAiCompatibleDialect::ChatGptCodex);
        let encoded = build_responses_request(&settings, &request, "model").unwrap();
        let types = encoded["input"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| {
                item["type"]
                    .as_str()
                    .or_else(|| item["role"].as_str())
                    .unwrap()
                    .to_string()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            types,
            [
                "message",
                "message",
                "reasoning",
                "function_call",
                "function_call_output",
                "function_call",
                "function_call_output",
                "message"
            ]
        );
    }

    #[test]
    fn codex_reasoning_for_unprojected_calls_is_not_replayed() {
        let mut request =
            test_request_with_tool(codex_tool_loop_messages(&[vec!["call_kept".to_string()]]));
        request.conversation_reuse.mode = bcode_model::ConversationReuseMode::Auto;
        request.conversation_reuse.provider_state = Some(serde_json::json!({
            "reasoning_items": [
                {"id": "rs_compacted", "encrypted_content": "a", "anchor_call_id": "call_gone"},
                {"id": "rs_kept", "encrypted_content": "b", "anchor_call_id": "call_kept"}
            ]
        }));
        let settings = test_settings(test_chatgpt_auth(), OpenAiCompatibleDialect::ChatGptCodex);
        let encoded = build_responses_request(&settings, &request, "model").unwrap();
        let input = encoded["input"].as_array().unwrap();
        assert!(!encoded.to_string().contains("rs_compacted"));
        let kept = input
            .iter()
            .position(|item| item["id"] == "rs_kept")
            .unwrap();
        assert_eq!(input[kept + 1]["call_id"], "call_kept");
    }

    #[test]
    fn retained_reasoning_evicts_oldest_in_bulk_and_keeps_the_response() {
        let item = |index: usize| OpenAiReasoningStateItem {
            id: format!("rs_{index}"),
            summary: Vec::new(),
            encrypted_content: "x".into(),
            anchor_call_id: Some(format!("call_{index}")),
        };
        let mut state = OpenAiProviderState::default();
        for index in 0..MAX_RETAINED_REASONING_ITEMS {
            state = OpenAiProviderState::advanced(&state, vec![item(index)]);
        }
        assert_eq!(state.reasoning_items.len(), MAX_RETAINED_REASONING_ITEMS);
        let unchanged_prefix = state.reasoning_items.clone();

        state = OpenAiProviderState::advanced(&state, vec![item(MAX_RETAINED_REASONING_ITEMS)]);
        assert_eq!(
            state.reasoning_items.len(),
            MAX_RETAINED_REASONING_ITEMS / 2
        );
        assert_eq!(
            state.reasoning_items.last(),
            Some(&item(MAX_RETAINED_REASONING_ITEMS))
        );
        assert_eq!(
            state.reasoning_items[..state.reasoning_items.len() - 1],
            unchanged_prefix[unchanged_prefix.len() + 1 - MAX_RETAINED_REASONING_ITEMS / 2..]
        );

        // After a bulk eviction, later responses append without disturbing earlier items.
        let settled = state.reasoning_items.clone();
        state = OpenAiProviderState::advanced(&state, vec![item(MAX_RETAINED_REASONING_ITEMS + 1)]);
        assert_eq!(state.reasoning_items[..settled.len()], settled[..]);

        let large = OpenAiReasoningStateItem {
            encrypted_content: "x".repeat(MAX_RETAINED_REASONING_BYTES),
            ..item(1_000)
        };
        state = OpenAiProviderState::advanced(&state, vec![large.clone()]);
        assert_eq!(state.reasoning_items, vec![large]);
    }

    #[test]
    fn unanchored_reasoning_is_superseded_by_the_next_response() {
        let previous = OpenAiProviderState {
            instructions_origin: None,
            reasoning_items: vec![
                OpenAiReasoningStateItem {
                    id: "rs_final".into(),
                    summary: Vec::new(),
                    encrypted_content: "a".into(),
                    anchor_call_id: None,
                },
                OpenAiReasoningStateItem {
                    id: "rs_anchored".into(),
                    summary: Vec::new(),
                    encrypted_content: "b".into(),
                    anchor_call_id: Some("call_1".into()),
                },
            ],
        };
        let next = OpenAiProviderState::advanced(&previous, Vec::new());
        assert_eq!(next.reasoning_items, previous.reasoning_items[1..]);
    }

    #[test]
    fn chatgpt_codex_replays_encrypted_reasoning_provider_state() {
        let mut request = test_request(vec![text_message(MessageRole::User, "new")]);
        request.conversation_reuse.provider_state = Some(serde_json::json!({
            "reasoning_items": [{
                "id": "rs_1",
                "summary": [],
                "encrypted_content": "encrypted"
            }]
        }));
        let settings = test_settings(test_chatgpt_auth(), OpenAiCompatibleDialect::ChatGptCodex);

        let encoded =
            build_responses_request(&settings, &request, "model").expect("request should build");
        let input = encoded
            .get("input")
            .and_then(serde_json::Value::as_array)
            .expect("input should be an array");

        assert_eq!(
            input
                .first()
                .and_then(|item| item.get("type"))
                .and_then(serde_json::Value::as_str),
            Some("reasoning")
        );
        assert_eq!(
            input
                .first()
                .and_then(|item| item.get("id"))
                .and_then(serde_json::Value::as_str),
            Some("rs_1")
        );
        assert_eq!(
            input
                .first()
                .and_then(|item| item.get("summary"))
                .and_then(serde_json::Value::as_array)
                .map(Vec::len),
            Some(0)
        );
        assert_eq!(
            input
                .first()
                .and_then(|item| item.get("encrypted_content"))
                .and_then(serde_json::Value::as_str),
            Some("encrypted")
        );
    }

    #[test]
    fn responses_reuse_sends_only_new_messages() {
        let request = ModelTurnRequest {
            context_lineage: None,
            session_id: "00000000-0000-0000-0000-000000000000"
                .parse()
                .expect("static nil UUID should parse"),
            turn_id: "turn".to_string(),
            model_id: "model".to_string(),
            provider_context: bcode_model::ProviderRequestContext::default(),
            system_prompt: None,
            messages: vec![
                ModelMessage {
                    role: MessageRole::User,
                    content: vec![ContentBlock::Text {
                        text: "old".to_string(),
                    }],
                },
                ModelMessage {
                    role: MessageRole::Assistant,
                    content: vec![ContentBlock::Text {
                        text: "old answer".to_string(),
                    }],
                },
                ModelMessage {
                    role: MessageRole::User,
                    content: vec![ContentBlock::Text {
                        text: "new".to_string(),
                    }],
                },
            ],
            tools: Vec::new(),
            tool_call_policy: bcode_model::ToolCallRequestPolicy::default(),
            tool_schema_mode: None,
            structured_output: None,
            context_management: bcode_model::ContextManagementRequest::default(),
            parameters: bcode_model::ModelParameters::default(),
            prompt_cache: bcode_model::PromptCacheHints::default(),
            conversation_reuse: bcode_model::ConversationReuseHints {
                mode: bcode_model::ConversationReuseMode::Auto,
                key: Some("key".to_string()),
                previous_provider_response_id: Some("resp_1".to_string()),
                new_messages_start_index: Some(2),
                provider_state: None,
            },
            metadata: BTreeMap::new(),
        };

        let items = model_messages_to_responses_input(
            &request,
            true,
            OpenAiCompatibleDialect::ResponsesApi,
        );

        assert_eq!(items.len(), 1);
    }

    /// A round of calls to `ids`, answered by one message for each result or one for all.
    fn tool_round(ids: &[&str], grouped: bool) -> Vec<ModelMessage> {
        let results = ids
            .iter()
            .map(|id| ContentBlock::ToolResult {
                result: bcode_model::ToolResult {
                    call_id: (*id).to_string(),
                    output: format!("ok-{id}"),
                    is_error: false,
                    content: Vec::new(),
                },
            })
            .collect::<Vec<_>>();
        let mut messages = vec![ModelMessage {
            role: MessageRole::Assistant,
            content: ids
                .iter()
                .map(|id| ContentBlock::ToolCall {
                    call: ToolCall {
                        id: (*id).to_string(),
                        name: "lookup".to_string(),
                        arguments: serde_json::json!({}),
                    },
                })
                .collect(),
        }];
        let size = if grouped { results.len() } else { 1 };
        messages.extend(results.chunks(size).map(|content| ModelMessage {
            role: MessageRole::Tool,
            content: content.to_vec(),
        }));
        messages
    }

    #[test]
    fn responses_reuse_answers_the_calls_of_the_stored_response() {
        use bcode_model::ContextRepresentationDisposition as D;
        let settings = test_settings(test_api_key_auth(), OpenAiCompatibleDialect::ResponsesApi);
        for ids in [&["call-1"][..], &["call-2", "call-1", "call-3"][..]] {
            for grouped in [false, true] {
                let mut messages = vec![text_message(MessageRole::User, "look")];
                messages.extend(tool_round(ids, grouped));
                messages.push(text_message(
                    MessageRole::System,
                    "Working directory: /work",
                ));
                let mut request = test_request(messages);
                request.system_prompt = Some("Follow the rules".to_string());
                attach_lineage(&mut request, &[(2, 0)]);
                request.conversation_reuse = bcode_model::ConversationReuseHints {
                    mode: bcode_model::ConversationReuseMode::Auto,
                    previous_provider_response_id: Some("resp_1".to_string()),
                    new_messages_start_index: Some(2),
                    ..Default::default()
                };
                let (body, receipt) =
                    build_responses_request_with_representation(&settings, &request, "model")
                        .expect("request should build");
                assert_eq!(body["previous_response_id"], "resp_1");
                let expected = ids
                    .iter()
                    .map(|id| {
                        serde_json::json!({
                            "type": "function_call_output",
                            "call_id": id,
                            "output": format!("ok-{id}"),
                        })
                    })
                    .collect::<Vec<_>>();
                assert_eq!(body["input"], serde_json::json!(expected));
                // The stored response does not carry its instructions over.
                assert_eq!(
                    body["instructions"],
                    "Follow the rules\n\nWorking directory: /work"
                );
                assert_eq!(receipt.unwrap().entries[0].disposition, D::Represented);
            }
        }
    }

    /// Stream one completed response to `request` and return the state it reports.
    fn responses_provider_state(
        settings: &Settings,
        request: &ModelTurnRequest,
        response_id: &str,
    ) -> Option<serde_json::Value> {
        let turn = TurnState::default();
        let name_map = BTreeMap::new();
        let mut processor = test_responses_stream_processor(&turn, &name_map);
        processor.instructions_digest = responses_continuation_digest(settings, request);
        processor.saw_assistant_text.set(true);
        process_responses_stream_line(
            &format!(
                r#"data: {{"type":"response.completed","response":{{"id":"{response_id}"}}}}"#
            ),
            &processor,
            &mut BTreeMap::new(),
            &mut BTreeMap::new(),
            &mut false,
        )
        .expect("completed response");
        turn.drain().into_iter().find_map(|event| match event {
            ProviderTurnEvent::ProviderMetadata { metadata }
                if metadata.key == "provider_state" =>
            {
                Some(serde_json::from_str(&metadata.value).expect("provider state"))
            }
            _ => None,
        })
    }

    #[test]
    fn a_chosen_tool_is_named_like_its_definition() {
        for name in ["filesystem.read".to_string(), "x".repeat(200)] {
            let mut request = test_request_with_tool(vec![text_message(MessageRole::User, "look")]);
            request.tools[0].name.clone_from(&name);
            request.tool_call_policy.choice = bcode_model::ToolChoice::Tool { name: name.clone() };

            let settings =
                test_settings(test_api_key_auth(), OpenAiCompatibleDialect::ResponsesApi);
            let body = build_responses_request(&settings, &request, "model").unwrap();
            assert_ne!(body["tool_choice"]["name"], name);
            assert_eq!(body["tool_choice"]["name"], body["tools"][0]["name"]);

            let settings = test_settings(
                test_api_key_auth(),
                OpenAiCompatibleDialect::ChatCompletions,
            );
            let chat = build_chat_completion_request(&settings, &request, "model").unwrap();
            let chat = serde_json::to_value(&chat).unwrap();
            let chosen = &chat["tool_choice"]["function"]["name"];
            assert_eq!(chosen, &body["tool_choice"]["name"]);
            assert_eq!(chosen, &chat["tools"][0]["function"]["name"]);
        }
    }

    #[test]
    fn replayed_calls_have_names_the_provider_accepts() {
        let long = "x".repeat(200);
        let mut messages = tool_round(&["empty", "long"], true);
        for (block, name) in messages[0].content.iter_mut().zip(["", &long]) {
            let ContentBlock::ToolCall { call } = block else {
                panic!("expected a call");
            };
            call.name = name.to_string();
        }
        let mut request = test_request_with_tool(messages);
        request.tools[0].name.clone_from(&long);
        let settings = test_settings(test_api_key_auth(), OpenAiCompatibleDialect::ResponsesApi);
        let body = build_responses_request(&settings, &request, "model").unwrap();
        assert_eq!(body["input"][0]["name"], "unknown_tool");
        assert_eq!(body["input"][1]["name"].as_str().unwrap().len(), 64);
        assert_eq!(body["input"][1]["name"], body["tools"][0]["name"]);
        let settings = test_settings(
            test_api_key_auth(),
            OpenAiCompatibleDialect::ChatCompletions,
        );
        let chat = build_chat_completion_request(&settings, &request, "model").unwrap();
        let chat = serde_json::to_value(&chat).unwrap();
        let calls = &chat["messages"][0]["tool_calls"];
        assert_eq!(calls[0]["function"]["name"], "unknown_tool");
        assert_eq!(calls[1]["function"]["name"], body["input"][1]["name"]);
    }

    #[test]
    fn xai_endpoints_refuse_continued_instructions_with_any_catalog() {
        for (base_url, catalog, accepted) in [
            ("https://api.x.ai/v1", None, false),
            ("https://api.x.ai/v1", Some("openai"), false),
            ("https://proxy.test/v1", Some("xai"), false),
            (DEFAULT_BASE_URL, Some("openai"), true),
        ] {
            let mut settings =
                test_settings(test_api_key_auth(), OpenAiCompatibleDialect::ResponsesApi);
            settings.base_url = base_url.to_string();
            settings.catalog_provider_id = catalog.map(ToOwned::to_owned);
            assert_eq!(
                responses_request_capabilities(&settings)
                    .accepts_instructions_with_previous_response_id,
                accepted,
                "{base_url} with catalog {catalog:?}"
            );
        }
    }

    #[test]
    fn instructions_restart_the_conversation_where_they_cannot_follow_a_response() {
        let mut settings =
            test_settings(test_api_key_auth(), OpenAiCompatibleDialect::ResponsesApi);
        settings.base_url = "https://api.x.ai/v1".to_string();
        let mut request = test_request(vec![text_message(MessageRole::User, "look")]);
        request.system_prompt = Some("Follow the rules".to_string());
        request.conversation_reuse.mode = bcode_model::ConversationReuseMode::Auto;
        let body = build_responses_request(&settings, &request, "model").unwrap();
        assert_eq!(body["instructions"], "Follow the rules");

        // Equal instructions continue the response, which still has them, for any number of rounds.
        for round in 1_u64..=2 {
            let response_id = format!("resp_{round}");
            let state = responses_provider_state(&settings, &request, &response_id);
            assert!(state.is_some());
            request
                .messages
                .extend(tool_round(&[&format!("call-{round}")], false));
            request.conversation_reuse.previous_provider_response_id = Some(response_id.clone());
            request.conversation_reuse.new_messages_start_index = Some(2 * round);
            request.conversation_reuse.provider_state = state;
            let body = build_responses_request(&settings, &request, "model").unwrap();
            assert_eq!(body["previous_response_id"], response_id);
            assert!(body.get("instructions").is_none());
            assert_eq!(body["input"].as_array().unwrap().len(), 1);
        }

        // Other instructions, or a response of unknown origin, need the whole history.
        let mut changed = request.clone();
        changed
            .messages
            .push(text_message(MessageRole::System, "Mode: read only"));
        let mut unknown = request.clone();
        unknown.conversation_reuse.previous_provider_response_id = Some("resp_other".to_string());
        for (request, instructions) in [
            (&changed, "Follow the rules\n\nMode: read only"),
            (&unknown, "Follow the rules"),
        ] {
            let body = build_responses_request(&settings, request, "model").unwrap();
            assert!(body.get("previous_response_id").is_none());
            assert_eq!(body["instructions"], instructions);
            assert_eq!(body["input"].as_array().unwrap().len(), 5);
            let size = encode_request_body(&body).unwrap().len() as u64;
            let projection = openai_request_projection(&settings, request, size, 5);
            assert!(!projection.used_previous_response_id);
            assert_eq!(projection.omitted_message_count, Some(0));
        }

        // The public API takes both and needs no record of the instructions.
        settings.base_url = DEFAULT_BASE_URL.to_string();
        assert_eq!(
            responses_provider_state(&settings, &changed, "resp_3"),
            None
        );
        let body = build_responses_request(&settings, &changed, "model").unwrap();
        assert_eq!(body["previous_response_id"], "resp_2");
        assert_eq!(body["instructions"], "Follow the rules\n\nMode: read only");
    }

    #[test]
    fn chat_sends_every_result_of_a_parallel_round() {
        use bcode_model::ContextRepresentationDisposition as D;
        let settings = test_settings(
            test_api_key_auth(),
            OpenAiCompatibleDialect::ChatCompletions,
        );
        for grouped in [false, true] {
            let mut request = test_request(tool_round(&["a", "b", "c"], grouped));
            let last = if grouped { (1, 2) } else { (3, 0) };
            attach_lineage(&mut request, &[(1, 0), last]);
            let body = build_chat_completion_request(&settings, &request, "model").unwrap();
            assert!(
                body.context_representation
                    .as_ref()
                    .unwrap()
                    .entries
                    .iter()
                    .all(|entry| entry.disposition == D::Represented)
            );
            let wire = serde_json::to_value(&body).unwrap();
            let results = wire["messages"].as_array().unwrap()[1..]
                .iter()
                .map(|message| {
                    (
                        message["role"].as_str().unwrap(),
                        message["tool_call_id"].as_str().unwrap(),
                        message["content"].as_str().unwrap(),
                    )
                })
                .collect::<Vec<_>>();
            assert_eq!(
                results,
                [
                    ("tool", "a", "ok-a"),
                    ("tool", "b", "ok-b"),
                    ("tool", "c", "ok-c")
                ]
            );
        }
    }

    #[test]
    fn responses_input_converts_orphan_tool_result_to_plain_message() {
        let mut request = test_request(vec![ModelMessage {
            role: MessageRole::Tool,
            content: vec![ContentBlock::ToolResult {
                result: bcode_model::ToolResult {
                    call_id: "call-1".to_string(),
                    output: "orphaned output".to_string(),
                    is_error: false,
                    content: Vec::new(),
                },
            }],
        }]);
        request.system_prompt = Some("system".to_string());

        let items = model_messages_to_responses_input(
            &request,
            false,
            OpenAiCompatibleDialect::ChatGptCodex,
        );

        assert_eq!(items.len(), 1);
        assert!(matches!(
            &items[0],
            ResponsesInputItem::Message { role, content }
                if role == "user" && matches!(
                    &content[0],
                    ResponsesContent::InputText { text, prompt_cache_breakpoint: None }
                        if text.contains("matching assistant tool call is unavailable")
                            && text.contains("orphaned output")
                )
        ));
    }

    #[test]
    fn responses_input_synthesizes_missing_tool_output_before_user_message() {
        let request = test_request(vec![
            ModelMessage {
                role: MessageRole::Assistant,
                content: vec![ContentBlock::ToolCall {
                    call: ToolCall {
                        id: "call-1".to_string(),
                        name: "filesystem.read".to_string(),
                        arguments: serde_json::json!({ "path": "Cargo.toml" }),
                    },
                }],
            },
            text_message(MessageRole::User, "continue"),
        ]);

        let items = model_messages_to_responses_input(
            &request,
            false,
            OpenAiCompatibleDialect::ChatGptCodex,
        );

        assert_eq!(items.len(), 3);
        assert!(matches!(
            &items[0],
            ResponsesInputItem::FunctionCall { call_id, .. } if call_id == "call-1"
        ));
        assert!(matches!(
            &items[1],
            ResponsesInputItem::FunctionCallOutput { call_id, output }
                if call_id == "call-1" && output.contains("interrupted")
        ));
        assert!(matches!(
            &items[2],
            ResponsesInputItem::Message { role, .. } if role == "user"
        ));
    }

    #[test]
    fn responses_request_encodes_typed_tool_choice() {
        let mut request = test_request(Vec::new());
        request.tools = vec![bcode_model::ToolDefinition {
            name: "lookup".to_string(),
            description: "Lookup data".to_string(),
            input_schema: serde_json::json!({"type": "object"}),
        }];
        request.tool_call_policy.choice = bcode_model::ToolChoice::Tool {
            name: "lookup".to_string(),
        };
        let settings = test_settings(test_chatgpt_auth(), OpenAiCompatibleDialect::ChatGptCodex);

        let body = build_responses_request(&settings, &request, "model")
            .expect("typed tool choice should encode");

        assert_eq!(
            body.get("tool_choice"),
            Some(&serde_json::json!({"type": "function", "name": "lookup"}))
        );
    }

    #[test]
    fn chat_tool_choice_encodes_required_and_parallel_controls() {
        let mut request = test_request(Vec::new());
        request.tools = vec![bcode_model::ToolDefinition {
            name: "lookup".to_string(),
            description: "Lookup data".to_string(),
            input_schema: serde_json::json!({"type": "object"}),
        }];
        request.tool_call_policy = bcode_model::ToolCallRequestPolicy {
            parallel: Some(true),
            choice: bcode_model::ToolChoice::Required,
        };

        assert_eq!(
            openai_tool_choice(&request, false),
            Some(serde_json::Value::String("required".to_string()))
        );
        assert_eq!(request.tool_call_policy.parallel, Some(true));
    }

    #[test]
    fn chat_completions_request_maps_typed_parallel_tool_policy() {
        let mut request = test_request(Vec::new());
        request.tools = vec![bcode_model::ToolDefinition {
            name: "lookup".to_string(),
            description: "Lookup data".to_string(),
            input_schema: serde_json::json!({"type": "object"}),
        }];
        let settings = test_settings(
            test_api_key_auth(),
            OpenAiCompatibleDialect::ChatCompletions,
        );

        let body = serde_json::to_value(
            build_chat_completion_request(&settings, &request, "model")
                .expect("request should build"),
        )
        .expect("request should encode");

        assert_eq!(
            body.get("parallel_tool_calls")
                .and_then(serde_json::Value::as_bool),
            Some(true)
        );
    }

    #[test]
    fn chat_completions_request_disables_parallel_calls_when_typed_policy_is_false() {
        let mut request = test_request(Vec::new());
        request.tools = vec![bcode_model::ToolDefinition {
            name: "lookup".to_string(),
            description: "Lookup data".to_string(),
            input_schema: serde_json::json!({"type": "object"}),
        }];
        request.tool_call_policy.parallel = Some(false);
        let settings = test_settings(
            test_api_key_auth(),
            OpenAiCompatibleDialect::ChatCompletions,
        );

        let body = serde_json::to_value(
            build_chat_completion_request(&settings, &request, "model")
                .expect("request should build"),
        )
        .expect("request should encode");

        assert_eq!(
            body.get("parallel_tool_calls")
                .and_then(serde_json::Value::as_bool),
            Some(false)
        );
    }

    #[test]
    fn chat_completions_request_omits_unknown_parallel_policy() {
        let mut request = test_request(Vec::new());
        request.tools = vec![bcode_model::ToolDefinition {
            name: "lookup".to_string(),
            description: "Lookup data".to_string(),
            input_schema: serde_json::json!({"type": "object"}),
        }];
        request.tool_call_policy.parallel = None;
        let settings = test_settings(
            test_api_key_auth(),
            OpenAiCompatibleDialect::ChatCompletions,
        );

        let body = serde_json::to_value(
            build_chat_completion_request(&settings, &request, "model")
                .expect("request should build"),
        )
        .expect("request should encode");

        assert!(body.get("parallel_tool_calls").is_none());
    }

    #[test]
    fn chat_completions_request_omits_parallel_policy_without_tools() {
        let request = test_request(Vec::new());
        let settings = test_settings(
            test_api_key_auth(),
            OpenAiCompatibleDialect::ChatCompletions,
        );

        let body = serde_json::to_value(
            build_chat_completion_request(&settings, &request, "model")
                .expect("request should build"),
        )
        .expect("request should encode");

        assert!(body.get("parallel_tool_calls").is_none());
    }

    #[test]
    fn chatgpt_codex_request_does_not_send_previous_response_id() {
        let mut request = test_request(vec![
            text_message(MessageRole::User, "old"),
            text_message(MessageRole::Assistant, "old answer"),
            text_message(MessageRole::User, "new"),
        ]);
        request.conversation_reuse = bcode_model::ConversationReuseHints {
            mode: bcode_model::ConversationReuseMode::Auto,
            key: Some("key".to_string()),
            previous_provider_response_id: Some("resp_1".to_string()),
            new_messages_start_index: Some(2),
            provider_state: None,
        };
        let settings = test_settings(test_chatgpt_auth(), OpenAiCompatibleDialect::ChatGptCodex);

        let encoded =
            build_responses_request(&settings, &request, "model").expect("request should build");

        assert_eq!(
            encoded
                .get("input")
                .and_then(serde_json::Value::as_array)
                .map(Vec::len),
            Some(3)
        );
        assert_eq!(
            encoded.get("store").and_then(serde_json::Value::as_bool),
            Some(false)
        );
        assert!(encoded.get("previous_response_id").is_none());
        assert!(encoded.get("prompt_cache_retention").is_none());
        assert_eq!(
            encoded
                .get("reasoning")
                .and_then(|reasoning| reasoning.get("context"))
                .and_then(serde_json::Value::as_str),
            Some("current_turn")
        );
        assert_eq!(
            encoded
                .get("tool_choice")
                .and_then(serde_json::Value::as_str),
            Some("auto")
        );
        assert!(encoded.get("parallel_tool_calls").is_none());
    }

    #[test]
    fn completed_tool_calls_preserve_provider_order_and_exact_ids() {
        let turn = TurnState::default();
        let calls = BTreeMap::from([
            (
                1,
                ToolCallAccumulator {
                    id: Some("provider-call-second".to_owned()),
                    name: Some("second_tool".to_owned()),
                    arguments: r#"{"position":2}"#.to_owned(),
                    emitted_argument_bytes: 0,
                    started: true,
                    contradicted: false,
                },
            ),
            (
                0,
                ToolCallAccumulator {
                    id: Some("provider-call-first".to_owned()),
                    name: Some("first_tool".to_owned()),
                    arguments: r#"{"position":1}"#.to_owned(),
                    emitted_argument_bytes: 0,
                    started: true,
                    contradicted: false,
                },
            ),
        ]);

        finish_tool_calls(
            &TurnEventSink(&turn),
            &calls,
            &BTreeMap::new(),
            OpenAiCompatibleDialect::ResponsesApi,
        )
        .expect("provider tool calls should finish");
        let completed = turn
            .drain()
            .into_iter()
            .filter_map(|event| match event {
                ProviderTurnEvent::ToolCallFinished { call } => Some(call),
                _ => None,
            })
            .collect::<Vec<_>>();

        assert_eq!(
            completed
                .iter()
                .map(|call| call.id.as_str())
                .collect::<Vec<_>>(),
            ["provider-call-first", "provider-call-second"]
        );
        assert_eq!(completed[0].arguments["position"], 1);
        assert_eq!(completed[1].arguments["position"], 2);
    }

    #[test]
    fn malformed_provider_tool_call_is_rejected_without_partial_completion() {
        let turn = TurnState::default();
        let calls = BTreeMap::from([(
            0,
            ToolCallAccumulator {
                id: Some("provider-call-malformed".to_owned()),
                name: Some("broken_tool".to_owned()),
                arguments: r#"{"unterminated""#.to_owned(),
                emitted_argument_bytes: 0,
                started: true,
                contradicted: false,
            },
        )]);

        let error = finish_tool_calls(
            &TurnEventSink(&turn),
            &calls,
            &BTreeMap::new(),
            OpenAiCompatibleDialect::ResponsesApi,
        )
        .expect_err("malformed provider arguments must fail");
        assert_eq!(error.code, "tool_arguments_decode_failed");
        assert!(
            !turn
                .drain()
                .iter()
                .any(|event| matches!(event, ProviderTurnEvent::ToolCallFinished { .. }))
        );
    }

    #[test]
    fn dialect_capabilities_describe_documented_request_shapes() {
        // These mappings decide the emitted Responses request shape. Pinning them keeps a future
        // edit from silently changing wire behavior for an existing dialect.
        let public = OpenAiCompatibleDialect::ResponsesApi.responses_request_capabilities();
        assert_eq!(
            public,
            ResponsesRequestCapabilities::public_responses_api(),
            "the public Responses dialect must match the documented public request shape"
        );

        let codex = OpenAiCompatibleDialect::ChatGptCodex.responses_request_capabilities();
        assert!(
            codex.supports_prompt_cache_key,
            "Codex partitions the prompt cache by session"
        );
        assert!(
            !codex.supports_max_output_tokens,
            "Codex rejects an explicit output ceiling"
        );
        assert!(codex.supports_text_verbosity);
        assert!(codex.supports_reasoning_context);
        assert!(
            !codex.requires_explicit_tool_strictness,
            "Codex omits `strict` on tool definitions"
        );
        assert!(codex.replays_provider_reasoning_items);
        assert!(
            !codex.supports_previous_response_id,
            "Codex reuses conversations through provider state, not response ids"
        );
    }

    #[test]
    fn responses_output_limit_respects_surface_capability() {
        let mut request = test_request(Vec::new());
        request.parameters.max_output_tokens = Some(64_000);

        let public_body = build_responses_request(
            &test_settings(test_api_key_auth(), OpenAiCompatibleDialect::ResponsesApi),
            &request,
            "model",
        )
        .expect("public Responses request should build");
        assert_eq!(
            public_body
                .get("max_output_tokens")
                .and_then(serde_json::Value::as_u64),
            Some(64_000)
        );

        let codex_body = build_responses_request(
            &test_settings(test_chatgpt_auth(), OpenAiCompatibleDialect::ChatGptCodex),
            &request,
            "model",
        )
        .expect("ChatGPT Codex request should build");
        assert!(codex_body.get("max_output_tokens").is_none());
    }

    #[test]
    fn responses_api_request_maps_typed_parallel_tool_policy() {
        let request = test_request_with_tool(vec![text_message(MessageRole::User, "hello")]);
        let settings = test_settings(test_api_key_auth(), OpenAiCompatibleDialect::ResponsesApi);

        let body =
            build_responses_request(&settings, &request, "model").expect("request should build");

        assert_eq!(
            body.get("parallel_tool_calls")
                .and_then(serde_json::Value::as_bool),
            Some(true)
        );
    }

    #[test]
    fn responses_api_request_disables_parallel_calls_when_typed_policy_is_false() {
        let mut request = test_request_with_tool(vec![text_message(MessageRole::User, "hello")]);
        request.tool_call_policy.parallel = Some(false);
        let settings = test_settings(test_api_key_auth(), OpenAiCompatibleDialect::ResponsesApi);

        let body =
            build_responses_request(&settings, &request, "model").expect("request should build");

        assert_eq!(
            body.get("parallel_tool_calls")
                .and_then(serde_json::Value::as_bool),
            Some(false)
        );
    }

    #[test]
    fn chatgpt_codex_request_maps_typed_parallel_tool_policy() {
        let request = test_request_with_tool(vec![text_message(MessageRole::User, "hello")]);
        let settings = test_settings(test_chatgpt_auth(), OpenAiCompatibleDialect::ChatGptCodex);

        let body =
            build_responses_request(&settings, &request, "model").expect("request should build");

        assert_eq!(
            body.get("parallel_tool_calls")
                .and_then(serde_json::Value::as_bool),
            Some(true)
        );
    }

    #[test]
    fn chatgpt_codex_request_disables_parallel_calls_when_typed_policy_is_false() {
        let mut request = test_request_with_tool(vec![text_message(MessageRole::User, "hello")]);
        request.tool_call_policy.parallel = Some(false);
        let settings = test_settings(test_chatgpt_auth(), OpenAiCompatibleDialect::ChatGptCodex);

        let body =
            build_responses_request(&settings, &request, "model").expect("request should build");

        assert_eq!(
            body.get("parallel_tool_calls")
                .and_then(serde_json::Value::as_bool),
            Some(false)
        );
    }

    #[test]
    fn responses_api_request_omits_parallel_policy_without_tools() {
        let request = test_request(vec![text_message(MessageRole::User, "hello")]);
        let settings = test_settings(test_api_key_auth(), OpenAiCompatibleDialect::ResponsesApi);

        let body =
            build_responses_request(&settings, &request, "model").expect("request should build");

        assert!(body.get("parallel_tool_calls").is_none());
    }

    #[test]
    fn responses_api_request_projects_reused_history_only_when_previous_id_is_sent() {
        let mut request = test_request(vec![
            text_message(MessageRole::User, "old"),
            text_message(MessageRole::Assistant, "old answer"),
            text_message(MessageRole::User, "new"),
        ]);
        request.conversation_reuse = bcode_model::ConversationReuseHints {
            mode: bcode_model::ConversationReuseMode::Auto,
            key: Some("key".to_string()),
            previous_provider_response_id: Some("resp_1".to_string()),
            new_messages_start_index: Some(2),
            provider_state: None,
        };
        let settings = test_settings(test_api_key_auth(), OpenAiCompatibleDialect::ResponsesApi);

        let body =
            build_responses_request(&settings, &request, "model").expect("request should build");

        assert_eq!(
            body.get("previous_response_id")
                .and_then(serde_json::Value::as_str),
            Some("resp_1")
        );
        assert_eq!(
            body.get("store").and_then(serde_json::Value::as_bool),
            Some(true)
        );
        assert_eq!(
            body.get("input")
                .and_then(serde_json::Value::as_array)
                .map(Vec::len),
            Some(1)
        );
    }

    #[test]
    fn image_continuation_preserves_inline_fallback_and_measures_body_bytes() {
        let image = bcode_model::ImageContent {
            mime_type: "image/png".to_string(),
            data_base64: "AQID".repeat(1024),
            metadata: bcode_model::ImageMetadata::default(),
        };
        let mut request = test_request(vec![
            ModelMessage {
                role: MessageRole::User,
                content: vec![ContentBlock::Image {
                    image: image.clone(),
                }],
            },
            text_message(MessageRole::Assistant, "READY"),
            text_message(MessageRole::User, "What is in the image?"),
        ]);
        let settings = test_settings(test_api_key_auth(), OpenAiCompatibleDialect::ResponsesApi);
        let baseline = build_responses_request(&settings, &request, "model").expect("inline body");
        let baseline_size = serde_json::to_vec(&baseline).expect("JSON").len() as u64;
        let projection = {
            let body = build_responses_request(&settings, &request, "model").expect("body");
            openai_request_projection(
                &settings,
                &request,
                encode_request_body(&body).expect("encoded body").len() as u64,
                body["input"].as_array().expect("input").len(),
            )
        };
        assert_eq!(projection.serialized_body_bytes, Some(baseline_size));
        assert_eq!(
            baseline["input"][0]["content"][0]["image_url"],
            format!("data:image/png;base64,{}", image.data_base64)
        );
        request.conversation_reuse = bcode_model::ConversationReuseHints {
            mode: bcode_model::ConversationReuseMode::Auto,
            previous_provider_response_id: Some("resp_image".to_string()),
            new_messages_start_index: Some(2),
            ..Default::default()
        };
        let projection = {
            let body = build_responses_request(&settings, &request, "model").expect("body");
            openai_request_projection(
                &settings,
                &request,
                encode_request_body(&body).expect("encoded body").len() as u64,
                body["input"].as_array().expect("input").len(),
            )
        };
        assert!(projection.used_previous_response_id);
        assert!(projection.serialized_body_bytes.expect("measurement") < baseline_size);
        let continued =
            build_responses_request(&settings, &request, "model").expect("continued body");
        assert_eq!(continued["input"].as_array().expect("input").len(), 1);
        assert_eq!(
            continued["input"][0]["content"][0]["text"],
            "What is in the image?"
        );
        for boundary in [None, Some(4)] {
            request.conversation_reuse.new_messages_start_index = boundary;
            let fallback = build_responses_request(&settings, &request, "model").expect("fallback");
            assert!(fallback.get("previous_response_id").is_none());
            assert_eq!(fallback["input"], baseline["input"]);
        }
        request.conversation_reuse.new_messages_start_index = Some(2);
        request.conversation_reuse.mode = bcode_model::ConversationReuseMode::Off;
        let fallback =
            build_responses_request(&settings, &request, "model").expect("disabled reuse");
        assert!(fallback.get("previous_response_id").is_none());
        assert_eq!(fallback["input"], baseline["input"]);
    }

    #[test]
    fn chat_completion_tool_argument_delta_emits_progress_event() {
        let turn = TurnState::default();
        let name_map = BTreeMap::new();

        let outcome = ChatStream::new(&turn, &name_map)
            .process_line(
                r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"filesystem_write","arguments":"{\"path\""}}]},"finish_reason":null}]}"#,
            )
            .expect("stream event should process");

        assert!(matches!(outcome, StreamOutcome::Cancelled));
        assert!(turn.drain().iter().any(|event| matches!(
            event,
            ProviderTurnEvent::ToolCallDelta { call_id, delta }
                if call_id == "call_1" && delta == "{\"path\""
        )));
    }

    pub fn test_responses_stream_processor<'a>(
        turn: &'a TurnState,
        name_map: &'a BTreeMap<String, String>,
    ) -> ResponsesStreamProcessor<'a> {
        *turn.usage_recorder.lock().unwrap() =
            Some(bcode_model_provider_runtime::UsageRecorder::new(
                PROVIDER_ID,
                &bcode_openai_responses::ResponsesUsageDialect::OpenAi,
                BTreeMap::new(),
                true,
            ));
        ResponsesStreamProcessor {
            sink: TurnEventSink(turn),
            dialect: OpenAiCompatibleDialect::ResponsesApi,
            context_format: ProviderContextFormat {
                version: 1,
                compatibility_key: "test".to_string(),
            },
            name_map,
            suppress_provider_reuse_state: false,
            previous_provider_state: OpenAiProviderState::default(),
            uses_previous_response: false,
            instructions_digest: None,
            saw_assistant_text: std::cell::Cell::new(false),
            saw_refusal: std::cell::Cell::new(false),
            completed_compaction_items: std::cell::RefCell::new(BTreeSet::new()),
        }
    }

    #[test]
    fn completed_message_item_emits_text_when_delta_is_missing() {
        let turn = TurnState::default();
        let name_map = BTreeMap::new();
        let processor = test_responses_stream_processor(&turn, &name_map);
        let mut tool_calls = BTreeMap::new();
        let mut reasoning_items = BTreeMap::new();
        let mut saw_tool_call = false;

        let outcome = process_responses_stream_line(
            r#"data: {"type":"response.output_item.done","output_index":0,"item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}}"#,
            &processor,
            &mut tool_calls,
            &mut reasoning_items,
            &mut saw_tool_call,
        )
        .expect("completed message item should process");

        assert!(matches!(outcome, StreamOutcome::Cancelled));
        assert!(turn.drain().iter().any(|event| matches!(
            event,
            ProviderTurnEvent::TextDelta { text } if text == "ok"
        )));
    }

    #[test]
    fn completed_message_item_does_not_duplicate_streamed_text() {
        let turn = TurnState::default();
        let name_map = BTreeMap::new();
        let processor = test_responses_stream_processor(&turn, &name_map);
        let mut tool_calls = BTreeMap::new();
        let mut reasoning_items = BTreeMap::new();
        let mut saw_tool_call = false;

        for line in [
            r#"data: {"type":"response.output_text.delta","delta":"ok"}"#,
            r#"data: {"type":"response.output_item.done","output_index":0,"item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}}"#,
        ] {
            process_responses_stream_line(
                line,
                &processor,
                &mut tool_calls,
                &mut reasoning_items,
                &mut saw_tool_call,
            )
            .expect("text event should process");
        }

        let events = turn.drain();
        assert_eq!(
            events
                .iter()
                .filter(
                    |event| matches!(event, ProviderTurnEvent::TextDelta { text } if text == "ok")
                )
                .count(),
            1
        );
    }

    #[test]
    fn responses_continuation_usage_never_claims_exact_context() {
        let turn = TurnState::default();
        let name_map = BTreeMap::new();
        let mut processor = test_responses_stream_processor(&turn, &name_map);
        processor.uses_previous_response = true;
        let mut tool_calls = BTreeMap::new();
        let mut reasoning_items = BTreeMap::new();
        reasoning_items.insert(0, ReasoningItemAccumulator::default());
        let mut saw_tool_call = false;

        process_responses_stream_line(
            r#"data: {"type":"response.completed","response":{"usage":{"input_tokens":20,"output_tokens":7,"total_tokens":27}}}"#,
            &processor,
            &mut tool_calls,
            &mut reasoning_items,
            &mut saw_tool_call,
        )
        .expect("usage event should process");
        let events = turn.drain();

        assert!(
            events
                .iter()
                .any(|event| matches!(event, ProviderTurnEvent::Usage { .. }))
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, ProviderTurnEvent::ExactRequestInputTokens { .. }))
        );
    }

    #[test]
    fn responses_full_request_usage_emits_exact_context() {
        let turn = TurnState::default();
        let name_map = BTreeMap::new();
        let processor = test_responses_stream_processor(&turn, &name_map);
        let mut tool_calls = BTreeMap::new();
        let mut reasoning_items = BTreeMap::new();
        reasoning_items.insert(0, ReasoningItemAccumulator::default());
        let mut saw_tool_call = false;

        process_responses_stream_line(
            r#"data: {"type":"response.completed","response":{"usage":{"input_tokens":20,"output_tokens":7,"total_tokens":27}}}"#,
            &processor,
            &mut tool_calls,
            &mut reasoning_items,
            &mut saw_tool_call,
        )
        .expect("usage event should process");

        assert!(turn.drain().iter().any(|event| matches!(
            event,
            ProviderTurnEvent::ExactRequestInputTokens { tokens } if tokens.get() == 20
        )));
    }

    #[test]
    fn chat_completion_stream_reads_usage_after_finish_reason() {
        let turn = TurnState::default();
        *turn.usage_recorder.lock().unwrap() =
            Some(bcode_model_provider_runtime::UsageRecorder::new(
                PROVIDER_ID,
                &bcode_openai_responses::ResponsesUsageDialect::ChatCompletions,
                BTreeMap::new(),
                true,
            ));
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":null}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":42,\"completion_tokens\":7,\"total_tokens\":49,\"prompt_tokens_details\":{\"cached_tokens\":10,\"cache_write_tokens\":20}}}\n\n",
            "data: [DONE]\n\n",
        );
        let outcome = decode_chat_chunks(&turn, &[body.as_bytes()]).expect("stream should process");

        assert!(matches!(outcome, StreamOutcome::Finished));
        assert!(turn.drain().iter().any(|event| matches!(
            event,
            ProviderTurnEvent::Usage { usage }
                if usage.input_tokens == Some(42)
                    && usage.output_tokens == Some(7)
                    && usage.total_tokens == Some(49)
                    && usage.cached_input_tokens == Some(10)
                    && usage.cache_write_input_tokens == Some(20)
                    && usage.uncached_input_tokens() == Some(12)
        )));
    }

    #[test]
    fn chat_completion_stream_preserves_tool_call_outcome_until_done() {
        let turn = TurnState::default();
        *turn.usage_recorder.lock().unwrap() =
            Some(bcode_model_provider_runtime::UsageRecorder::new(
                PROVIDER_ID,
                &bcode_openai_responses::ResponsesUsageDialect::ChatCompletions,
                BTreeMap::new(),
                true,
            ));
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"filesystem_write\",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}],\"usage\":null}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":1,\"total_tokens\":10}}\n\n",
            "data: [DONE]\n\n",
        );
        let outcome = decode_chat_chunks(&turn, &[body.as_bytes()]).expect("stream should process");

        assert!(matches!(outcome, StreamOutcome::ToolCall));
        assert!(turn.drain().iter().any(|event| matches!(
            event,
            ProviderTurnEvent::Usage { usage } if usage.input_tokens == Some(9)
        )));
    }

    #[test]
    fn responses_tool_argument_delta_emits_progress_event() {
        let turn = TurnState::default();
        let mut tool_calls = BTreeMap::new();
        let mut reasoning_items = BTreeMap::new();
        let mut saw_tool_call = false;
        let name_map = BTreeMap::new();
        let processor = test_responses_stream_processor(&turn, &name_map);

        process_responses_stream_line(
            r#"data: {"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"call_1","name":"filesystem_write"}}"#,
            &processor,
            &mut tool_calls,
            &mut reasoning_items,
            &mut saw_tool_call,
        )
        .expect("tool event should process");
        let outcome = process_responses_stream_line(
            r#"data: {"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"path\""}"#,
            &processor,
            &mut tool_calls,
            &mut reasoning_items,
            &mut saw_tool_call,
        )
        .expect("argument delta should process");

        assert!(matches!(outcome, StreamOutcome::Cancelled));
        assert!(turn.drain().iter().any(|event| matches!(
            event,
            ProviderTurnEvent::ToolCallDelta { call_id, delta }
                if call_id == "call_1" && delta == "{\"path\""
        )));
    }

    #[test]
    fn projected_tool_name_collision_is_rejected() {
        let mut request = test_request(Vec::new());
        request.tools = vec![
            bcode_model::ToolDefinition {
                name: "fs.read".to_string(),
                description: "read".to_string(),
                input_schema: serde_json::json!({ "type": "object" }),
            },
            bcode_model::ToolDefinition {
                name: "fs_read".to_string(),
                description: "read".to_string(),
                input_schema: serde_json::json!({ "type": "object" }),
            },
        ];

        let error = project_model_tools(&request, OpenAiCompatibleDialect::ChatCompletions)
            .expect_err("collision should fail");

        assert_eq!(error.code, "tool_name_collision");
    }

    #[test]
    fn responses_tool_call_done_parses_original_tool_and_codex_argument_aliases() {
        let mut request = test_request(Vec::new());
        request.tools = vec![bcode_model::ToolDefinition {
            name: "shell.run".to_string(),
            description: "run shell".to_string(),
            input_schema: serde_json::json!({ "type": "object" }),
        }];
        let name_map = projected_tool_name_map(&request, OpenAiCompatibleDialect::ChatGptCodex)
            .expect("tool names should project");
        let turn = TurnState::default();
        let mut tool_calls = BTreeMap::new();
        let mut reasoning_items = BTreeMap::new();
        let mut saw_tool_call = false;
        let processor = ResponsesStreamProcessor {
            sink: TurnEventSink(&turn),
            dialect: OpenAiCompatibleDialect::ChatGptCodex,
            context_format: ProviderContextFormat {
                version: 1,
                compatibility_key: "test".to_string(),
            },
            name_map: &name_map,
            suppress_provider_reuse_state: false,
            previous_provider_state: OpenAiProviderState::default(),
            uses_previous_response: false,
            instructions_digest: None,
            saw_assistant_text: std::cell::Cell::new(false),
            saw_refusal: std::cell::Cell::new(false),
            completed_compaction_items: std::cell::RefCell::new(BTreeSet::new()),
        };

        let added = process_responses_stream_line(
            r#"data: {"type":"response.output_item.done","item":{"type":"function_call","call_id":"call_1","name":"shell_run","arguments":"{\"cmd\":\"ls\",\"workdir\":\"/tmp\",\"timeout\":2}"}}"#,
            &processor,
            &mut tool_calls,
            &mut reasoning_items,
            &mut saw_tool_call,
        )
        .expect("tool event should process");
        let completed = process_responses_stream_line(
            r#"data: {"type":"response.completed","response":{"id":"resp_123"}}"#,
            &processor,
            &mut tool_calls,
            &mut reasoning_items,
            &mut saw_tool_call,
        )
        .expect("completed event should process");

        assert!(matches!(added, StreamOutcome::Cancelled));
        assert!(matches!(completed, StreamOutcome::ToolCall));
        assert!(turn.drain().iter().any(|event| matches!(
            event,
            ProviderTurnEvent::ToolCallFinished { call }
                if call.name == "shell.run"
                    && call.arguments.get("command").and_then(serde_json::Value::as_str) == Some("ls")
                    && call.arguments.get("cwd").and_then(serde_json::Value::as_str) == Some("/tmp")
                    && call.arguments.get("timeout_ms").and_then(serde_json::Value::as_u64) == Some(2_000)
        )));
    }

    #[test]
    fn responses_completed_emits_provider_response_id_metadata() {
        let turn = TurnState::default();
        let mut tool_calls = BTreeMap::new();
        let mut reasoning_items = BTreeMap::new();
        let mut saw_tool_call = false;
        let name_map = BTreeMap::new();
        let processor = test_responses_stream_processor(&turn, &name_map);
        processor.saw_assistant_text.set(true);

        let outcome = process_responses_stream_line(
            r#"data: {"type":"response.completed","response":{"id":"resp_123"}}"#,
            &processor,
            &mut tool_calls,
            &mut reasoning_items,
            &mut saw_tool_call,
        )
        .expect("stream event should process");

        assert!(matches!(outcome, StreamOutcome::Finished));
        assert!(turn.drain().iter().any(|event| matches!(
            event,
            ProviderTurnEvent::ProviderMetadata { metadata: bcode_model::ProviderMetadata { key, value } }
                if key == "provider_response_id" && value == "resp_123"
        )));
    }

    #[test]
    fn chatgpt_codex_completed_does_not_emit_provider_response_id_metadata() {
        let turn = TurnState::default();
        let mut tool_calls = BTreeMap::new();
        let mut reasoning_items = BTreeMap::new();
        let mut saw_tool_call = false;
        let name_map = BTreeMap::new();
        let processor = ResponsesStreamProcessor {
            sink: TurnEventSink(&turn),
            dialect: OpenAiCompatibleDialect::ChatGptCodex,
            context_format: ProviderContextFormat {
                version: 1,
                compatibility_key: "test".to_string(),
            },
            name_map: &name_map,
            suppress_provider_reuse_state: false,
            previous_provider_state: OpenAiProviderState::default(),
            uses_previous_response: false,
            instructions_digest: None,
            saw_assistant_text: std::cell::Cell::new(false),
            saw_refusal: std::cell::Cell::new(false),
            completed_compaction_items: std::cell::RefCell::new(BTreeSet::new()),
        };
        processor.saw_assistant_text.set(true);

        let outcome = process_responses_stream_line(
            r#"data: {"type":"response.completed","response":{"id":"resp_123"}}"#,
            &processor,
            &mut tool_calls,
            &mut reasoning_items,
            &mut saw_tool_call,
        )
        .expect("stream event should process");

        assert!(matches!(outcome, StreamOutcome::Finished));
        assert!(!turn.drain().iter().any(|event| matches!(
            event,
            ProviderTurnEvent::ProviderMetadata { metadata: bcode_model::ProviderMetadata { key, .. } }
                if key == "provider_response_id"
        )));
    }

    #[test]
    fn responses_stream_preserves_summary_parts_and_raw_reasoning() {
        let turn = TurnState::default();
        let mut tool_calls = BTreeMap::new();
        let mut reasoning_items = BTreeMap::new();
        let mut saw_tool_call = false;
        let name_map = BTreeMap::new();
        let processor = test_responses_stream_processor(&turn, &name_map);
        let lines = [
            r#"data: {"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","id":"rs_1"}}"#,
            r#"data: {"type":"response.reasoning_summary_part.added","output_index":0,"item_id":"rs_1","summary_index":0}"#,
            r#"data: {"type":"response.reasoning_summary_text.delta","output_index":0,"item_id":"rs_1","summary_index":0,"delta":"First"}"#,
            r#"data: {"type":"response.reasoning_summary_text.delta","output_index":0,"item_id":"rs_1","summary_index":0,"delta":" milestone"}"#,
            r#"data: {"type":"response.reasoning_summary_part.done","output_index":0,"item_id":"rs_1","summary_index":0}"#,
            r#"data: {"type":"response.reasoning_summary_part.added","output_index":0,"item_id":"rs_1","summary_index":1}"#,
            r#"data: {"type":"response.reasoning_summary_text.delta","output_index":0,"item_id":"rs_1","summary_index":1,"delta":"Second"}"#,
            r#"data: {"type":"response.reasoning_text.delta","output_index":0,"item_id":"rs_1","content_index":0,"delta":"raw detail"}"#,
            r#"data: {"type":"response.output_item.done","output_index":0,"item":{"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"First milestone"},{"type":"summary_text","text":"Second"}],"content":[{"type":"reasoning_text","text":"raw detail"}]}}"#,
        ];
        for line in lines {
            process_responses_stream_line(
                line,
                &processor,
                &mut tool_calls,
                &mut reasoning_items,
                &mut saw_tool_call,
            )
            .expect("reasoning event should process");
        }

        let events = turn.drain();
        assert!(events.iter().any(|event| matches!(
            event,
            ProviderTurnEvent::ReasoningActivity {
                event: bcode_session_models::ReasoningActivityEvent::PartCompleted {
                    part_id,
                    text,
                    ..
                }
            } if part_id == "summary-0" && text == "First milestone"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            ProviderTurnEvent::ReasoningActivity {
                event: bcode_session_models::ReasoningActivityEvent::PartDelta {
                    part_id,
                    kind: bcode_session_models::ReasoningContentKind::Summary,
                    text,
                    ..
                }
            } if part_id == "summary-0" && text == "First"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            ProviderTurnEvent::ReasoningActivity {
                event: bcode_session_models::ReasoningActivityEvent::PartDelta {
                    part_id,
                    kind: bcode_session_models::ReasoningContentKind::Summary,
                    text,
                    ..
                }
            } if part_id == "summary-1" && text == "Second"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            ProviderTurnEvent::ReasoningActivity {
                event: bcode_session_models::ReasoningActivityEvent::PartDelta {
                    part_id,
                    kind: bcode_session_models::ReasoningContentKind::Raw,
                    text,
                    ..
                }
            } if part_id == "raw-0" && text == "raw detail"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            ProviderTurnEvent::ReasoningActivity {
                event: bcode_session_models::ReasoningActivityEvent::Finished {
                    activity_id,
                    status: bcode_session_models::ReasoningActivityStatus::Completed,
                    ..
                }
            } if activity_id == "rs_1"
        )));
    }

    #[test]
    fn responses_reasoning_text_done_completes_raw_part_without_output_item_done() {
        let turn = TurnState::default();
        let mut tool_calls = BTreeMap::new();
        let mut reasoning_items = BTreeMap::new();
        let mut saw_tool_call = false;
        let name_map = BTreeMap::new();
        let processor = test_responses_stream_processor(&turn, &name_map);

        for line in [
            r#"data: {"type":"response.reasoning_text.delta","output_index":2,"item_id":"rs_raw","content_index":3,"delta":"partial"}"#,
            r#"data: {"type":"response.reasoning_text.done","output_index":2,"item_id":"rs_raw","content_index":3,"text":"authoritative raw detail","sequence_number":9}"#,
        ] {
            process_responses_stream_line(
                line,
                &processor,
                &mut tool_calls,
                &mut reasoning_items,
                &mut saw_tool_call,
            )
            .expect("raw reasoning event should process");
        }

        let events = turn.drain();
        assert!(events.iter().any(|event| matches!(
            event,
            ProviderTurnEvent::ReasoningActivity {
                event: bcode_session_models::ReasoningActivityEvent::PartCompleted {
                    activity_id,
                    activity_order: 2,
                    part_id,
                    kind: bcode_session_models::ReasoningContentKind::Raw,
                    role: bcode_session_models::ReasoningContentRole::Detail,
                    part_order: 3,
                    text,
                }
            } if activity_id == "rs_raw"
                && part_id == "raw-3"
                && text == "authoritative raw detail"
        )));
        assert_eq!(
            reasoning_items
                .get(&2)
                .and_then(|item| item.content.get(&3))
                .map(String::as_str),
            Some("authoritative raw detail")
        );
    }

    #[test]
    fn responses_completed_emits_encrypted_reasoning_provider_state() {
        let turn = TurnState::default();
        let mut tool_calls = BTreeMap::new();
        let mut reasoning_items = BTreeMap::new();
        let mut saw_tool_call = false;
        let name_map = BTreeMap::new();
        let processor = test_responses_stream_processor(&turn, &name_map);

        process_responses_stream_line(
            r#"data: {"type":"response.output_item.done","output_index":0,"item":{"type":"reasoning","id":"rs_1","encrypted_content":"encrypted","summary":[{"type":"summary_text","text":"kept summary"}]}}"#,
            &processor,
            &mut tool_calls,
            &mut reasoning_items,
            &mut saw_tool_call,
        )
        .expect("reasoning item should process");
        let outcome = process_responses_stream_line(
            r#"data: {"type":"response.completed","response":{"id":"resp_123"}}"#,
            &processor,
            &mut tool_calls,
            &mut reasoning_items,
            &mut saw_tool_call,
        )
        .expect("completed event should process");

        let events = turn.drain();
        assert!(matches!(outcome, StreamOutcome::Finished));
        assert!(events.iter().any(|event| matches!(
            event,
            ProviderTurnEvent::ReasoningActivity {
                event: bcode_session_models::ReasoningActivityEvent::OpaqueObserved {
                    activity_id,
                    ..
                }
            } if activity_id == "rs_1"
        )));
        assert!(
            events
                .iter()
                .filter(|event| !matches!(
                    event,
                    ProviderTurnEvent::ProviderMetadata { metadata: bcode_model::ProviderMetadata { key, .. } } if key == "provider_state"
                ))
                .all(|event| !format!("{event:?}").contains("encrypted"))
        );
        assert!(events.iter().any(|event| matches!(
            event,
            ProviderTurnEvent::ProviderMetadata { metadata: bcode_model::ProviderMetadata { key, value } }
                if key == "provider_state"
                    && value.contains("rs_1")
                    && value.contains("encrypted")
        )));
    }

    #[test]
    fn alternate_json_http_error_shapes_preserve_sanitized_provider_detail() {
        for (body, expected_message, expected_code, expected_type) in [
            (
                r#"{"detail":"Unsupported parameter: reasoning.summary","code":"invalid_parameter","type":"invalid_request_error"}"#,
                "Unsupported parameter: reasoning.summary",
                "invalid_parameter",
                Some("invalid_request_error"),
            ),
            (
                r#"{"error":"model is unavailable","code":"model_not_found"}"#,
                "model is unavailable",
                "model_not_found",
                None,
            ),
            (
                r#"{"error":{"detail":"invalid secret=do-not-expose","type":"invalid_request_error"}}"#,
                "invalid secret=[REDACTED]",
                "invalid_request_error",
                Some("invalid_request_error"),
            ),
        ] {
            let error = error_from_status_and_headers(400, None, body);

            assert_eq!(error.message, expected_message);
            assert_eq!(error.provider_message.as_deref(), Some(expected_message));
            assert_eq!(error.code, expected_code);
            assert_eq!(
                error
                    .diagnostic_context
                    .get("error_type")
                    .map(String::as_str),
                expected_type
            );
            assert!(matches!(
                error.sources.as_slice(),
                [ProviderErrorSource { message: Some(message), .. }]
                    if message == expected_message
            ));
            assert!(!format!("{error:?}").contains("do-not-expose"));
        }
    }

    #[test]
    fn unstructured_http_error_body_is_not_exposed_as_diagnostic_text() {
        let error = error_from_status_and_headers(
            502,
            None,
            "proxy failure containing secret=do-not-expose",
        );

        assert_eq!(
            error.message,
            "provider request failed with HTTP status 502"
        );
        assert!(error.provider_message.is_none());
        assert!(error.sources.iter().all(|source| source.message.is_none()));
        assert!(!format!("{error:?}").contains("do-not-expose"));
    }

    #[test]
    fn stream_response_content_type_policy_is_surface_specific() {
        let mut valid = HeaderMap::new();
        valid.insert(
            reqwest::header::CONTENT_TYPE,
            "text/event-stream; charset=utf-8"
                .parse()
                .expect("content type"),
        );
        assert!(
            validate_stream_response_headers(200, &valid, OpenAiCompatibleDialect::ResponsesApi)
                .is_ok()
        );

        let missing = HeaderMap::new();
        assert!(
            validate_stream_response_headers(200, &missing, OpenAiCompatibleDialect::ChatGptCodex)
                .is_ok()
        );
        let missing_error =
            validate_stream_response_headers(200, &missing, OpenAiCompatibleDialect::ResponsesApi)
                .expect_err("the public Responses API must advertise its stream content type");
        assert_eq!(
            missing_error
                .diagnostic_context
                .get("content_type")
                .map(String::as_str),
            Some("missing")
        );

        let mut invalid = HeaderMap::new();
        invalid.insert(
            reqwest::header::CONTENT_TYPE,
            "text/html".parse().expect("content type"),
        );
        for dialect in [
            OpenAiCompatibleDialect::ResponsesApi,
            OpenAiCompatibleDialect::ChatGptCodex,
        ] {
            let error = validate_stream_response_headers(200, &invalid, dialect)
                .expect_err("an explicit non-SSE type must not be treated as a stream");
            assert_eq!(error.code, "unexpected_stream_response");
            assert_eq!(error.category, ProviderErrorCategory::ProviderInternal);
            assert!(!error.retryable);
            assert_eq!(
                error
                    .diagnostic_context
                    .get("content_type")
                    .map(String::as_str),
                Some("text/html")
            );
        }
    }

    #[test]
    fn unexpected_html_response_classification_identifies_cloudflare_pages() {
        assert_eq!(
            classify_unexpected_html_response(
                b"<!doctype html><title>Just a moment...</title><script src='/cdn-cgi/challenge-platform/x'></script>",
            ),
            Some("cloudflare_challenge")
        );
        assert_eq!(
            classify_unexpected_html_response(
                b"<html><title>Cloudflare Access</title><a href='/cdn-cgi/access/login'>login</a></html>",
            ),
            Some("cloudflare_access")
        );
        assert_eq!(
            classify_unexpected_html_response(
                b"<html><title>Cloudflare Gateway</title><p>Zero Trust policy blocked this request</p></html>",
            ),
            Some("cloudflare_gateway_page")
        );
        assert_eq!(
            classify_unexpected_html_response(b"<!doctype html><title>unknown</title>"),
            Some("unclassified_html")
        );
    }

    #[test]
    fn diagnostic_url_excludes_query_and_userinfo() {
        let url = reqwest::Url::parse(
            "https://user:password@example.test/backend-api/codex/responses?token=secret",
        )
        .expect("url");
        assert_eq!(
            diagnostic_url(&url),
            "https://example.test/backend-api/codex/responses"
        );
    }

    #[test]
    fn transport_error_helpers_preserve_typed_safe_causes() {
        let io_error = std::io::Error::from(std::io::ErrorKind::ConnectionRefused);
        assert_eq!(io_error_kind_name(io_error.kind()), "connection_refused");
        assert_eq!(
            rustls_error_kind(&rustls::Error::InvalidCertificate(
                rustls::CertificateError::UnknownIssuer,
            )),
            "certificate_unknown_issuer"
        );
    }

    #[test]
    fn transport_error_chain_preserves_root_cause_and_prefers_specific_io_error() {
        let root = std::io::Error::from(std::io::ErrorKind::NetworkUnreachable);
        let wrapper = std::io::Error::other(root);
        let wrapper_source = nested_error_source(&wrapper).expect("nested root cause");
        let chain = vec![
            &wrapper as &(dyn std::error::Error + 'static),
            wrapper_source,
        ];

        assert_eq!(
            preferred_io_error(&chain).map(std::io::Error::kind),
            Some(std::io::ErrorKind::NetworkUnreachable)
        );
        let sources = transport_error_sources(&chain);
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].source, "io");
        assert_eq!(sources[0].code.as_deref(), Some("other"));
        assert_eq!(sources[1].source, "io_root");
        assert_eq!(sources[1].code.as_deref(), Some("network_unreachable"));
        assert_eq!(sources[1].message.as_deref(), Some("network unreachable"));
    }

    #[test]
    fn transport_source_messages_redact_urls_and_credentials() {
        let message = safe_transport_source_message(
            "failed https://user:password@example.test/path?api_key=secret with bearer token-value",
        );

        assert_eq!(message, "failed [URL REDACTED] with bearer [REDACTED]");
        assert!(!message.contains("example.test"));
        assert!(!message.contains("password"));
        assert!(!message.contains("token-value"));
    }

    #[test]
    fn network_stage_uses_the_full_source_chain() {
        let dns = std::io::Error::other("dns error");
        let tls = rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer);

        assert_eq!(transport_network_stage(&[&dns], "connect"), Some("dns"));
        assert_eq!(transport_network_stage(&[&tls], "connect"), Some("tls"));
    }

    #[tokio::test]
    async fn reqwest_connection_failure_preserves_the_complete_source_chain() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind unused local port");
        let address = listener.local_addr().expect("read local address");
        drop(listener);

        let request_error = Client::new()
            .get(format!("http://{address}"))
            .send()
            .await
            .expect_err("closed local port should refuse the connection");
        let error = reqwest_provider_error("request_failed", &request_error);

        assert_eq!(
            error
                .diagnostic_context
                .get("network_stage")
                .map(String::as_str),
            Some("tcp")
        );
        assert!(error.sources.len() >= 3, "sources: {:?}", error.sources);
        assert!(matches!(
            error.sources.first(),
            Some(ProviderErrorSource { source, code: Some(code), .. })
                if source == "reqwest" && code == "connect"
        ));
        let root = error.sources.last().expect("root cause");
        assert!(root.source.ends_with("_root"), "root source: {root:?}");
        assert!(
            root.message
                .as_deref()
                .is_some_and(|message| !message.is_empty()),
            "root source: {root:?}"
        );
        assert!(
            error.sources.iter().any(|source| {
                source.source == "io_root" && source.code.as_deref() == Some("connection_refused")
            }),
            "sources: {:?}",
            error.sources
        );
        assert_eq!(
            error
                .diagnostic_context
                .get("io_error_kind")
                .map(String::as_str),
            Some("connection_refused")
        );
        assert_eq!(
            error
                .diagnostic_context
                .get("root_error_source")
                .map(String::as_str),
            Some("io_root")
        );
        assert_eq!(
            error
                .diagnostic_context
                .get("root_error_code")
                .map(String::as_str),
            Some("connection_refused")
        );
    }

    #[test]
    fn http_error_preserves_safe_correlation_retry_and_source_context() {
        let mut headers = HeaderMap::new();
        headers.insert("x-request-id", "req_123".parse().expect("header"));
        headers.insert("retry-after", "2".parse().expect("header"));
        let error = error_from_status_and_headers(
            429,
            Some(&headers),
            r#"{"error":{"message":"slow down","code":"rate_limit_exceeded","type":"rate_limit_error"}}"#,
        );

        assert_eq!(error.request_id.as_deref(), Some("req_123"));
        assert_eq!(error.provider_message.as_deref(), Some("slow down"));
        assert_eq!(
            error
                .diagnostic_context
                .get("http_status")
                .map(String::as_str),
            Some("429")
        );
        assert_eq!(
            error
                .diagnostic_context
                .get("error_type")
                .map(String::as_str),
            Some("rate_limit_error")
        );
        assert_eq!(
            error.retry.as_ref().and_then(|hint| hint.retry_after_ms),
            Some(2_000)
        );
        assert!(matches!(
            error.sources.as_slice(),
            [ProviderErrorSource { source, code: Some(code), message: Some(message) }]
                if source == "openai_api"
                    && code == "rate_limit_exceeded"
                    && message == "slow down"
        ));
    }

    #[test]
    fn http_context_length_error_is_classified_for_overflow_recovery() {
        let error = error_from_status(
            400,
            r#"{"error":{"message":"This model's maximum context length is 8192 tokens. However, your messages resulted in 9000 tokens.","code":"context_length_exceeded","type":"invalid_request_error"}}"#,
        );

        assert_eq!(error.category, ProviderErrorCategory::ContextLength);
        assert_eq!(error.code, "context_length_exceeded");
    }

    #[test]
    fn unsupported_temperature_error_stays_invalid_request() {
        let error = error_from_status(
            400,
            r#"{"error":{"message":"Unsupported parameter: temperature","code":"unsupported_parameter","type":"invalid_request_error"}}"#,
        );

        assert_eq!(error.category, ProviderErrorCategory::InvalidRequest);
    }

    #[test]
    fn managed_compaction_emits_once_on_completed_item_and_preserves_unknown_fields() {
        let turn = TurnState::default();
        let mut tool_calls = BTreeMap::new();
        let mut reasoning_items = BTreeMap::new();
        let mut saw_tool_call = false;
        let name_map = BTreeMap::new();
        let processor = test_responses_stream_processor(&turn, &name_map);
        let item = serde_json::json!({
            "type": "compaction",
            "id": "cmp_1",
            "encrypted_content": "opaque",
            "future_field": { "preserve": true }
        });
        for event_type in ["response.output_item.added", "response.output_item.done"] {
            let line = format!(
                "data: {}",
                serde_json::json!({ "type": event_type, "item": item })
            );
            process_responses_stream_line(
                &line,
                &processor,
                &mut tool_calls,
                &mut reasoning_items,
                &mut saw_tool_call,
            )
            .expect("stream event should process");
        }

        let events = turn.drain();
        let compacted = events
            .iter()
            .filter_map(|event| match event {
                ProviderTurnEvent::ContextCompacted { messages, .. } => Some(messages),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(compacted.len(), 1);
        assert!(matches!(
            &compacted[0][0].content[0],
            ContentBlock::ProviderExtension { value }
                if value.pointer("/future_field/preserve").and_then(serde_json::Value::as_bool)
                    == Some(true)
        ));
    }

    #[test]
    fn context_compaction_capability_requires_supported_responses_surface() {
        assert!(context_compaction::supports_openai_context_compaction(
            OpenAiCompatibleDialect::ResponsesApi,
            "https://api.openai.com/v1/",
            false,
        ));
        assert!(context_compaction::supports_openai_context_compaction(
            OpenAiCompatibleDialect::ResponsesApi,
            "https://example.test/v1",
            true,
        ));
        assert!(!context_compaction::supports_openai_context_compaction(
            OpenAiCompatibleDialect::ResponsesApi,
            "https://example.test/v1",
            false,
        ));
        assert!(!context_compaction::supports_openai_context_compaction(
            OpenAiCompatibleDialect::ChatCompletions,
            DEFAULT_BASE_URL,
            true,
        ));
        assert!(!context_compaction::supports_openai_context_compaction(
            OpenAiCompatibleDialect::ChatGptCodex,
            OPENAI_CODEX_API_ENDPOINT,
            true,
        ));
    }

    #[test]
    fn responses_max_output_tokens_incomplete_is_continuable() {
        let turn = TurnState::default();
        let mut tool_calls = BTreeMap::new();
        let mut reasoning_items = BTreeMap::new();
        let mut saw_tool_call = false;
        let name_map = BTreeMap::new();
        let processor = test_responses_stream_processor(&turn, &name_map);

        let outcome = process_responses_stream_line(
            r#"data: {"type":"response.incomplete","response":{"id":"resp_incomplete","incomplete_details":{"reason":"max_output_tokens"},"usage":{"input_tokens":10,"output_tokens":20}}}"#,
            &processor,
            &mut tool_calls,
            &mut reasoning_items,
            &mut saw_tool_call,
        )
        .expect("output exhaustion should remain continuable");

        assert_eq!(outcome, StreamOutcome::MaxTokens);
        let events = turn.drain();
        assert!(events.iter().any(|event| matches!(
            event,
            ProviderTurnEvent::Usage { usage }
                if usage.input_tokens == Some(10) && usage.output_tokens == Some(20)
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            ProviderTurnEvent::ProviderMetadata { metadata: bcode_model::ProviderMetadata { key, value } }
                if key == "provider_response_id" && value == "resp_incomplete"
        )));
    }

    #[test]
    fn responses_incomplete_preserves_terminal_cause_before_tool_decoding() {
        let turn = TurnState::default();
        let mut tool_calls = BTreeMap::from([(
            0,
            ToolCallAccumulator {
                id: Some("call_partial".to_string()),
                name: Some("filesystem_write".to_string()),
                arguments: r#"{"path":"unterminated"#.to_string(),
                emitted_argument_bytes: 0,
                started: true,
                contradicted: false,
            },
        )]);
        let mut reasoning_items = BTreeMap::new();
        let mut saw_tool_call = true;
        let name_map = BTreeMap::new();
        let processor = test_responses_stream_processor(&turn, &name_map);

        let error = process_responses_stream_line(
            r#"data: {"type":"response.incomplete","response":{"id":"resp_incomplete","incomplete_details":{"reason":"provider_compaction_failed"}}}"#,
            &processor,
            &mut tool_calls,
            &mut reasoning_items,
            &mut saw_tool_call,
        )
        .expect_err("incomplete response should preserve its terminal cause");

        assert_eq!(error.code, "provider_compaction_failed");
        assert_eq!(error.category, ProviderErrorCategory::InvalidRequest);
        assert!(!error.retryable);
        assert_eq!(error.request_id.as_deref(), Some("resp_incomplete"));
        assert_eq!(
            error
                .diagnostic_context
                .get("terminal_status")
                .map(String::as_str),
            Some("incomplete")
        );
        assert!(
            !turn
                .drain()
                .iter()
                .any(|event| matches!(event, ProviderTurnEvent::ToolCallFinished { .. }))
        );
    }

    #[test]
    fn unknown_incomplete_response_is_not_assumed_transient() {
        let error = responses_incomplete_error(&serde_json::json!({
            "type": "response.incomplete",
            "response": {}
        }));

        assert_eq!(error.code, "response_incomplete");
        assert_eq!(error.category, ProviderErrorCategory::InvalidRequest);
        assert!(!error.retryable);
        assert_eq!(error.sources[0].source, "openai_responses_stream");
    }

    #[test]
    fn responses_stream_context_length_error_is_classified_for_overflow_recovery() {
        let turn = TurnState::default();
        let mut tool_calls = BTreeMap::new();
        let mut reasoning_items = BTreeMap::new();
        let mut saw_tool_call = false;
        let name_map = BTreeMap::new();
        let processor = test_responses_stream_processor(&turn, &name_map);

        let error = process_responses_stream_line(
            r#"data: {"type":"response.failed","error":{"code":"context_length_exceeded","message":"input is too long for the model context window"}}"#,
            &processor,
            &mut tool_calls,
            &mut reasoning_items,
            &mut saw_tool_call,
        )
        .expect_err("context error should fail");

        assert_eq!(error.category, ProviderErrorCategory::ContextLength);
    }

    #[test]
    fn missing_auth_validation_is_actionable_and_secret_safe() {
        let response = OpenAiCompatibleProviderPlugin::validate_provider_context(
            &ProviderRequestContext::default(),
        );

        assert!(!response.valid);
        assert_eq!(response.failures.len(), 1);
        let failure = &response.failures[0];
        assert_eq!(failure.provider_id, PROVIDER_ID);
        assert!(failure.is_actionable());
        assert_eq!(
            failure.capability,
            bcode_model::ProviderFailureCapability::Authentication
        );
        assert!(
            !serde_json::to_string(failure)
                .expect("failure should encode")
                .contains("api_key\":\"")
        );
    }

    #[test]
    fn auth_http_error_preserves_actionable_failure_context() {
        let error = error_from_status(
            401,
            r#"{"error":{"message":"invalid credential","code":"invalid_api_key"}}"#,
        );
        let failure = error.failure.expect("auth failure context");

        assert_eq!(failure.provider_id, PROVIDER_ID);
        assert_eq!(
            failure.source_kind,
            bcode_model::ProviderFailureSourceKind::ProviderResponse
        );
        assert!(failure.is_actionable());
    }

    #[test]
    fn saved_chatgpt_auth_reports_sshenv_diagnostics() {
        let saved = SavedOpenAiAuth {
            values: std::iter::once((
                "BCODE_OPENAI_CODEX_ACCESS_TOKEN".to_string(),
                "token".to_string(),
            ))
            .collect(),
            mode: Some(AuthMode::ChatGpt),
            profile: Some("bcode-openai".to_string()),
            vault: Some(std::path::PathBuf::from("/tmp/bcode-auth-vault")),
        };

        let (auth, diagnostics) = saved_chatgpt_auth_settings(&saved);

        assert!(auth.is_configured());
        assert_eq!(diagnostics.source, "sshenv");
        assert_eq!(diagnostics.mode, "chatgpt");
        assert!(diagnostics.detail.contains("bcode-openai"));
    }

    #[test]
    fn openrouter_402_insufficient_credits_is_rate_limit_while_400_stays_invalid_request() {
        let depleted = error_from_status(
            402,
            r#"{"error":{"code":402,"message":"Insufficient credits"}}"#,
        );
        assert_eq!(depleted.category, ProviderErrorCategory::RateLimit);
        assert_eq!(depleted.code, "http_402");
        assert!(!depleted.retryable);

        let bad_request = error_from_status(
            400,
            r#"{"error":{"code":"invalid_request_error","message":"invalid parameter"}}"#,
        );
        assert_eq!(bad_request.category, ProviderErrorCategory::InvalidRequest);
        assert!(!bad_request.retryable);
    }

    #[test]
    fn active_credentials_are_scrubbed_before_parsing_regardless_of_adjacent_punctuation() {
        let dummy_key = "sk-synthetic-auth-999999";
        let body = format!(
            r#"{{"error":{{"code":"credential-{dummy_key}","message":"Rejected credential-{dummy_key}"}}}}"#
        );
        let error = error_from_status_and_headers_with_secrets(429, None, &body, &[dummy_key]);
        assert_eq!(error.category, ProviderErrorCategory::RateLimit);
        assert!(!error.code.contains(dummy_key));
        assert!(!error.message.contains(dummy_key));
        assert!(
            error
                .provider_message
                .as_deref()
                .is_none_or(|msg| !msg.contains(dummy_key))
        );
    }
}

bcode_plugin_sdk::declared_plugin!(
    OpenAiCompatibleProviderPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [
        (
            bcode_model::contract::SERVICE_DESCRIPTOR,
            bcode_model::bpdl::SERVICE_PACKAGES
        ),
        (
            auth_contract::SERVICE_DESCRIPTOR,
            bcode_provider_auth_models::auth_bpdl::SERVICE_PACKAGES
        ),
        (
            bcode_broker_models::offers::SERVICE_DESCRIPTOR,
            bcode_broker_models::bpdl::SERVICE_PACKAGES
        ),
        (
            bcode_broker_models::refusals::SERVICE_DESCRIPTOR,
            bcode_broker_models::bpdl::SERVICE_PACKAGES
        ),
        (
            bcode_machine_models::agent::SERVICE_DESCRIPTOR,
            bcode_machine_models::agent_bpdl::SERVICE_PACKAGES
        ),
    ],
);

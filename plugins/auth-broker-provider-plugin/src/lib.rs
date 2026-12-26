#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
//! Client of the owner's auth broker: a scoped normalized text/tool model provider, GitHub OIDC
//! bootstrap, and the `auth-broker` CLI for devices, tool setup and owners. The model provider never
//! handles upstream auth, but [`device`] and [`git`] can fetch a service's real short-lived token.

mod diagnostics;

pub mod cli;
pub mod connect;
pub mod device;
pub mod git;
pub mod setup;

use bcode_model::{self as model, host_operation as wire};
use bcode_model_provider_runtime::RetainedRuntime;
use bcode_plugin_sdk::{ServiceCancellation, ServiceResponse};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink;
use model::contract::v1::ModelProvider;
use reqwest::{Client, StatusCode, Url};
use serde::{Serialize, de::DeserializeOwned};
use setup::contract::auth_broker_setup;
use std::{
    collections::BTreeMap,
    future::Future,
    sync::Mutex,
    task::Poll,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const PROVIDER: &str = "bcode.auth-broker-provider";
const TOKEN_ENV: &str = "BCODE_AUTH_BROKER_TOKEN";
const LIMIT: usize = 1_048_576;
const MAX_TURNS: usize = 64;
/// Pause before re-polling a broker turn whose last page carried no events.
const POLL_INTERVAL: Duration = Duration::from_millis(50);
type Failure = &'static str;
/// The turn's typed event stream to the host.
type TurnEvents = TypedServiceEventSink<model::ProviderTurnEvent>;

#[derive(Clone)]
struct Broker {
    url: Url,
    token: String,
    expires_at: u64,
}
impl std::fmt::Debug for Broker {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Broker { <redacted> }")
    }
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_secs())
}
impl Broker {
    fn from_context(context: &model::ProviderRequestContext) -> Result<Self, Failure> {
        if context.auth.is_some() || !context.auth_candidates.is_empty() {
            return Err("broker_requires_opaque_lease_only");
        }
        let url = Url::parse(
            context
                .settings
                .get("broker_url")
                .ok_or("broker_url_required")?,
        )
        .map_err(|_| "invalid_broker_url")?;
        if url.scheme() != "https"
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || url.path() != "/"
        {
            return Err("invalid_broker_url");
        }
        if let (Some(lease_file), Some(expiry_file)) = (
            context.settings.get("broker_lease_file"),
            context.settings.get("broker_expiry_file"),
        ) {
            if context.env.contains_key(TOKEN_ENV)
                || context.env.contains_key("BCODE_AUTH_BROKER_EXPIRES_AT")
            {
                return Err("ambiguous_broker_lease");
            }
            let (token, expires_at) = setup::read_lease(lease_file, expiry_file)?;
            if expires_at <= now() {
                return Err("broker_lease_expired");
            }
            return Ok(Self {
                url,
                token,
                expires_at,
            });
        }
        if context.settings.contains_key("broker_lease_file")
            || context.settings.contains_key("broker_expiry_file")
        {
            return Err("invalid_private_file");
        }
        let token = context
            .env
            .get(TOKEN_ENV)
            .cloned()
            .or_else(|| std::env::var(TOKEN_ENV).ok())
            .ok_or("broker_lease_required")?;
        if token.is_empty()
            || token.len() > 16384
            || !token.bytes().all(|byte| byte.is_ascii_graphic())
        {
            return Err("invalid_broker_lease");
        }
        let expires_at = context
            .env
            .get("BCODE_AUTH_BROKER_EXPIRES_AT")
            .cloned()
            .or_else(|| std::env::var("BCODE_AUTH_BROKER_EXPIRES_AT").ok())
            .and_then(|value| value.parse::<u64>().ok())
            .ok_or("broker_expiry_required")?;
        if expires_at <= now() {
            return Err("broker_lease_expired");
        }
        Ok(Self {
            url,
            token,
            expires_at,
        })
    }
    async fn post<T: DeserializeOwned>(
        &self,
        path: &str,
        body: Option<Vec<u8>>,
    ) -> Result<T, Failure> {
        if self.expires_at <= now() {
            return Err("broker_lease_expired");
        }
        if body.as_ref().is_some_and(|body| body.len() > LIMIT) {
            return Err("broker_request_too_large");
        }
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|_| "broker_transport_unavailable")?;
        let mut request = client
            .post(self.url.join(path).map_err(|_| "invalid_broker_route")?)
            .bearer_auth(&self.token);
        if body.is_none() {
            diagnostics::record("adapted_request", &serde_json::Value::Null);
        }
        if let Some(body) = body {
            diagnostics::bytes("adapted_request", &body);
            request = request
                .header("content-type", "application/json")
                .body(body);
        }
        let mut response = request.send().await.map_err(|error| {
            if error.is_connect() {
                "broker_unreachable"
            } else {
                "broker_transport_failed"
            }
        })?;
        let status = response.status();
        // A server or gateway error, or a timeout, may follow after the broker acted on the request.
        if status.is_client_error() && status != StatusCode::REQUEST_TIMEOUT {
            return Err("broker_request_refused");
        }
        if !status.is_success() {
            return Err("broker_request_rejected");
        }
        if response
            .content_length()
            .is_some_and(|size| size > LIMIT as u64)
        {
            return Err("broker_response_too_large");
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| "broker_transport_failed")?
        {
            if chunk.len() > LIMIT.saturating_sub(bytes.len()) {
                return Err("broker_response_too_large");
            }
            bytes.extend_from_slice(&chunk);
        }
        diagnostics::bytes("received_record", &bytes);
        serde_json::from_slice(&bytes).map_err(|_| "invalid_broker_response")
    }
}
#[derive(Serialize)]
struct StartBody {
    request_id: String,
    messages: Vec<model::ModelMessage>,
    tools: Vec<model::ToolDefinition>,
    tool_call_policy: model::ToolCallRequestPolicy,
    tool_schema_mode: Option<model::ToolSchemaMode>,
    max_output_tokens: Option<u32>,
}
fn start_body(request: &model::ModelTurnRequest) -> Result<StartBody, Failure> {
    if request.structured_output.is_some()
        || !request.provider_context.request.is_empty()
        || request.conversation_reuse.mode.is_enabled()
    {
        return Err("broker_unsupported_content");
    }
    if request.parameters.temperature.is_some()
        || request.parameters.top_p.is_some()
        || !request.parameters.stop_sequences.is_empty()
        || request.parameters.reasoning_effort.is_some()
        || request.parameters.reasoning_budget_tokens.is_some()
        || request.parameters.reasoning_control.is_some()
        || request.parameters.reasoning_effort_value.is_some()
        || request.parameters.reasoning_summary.is_some()
    {
        return Err("broker_unsupported_parameters");
    }
    // The broker sees no cache mode, so a point left in a message would ask it for caching.
    let mut request = request.clone();
    request.enforce_prompt_cache_mode();
    let mut messages = Vec::new();
    if let Some(text) = &request.system_prompt {
        messages.push(model::ModelMessage {
            role: model::MessageRole::System,
            content: vec![model::ContentBlock::Text { text: text.clone() }],
        });
    }
    messages.extend(request.messages);
    let body = StartBody {
        request_id: request.turn_id,
        messages,
        tools: request.tools,
        tool_call_policy: request.tool_call_policy,
        tool_schema_mode: request.tool_schema_mode,
        max_output_tokens: request.parameters.max_output_tokens,
    };
    wire::StartRequest {
        scope_id: "client-validation".to_owned(),
        expires_at: now() + 60,
        request_id: body.request_id.clone(),
        messages: body.messages.clone(),
        tools: body.tools.clone(),
        tool_call_policy: body.tool_call_policy.clone(),
        tool_schema_mode: body.tool_schema_mode,
        max_output_tokens: body.max_output_tokens,
    }
    .validate_public()
    .map_err(|_| "broker_invalid_normalized_request")?;
    Ok(body)
}
/// Whether a failed start proves that the broker started nothing: the request never left, or the
/// broker refused it.
fn proves_nothing_started(failure: Failure) -> bool {
    matches!(
        failure,
        "broker_request_refused"
            | "broker_unreachable"
            | "broker_lease_expired"
            | "broker_request_too_large"
            | "broker_transport_unavailable"
            | "invalid_broker_route"
    )
}
fn turn_path(id: &str, operation: &str) -> Result<String, Failure> {
    if id.is_empty()
        || id.len() > 256
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err("invalid_broker_turn");
    }
    Ok(format!("/v1/turns/{id}/{operation}"))
}
fn page_events(
    page: wire::PollResponse,
    cursor: u64,
) -> Result<(u64, Vec<model::ProviderTurnEvent>), Failure> {
    let mut sequence = cursor;
    let mut events = Vec::new();
    for entry in page.events {
        if entry.sequence != sequence.checked_add(1).ok_or("invalid_broker_cursor")? {
            return Err("invalid_broker_cursor");
        }
        sequence = entry.sequence;
        match entry.event {
            model::ProviderTurnEvent::TurnStarted
            | model::ProviderTurnEvent::TextDelta { .. }
            | model::ProviderTurnEvent::Usage { .. }
            | model::ProviderTurnEvent::ToolCallStarted { .. }
            | model::ProviderTurnEvent::ToolCallDelta { .. }
            | model::ProviderTurnEvent::ToolCallFinished { .. }
            | model::ProviderTurnEvent::TurnFinished { .. }
            | model::ProviderTurnEvent::Cancelled => events.push(entry.event),
            model::ProviderTurnEvent::Output { event, .. } => {
                events.push(match event {
                    model::ProviderOutputEvent::TextDelta { text } => {
                        model::ProviderTurnEvent::TextDelta { text }
                    }
                    model::ProviderOutputEvent::ToolCallStarted { call_id, name } => {
                        model::ProviderTurnEvent::ToolCallStarted { call_id, name }
                    }
                    model::ProviderOutputEvent::ToolCallDelta { call_id, delta } => {
                        model::ProviderTurnEvent::ToolCallDelta { call_id, delta }
                    }
                    model::ProviderOutputEvent::ToolCallFinished { call } => {
                        model::ProviderTurnEvent::ToolCallFinished { call }
                    }
                    model::ProviderOutputEvent::ReasoningActivity { .. } => {
                        return Err("broker_unsupported_event");
                    }
                });
            }
            model::ProviderTurnEvent::Error { .. } => return Err("broker_turn_failed"),
            _ => return Err("broker_unsupported_event"),
        }
    }
    if page.next_sequence != sequence {
        return Err("invalid_broker_cursor");
    }
    Ok((sequence, events))
}
/// Owned broker turns, from reservation to verified release.
#[derive(Default)]
struct State {
    /// Start reservations whose remote outcome is not yet known, keyed by request turn id.
    starts: BTreeMap<String, u64>,
    /// Started broker turns not yet verifiably finished, keyed by broker turn id.
    turns: BTreeMap<String, Broker>,
}
impl State {
    fn reserve_start(&mut self, id: &str, expiry: u64) -> Result<(), Failure> {
        self.starts.retain(|_, expiry| *expiry > now());
        if self.starts.contains_key(id) {
            return Err("broker_start_outcome_unverified");
        }
        if self.starts.len() + self.turns.len() >= MAX_TURNS {
            return Err("broker_turn_capacity");
        }
        self.starts.insert(id.to_owned(), expiry);
        Ok(())
    }
}
/// Resolve `future`, or `None` as soon as the invocation is cancelled.
async fn unless_cancelled<F: Future>(
    future: F,
    cancellation: &ServiceCancellation,
) -> Option<F::Output> {
    let mut future = std::pin::pin!(future);
    let mut cancelled = std::pin::pin!(cancellation.cancelled());
    std::future::poll_fn(move |context| {
        if cancelled.as_mut().poll(context).is_ready() {
            return Poll::Ready(None);
        }
        future.as_mut().poll(context).map(Some)
    })
    .await
}
fn tool_support() -> model::ModelFeatureSupport {
    let claim = || model::CapabilitySupport::supported(model::CapabilitySource::Configuration);
    model::ModelFeatureSupport {
        tool_choice: [
            model::ToolChoiceMode::Auto,
            model::ToolChoiceMode::None,
            model::ToolChoiceMode::Required,
            model::ToolChoiceMode::Named,
            model::ToolChoiceMode::Parallel,
        ]
        .into_iter()
        .map(|mode| (mode, claim()))
        .collect(),
        tool_schema: [
            model::ToolSchemaMode::Permissive,
            model::ToolSchemaMode::Strict,
        ]
        .into_iter()
        .map(|mode| (mode, claim()))
        .collect(),
        ..model::ModelFeatureSupport::default()
    }
}
fn capabilities() -> model::ProviderCapabilities {
    model::ProviderCapabilities {
        provider_id: PROVIDER.to_owned(),
        display_name: "Scoped normalized broker".to_owned(),
        capabilities: model::sorted_set([
            model::ProviderCapability::Streaming,
            model::ProviderCapability::Cancellation,
            model::ProviderCapability::Tools,
            model::ProviderCapability::ParallelToolCalls,
        ]),
        feature_support: tool_support(),
        auth_schemes: Vec::new(),
        retry_rules: Vec::new(),
        metadata: BTreeMap::from([("scope".to_owned(), "broker_admitted_tools".to_owned())]),
    }
}
/// Native and bundled normalized gateway provider.
pub struct AuthBrokerProviderPlugin {
    runtime: RetainedRuntime,
    state: Mutex<State>,
}
impl Default for AuthBrokerProviderPlugin {
    fn default() -> Self {
        Self {
            runtime: RetainedRuntime::default(),
            state: Mutex::new(State::default()),
        }
    }
}
fn failed(code: Failure) -> ServiceResponse {
    ServiceResponse::error(
        code,
        if code == "execution_budget_exceeds_lease" {
            "Execution budget exceeds actual broker lease minus ten seconds; shorten the budget; no model turn was started"
        } else {
            "Scoped broker request failed; verify lease and gateway policy; remote cleanup may remain pending"
        },
    )
}
impl AuthBrokerProviderPlugin {
    async fn shutdown(&self) -> author::Result<()> {
        let unverified = || {
            author::Error::failed(
                "broker outcomes remain unverified; retain instance and resolve remote turns before cleanup",
            )
        };
        let retained = {
            let state = self.state.lock().map_err(|_| {
                author::Error::failed("broker state unavailable; retain instance for cleanup")
            })?;
            // Lease expiry is not evidence that an uncertain remote start had no effects.
            if !state.starts.is_empty() {
                return Err(unverified());
            }
            state.turns.clone()
        };
        // Retry releasing turns whose in-call finish was not acknowledged.
        for (turn_id, broker) in retained {
            self.release(&turn_id, broker)
                .await
                .map_err(|_| unverified())?;
        }
        self.runtime
            .release(Duration::from_secs(5))
            .await
            .map_err(|_| {
                author::Error::failed(
                    "broker runtime is still draining; retain instance and retry cleanup",
                )
            })
    }

    /// Run `work` on the plugin's own runtime, awaited from the host's executor, under the
    /// caller's diagnostic capture.
    async fn on_runtime<T: Send + 'static>(
        &self,
        work: impl Future<Output = Result<T, Failure>> + Send + 'static,
    ) -> Result<T, Failure> {
        self.runtime
            .get()
            .map_err(|_| "broker_runtime_unavailable")?
            .execute(diagnostics::scope(work))
            .await
            .map_err(|_| "broker_runtime_unavailable")?
    }

    async fn remote<T: DeserializeOwned + Send + 'static>(
        &self,
        broker: Broker,
        path: String,
        body: Option<Vec<u8>>,
    ) -> Result<T, Failure> {
        self.on_runtime(async move { broker.post(&path, body).await })
            .await
    }

    /// Like [`Self::remote`] after `delay`, but abandons the wait or the request with `None`
    /// once `cancellation` fires.
    async fn remote_unless_cancelled<T: DeserializeOwned + Send + 'static>(
        &self,
        broker: Broker,
        path: String,
        body: Option<Vec<u8>>,
        delay: Duration,
        cancellation: &ServiceCancellation,
    ) -> Result<Option<T>, Failure> {
        let cancellation = cancellation.clone();
        self.on_runtime(async move {
            let request = async {
                tokio::time::sleep(delay).await;
                broker.post(&path, body).await
            };
            unless_cancelled(request, &cancellation).await.transpose()
        })
        .await
    }

    /// Serve one complete turn over the invocation's event stream.
    async fn broker_turn(
        &self,
        value: &model::ModelTurnRequest,
        events: &TurnEvents,
        cancellation: &ServiceCancellation,
    ) -> Result<model::RunTurnResponse, Failure> {
        if value.model_id != "broker-scoped" {
            return Err("broker_model_must_be_scoped");
        }
        let broker = Broker::from_context(&value.provider_context)?;
        let body = serde_json::to_vec(&start_body(value)?).map_err(|_| "invalid_request")?;
        self.serve_turn(events, cancellation, &value.turn_id, body, broker)
            .await
    }

    /// Start a validated broker turn, stream its events, and release it as the call unwinds.
    async fn serve_turn(
        &self,
        events: &TurnEvents,
        cancellation: &ServiceCancellation,
        request_id: &str,
        body: Vec<u8>,
        broker: Broker,
    ) -> Result<model::RunTurnResponse, Failure> {
        let started = self.start(cancellation, request_id, body, &broker).await;
        diagnostics::operation(diagnostics::Stage::Start, &started);
        let turn_id = started?;
        let streamed = self.stream(cancellation, events, &turn_id, &broker).await;
        diagnostics::operation(diagnostics::Stage::Stream, &streamed);
        // Always release the broker turn, whatever ended the stream.
        let released = self.release(&turn_id, broker).await;
        match (streamed, released) {
            (Ok(stop_reason), _) => Ok(model::RunTurnResponse::stopped(stop_reason)),
            (Err(_), Err(cleanup)) => Err(cleanup),
            (Err(error), Ok(())) => Err(error),
        }
    }

    async fn start(
        &self,
        cancellation: &ServiceCancellation,
        request_id: &str,
        body: Vec<u8>,
        broker: &Broker,
    ) -> Result<String, Failure> {
        if cancellation.is_cancelled() {
            return Err("broker_cancelled");
        }
        {
            let mut state = self.state.lock().map_err(|_| "broker_state_unavailable")?;
            state.reserve_start(request_id, broker.expires_at)?;
        }
        // An uncertain remote start retains its bounded reservation. Never automatically retry.
        let started: wire::StartResponse = match self
            .remote(broker.clone(), "/v1/turns".to_owned(), Some(body))
            .await
        {
            Ok(started) => started,
            Err(failure) => {
                if proves_nothing_started(failure) {
                    self.state
                        .lock()
                        .map_err(|_| "broker_state_unavailable")?
                        .starts
                        .remove(request_id);
                }
                return Err(failure);
            }
        };
        turn_path(&started.turn_id, "poll")?;
        let mut state = self.state.lock().map_err(|_| "broker_state_unavailable")?;
        if state.turns.contains_key(&started.turn_id) {
            return Err("broker_turn_identity_conflict");
        }
        state.starts.remove(request_id);
        state.turns.insert(started.turn_id.clone(), broker.clone());
        drop(state);
        Ok(started.turn_id)
    }

    /// Pull the broker turn's events in order, emitting each as it arrives, until a terminal
    /// event or invocation cancellation.
    async fn stream(
        &self,
        cancellation: &ServiceCancellation,
        events: &TurnEvents,
        turn_id: &str,
        broker: &Broker,
    ) -> Result<model::StopReason, Failure> {
        let path = turn_path(turn_id, "poll")?;
        let mut cursor = 0;
        let mut delay = Duration::ZERO;
        loop {
            if cancellation.is_cancelled() {
                return Ok(self.cancel(turn_id, broker).await);
            }
            let body = serde_json::to_vec(&serde_json::json!({"after_sequence": cursor}))
                .map_err(|_| "invalid_request")?;
            let Some(page) = self
                .remote_unless_cancelled::<wire::PollResponse>(
                    broker.clone(),
                    path.clone(),
                    Some(body),
                    delay,
                    cancellation,
                )
                .await?
            else {
                return Ok(self.cancel(turn_id, broker).await);
            };
            let terminal = page.terminal;
            let (next, page_events) = page_events(page, cursor)?;
            cursor = next;
            if page_events.is_empty() {
                if terminal {
                    return Err("broker_turn_incomplete");
                }
                delay = POLL_INTERVAL;
                continue;
            }
            delay = Duration::ZERO;
            for event in page_events {
                // A stream the host ended is a cancelled invocation.
                if events.emit(event.clone()).await.is_err() {
                    return Ok(self.cancel(turn_id, broker).await);
                }
                match event {
                    model::ProviderTurnEvent::TurnFinished { stop_reason } => {
                        return Ok(stop_reason);
                    }
                    model::ProviderTurnEvent::Cancelled => return Ok(model::StopReason::Cancelled),
                    _ => {}
                }
            }
        }
    }

    /// Ask the broker to cancel a turn the invocation abandoned, and end the turn cancelled.
    ///
    /// The acknowledgement is best effort: the caller's release still finishes the turn. The
    /// cancelled stream takes no more events, so the turn's response says it was cancelled.
    async fn cancel(&self, turn_id: &str, broker: &Broker) -> model::StopReason {
        let acknowledged = match turn_path(turn_id, "cancel") {
            Ok(path) => {
                self.remote::<model::AckResponse>(broker.clone(), path, None)
                    .await
            }
            Err(error) => Err(error),
        };
        diagnostics::operation(diagnostics::Stage::Cancel, &acknowledged);
        model::StopReason::Cancelled
    }

    /// Finish a broker turn, forgetting it only once the broker acknowledges.
    ///
    /// An unacknowledged finish keeps the turn so deactivation retries it.
    async fn release(&self, turn_id: &str, broker: Broker) -> Result<(), Failure> {
        let acknowledged = match turn_path(turn_id, "finish") {
            Ok(path) => self.remote::<model::AckResponse>(broker, path, None).await,
            Err(error) => Err(error),
        };
        diagnostics::operation(diagnostics::Stage::Finish, &acknowledged);
        acknowledged.map_err(|_| "broker_cleanup_unverified")?;
        let mut state = self.state.lock().map_err(|_| "broker_state_unavailable")?;
        state.turns.remove(turn_id);
        drop(state);
        Ok(())
    }
}

/// The one model a broker lease admits.
fn models() -> model::ModelList {
    model::ModelList {
        models: vec![model::ModelInfo {
            model_id: "broker-scoped".to_owned(),
            display_name: "Broker-admitted model".to_owned(),
            is_default: true,
            context_window: None,
            max_output_tokens: None,
            max_image_input_base64_bytes: None,
            capabilities: model::sorted_set([
                model::ModelCapability::StreamingText,
                model::ModelCapability::ToolCalls,
                model::ModelCapability::ParallelToolCalls,
            ]),
            feature_support: tool_support(),
            reasoning: None,
            cache: model::ModelCacheInfo::default(),
            metadata_source: None,
            pricing: None,
            api_surface: None,
            visibility: model::ModelVisibility::Visible,
        }],
        catalog: model::ModelCatalogHints::default(),
    }
}

impl ModelProvider for AuthBrokerProviderPlugin {
    fn capabilities(
        &self,
        _cx: &Call,
        _request: model::ProviderCapabilitiesRequest,
    ) -> impl Future<Output = author::Result<model::ProviderCapabilities>> + Send {
        std::future::ready(Ok(capabilities()))
    }

    fn models(
        &self,
        _cx: &Call,
        _request: model::ModelListRequest,
    ) -> impl Future<Output = author::Result<model::ModelList>> + Send {
        std::future::ready(Ok(models()))
    }

    fn validate_config(
        &self,
        _cx: &Call,
        request: model::ValidateConfigRequest,
    ) -> impl Future<Output = author::Result<model::ValidateConfigResponse>> + Send {
        std::future::ready(Ok(model::ValidateConfigResponse {
            valid: Broker::from_context(&request.provider_context).is_ok(),
            message: Some("HTTPS scoped normalized broker; no subscription credentials".to_owned()),
            failures: Vec::new(),
            metadata: BTreeMap::new(),
        }))
    }

    async fn run_turn(
        &self,
        _cx: &Call,
        request: model::ModelTurnRequest,
        events: TurnEvents,
        cancellation: bmux_plugin_sdk::ServiceCancellation,
    ) -> author::Result<model::RunTurnResponse> {
        let cancellation = ServiceCancellation::from_shared(cancellation);
        self.broker_turn(&request, &events, &cancellation)
            .await
            .map_err(|code| failed(code).into())
    }

    bcode_plugin_sdk::unsupported_model_operations!(
        startup_readiness,
        startup_recommendation,
        startup_model_choices,
        history_capabilities,
        list_history_page,
        load_history_snapshot,
        context_management_capabilities,
        compact_context,
        verify_image_upload,
        verify_model,
        native_web_search,
        auth_usage,
        auth_prime,
        auth_reset_credits,
        auth_reset_credit_consume,
        normalize_usage,
    );
}

/// The local OIDC exchange preparing a runner's private lease files.
impl auth_broker_setup::v1::AuthBrokerSetup for AuthBrokerProviderPlugin {
    async fn prepare(
        &self,
        _cx: &Call,
        request: setup::PrepareRequest,
    ) -> author::Result<setup::PrepareResponse> {
        self.on_runtime(async move { setup::prepare(&request).await })
            .await
            .map_err(|code| failed(code).into())
    }
}

impl Plugin for AuthBrokerProviderPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn ModelProvider>()
            .provide::<dyn auth_broker_setup::v1::AuthBrokerSetup>();
    }

    async fn deactivate(&self, _cx: &mut author::Deactivation) -> author::Result<()> {
        self.shutdown().await
    }
}

/// Frontend and CLI registrations; the services come from [`Plugin::declare`].
#[must_use]
pub fn product_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
    bcode_plugin_sdk::definition::ProductRegistrations::default()
        .with_cli(cli::registration())
        .with_portable_cli(cli::invoke_structured)
}

/// Local-only `auth-broker` CLI contribution, with every operation of the command.
#[must_use]
pub fn cli_registration() -> bcode_plugin_sdk::StaticCliRegistration {
    cli::registration()
}

bcode_plugin_sdk::declared_plugin!(
    AuthBrokerProviderPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [
        (
            model::contract::SERVICE_DESCRIPTOR,
            model::bpdl::SERVICE_PACKAGES
        ),
        (
            auth_broker_setup::SERVICE_DESCRIPTOR,
            setup::contract::SERVICE_PACKAGES
        ),
    ],
    frontend = product_registrations(),
);

#[cfg(test)]
mod http_tests;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bundled_registration_exposes_local_bootstrap_cli() {
        let registration = cli_registration();
        let matches = (registration.command)()
            .try_get_matches_from([
                "auth-broker",
                "prepare",
                "--directory",
                "relative-invalid-directory",
                "--broker-url",
                "https://broker.example",
                "--audience",
                "bcode",
                "--timeout-secs",
                "600",
            ])
            .expect("public command syntax");
        assert!(!(registration.requires_daemon)(&matches));
        let runtime = bcode_model_provider_runtime::ProviderRuntime::new().expect("runtime");
        let result = runtime
            .block_on((registration.invoke)(matches))
            .expect("invoke local CLI");
        assert_eq!(
            result.expect_err("unsafe directory rejected before network"),
            "invalid_private_directory"
        );
    }
    #[test]
    fn shared_definition_declares_frontend_cli_and_structured_handler() {
        use bcode_plugin_sdk::definition::ComponentRole;
        let definition = plugin_definition();
        assert!(definition.metadata.roles.contains(&ComponentRole::Frontend));
        assert!(definition.metadata.roles.contains(&ComponentRole::Backend));
        let registrations = product_registrations();
        assert!(registrations.cli.is_some());
        assert!(registrations.portable_cli.is_some());
        let registration = registrations.cli.expect("frontend CLI registration");
        let descriptor = bcode_command::cli::CliDescriptor::extract((registration.command)())
            .expect("portable registered grammar");
        assert_eq!(descriptor.name, "auth-broker");
        assert!(
            descriptor
                .subcommands
                .iter()
                .any(|command| command.name == "prepare")
        );
        let encoded = serde_json::to_vec(&descriptor).expect("encode portable grammar");
        let descriptor: bcode_command::cli::CliDescriptor =
            serde_json::from_slice(&encoded).expect("decode portable grammar");
        let arguments = [
            "auth-broker",
            "prepare",
            "--directory",
            "/tmp/bcode-broker-grammar-only",
            "--broker-url",
            "https://broker.example.test",
            "--audience",
            "ci",
            "--timeout-secs",
            "120",
        ];
        let local = (registration.command)()
            .try_get_matches_from(arguments)
            .expect("author parser accepts public CLI path");
        let portable = descriptor
            .command()
            .try_get_matches_from(arguments)
            .expect("portable parser accepts the same public CLI path");
        for matches in [&local, &portable] {
            let prepare = matches.subcommand_matches("prepare").expect("prepare leaf");
            assert_eq!(
                prepare.get_one::<String>("broker_url").map(String::as_str),
                Some("https://broker.example.test")
            );
            assert!(!(registration.requires_daemon)(matches));
        }
        assert!(
            descriptor
                .command()
                .try_get_matches_from(["auth-broker", "prepare"])
                .is_err()
        );
    }

    #[test]
    fn shutdown_retains_uncertain_remote_outcomes() {
        let plugin = AuthBrokerProviderPlugin::default();
        plugin
            .state
            .lock()
            .expect("state")
            .starts
            .insert("ambiguous-start".into(), now() + 60);
        assert!(shut_down(&plugin).is_err());
        assert!(
            plugin
                .state
                .lock()
                .expect("retained state")
                .starts
                .contains_key("ambiguous-start")
        );
        plugin.state.lock().expect("state").starts.clear();
        shut_down(&plugin).expect("cleanup after explicit reconciliation");
    }

    #[test]
    fn expired_lease_does_not_prove_an_uncertain_start_had_no_effects() {
        let plugin = AuthBrokerProviderPlugin::default();
        plugin
            .state
            .lock()
            .expect("state")
            .starts
            .insert("expired-uncertain-start".into(), 0);
        assert!(shut_down(&plugin).is_err());
        assert!(
            plugin
                .state
                .lock()
                .expect("retained state")
                .starts
                .contains_key("expired-uncertain-start")
        );
        plugin.state.lock().expect("state").starts.clear();
        shut_down(&plugin).expect("explicitly reconciled cleanup");
    }

    #[test]
    fn independent_instances_do_not_share_remote_turn_reservations() {
        let first = AuthBrokerProviderPlugin::default();
        let second = AuthBrokerProviderPlugin::default();
        first
            .state
            .lock()
            .expect("first state")
            .starts
            .insert("ambiguous-start".into(), now() + 60);
        shut_down(&second).expect("unrelated instance can close");
        assert!(shut_down(&first).is_err());
        first.state.lock().expect("first state").starts.clear();
        shut_down(&first).expect("cleanup first");
    }

    fn context(url: &str) -> model::ProviderRequestContext {
        model::ProviderRequestContext {
            settings: BTreeMap::from([("broker_url".into(), url.into())]),
            env: BTreeMap::from([
                (TOKEN_ENV.into(), "private-lease".into()),
                (
                    "BCODE_AUTH_BROKER_EXPIRES_AT".into(),
                    (now() + 300).to_string(),
                ),
            ]),
            ..Default::default()
        }
    }
    #[cfg(unix)]
    #[test]
    fn provider_reads_private_lease_without_inherited_secret_environment() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().expect("private fixture");
        let path = std::fs::canonicalize(directory.path()).expect("canonical");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
            .expect("permissions");
        for (name, contents) in [
            ("broker-token", "synthetic-file-lease".to_owned()),
            ("broker-expiry", (now() + 900).to_string()),
        ] {
            std::fs::write(path.join(name), contents).expect("fixture");
            std::fs::set_permissions(path.join(name), std::fs::Permissions::from_mode(0o600))
                .expect("permissions");
        }
        let mut context = context("https://broker.example");
        context.env.clear();
        context.settings.insert(
            "broker_lease_file".into(),
            path.join("broker-token").to_str().expect("path").into(),
        );
        context.settings.insert(
            "broker_expiry_file".into(),
            path.join("broker-expiry").to_str().expect("path").into(),
        );
        let broker = Broker::from_context(&context).expect("file-backed lease");
        assert_eq!(broker.token, "synthetic-file-lease");
        assert!(!format!("{broker:?}").contains("synthetic-file-lease"));
        context.env.insert(TOKEN_ENV.into(), "other-lease".into());
        assert_eq!(
            Broker::from_context(&context).expect_err("ambiguous selection"),
            "ambiguous_broker_lease"
        );
        context.env.clear();
        context.settings.remove("broker_expiry_file");
        assert_eq!(
            Broker::from_context(&context).expect_err("partial selection"),
            "invalid_private_file"
        );
    }
    #[test]
    fn endpoint_and_lease_fail_closed_and_debug_redacts() {
        for url in [
            "http://broker.example",
            "https://user@broker.example",
            "https://broker.example/path",
            "https://broker.example/?token=x",
            "https://broker.example/#x",
        ] {
            assert!(Broker::from_context(&context(url)).is_err());
        }
        let broker =
            Broker::from_context(&context("https://broker.example")).expect("valid broker");
        assert!(!format!("{broker:?}").contains("private-lease"));
        let mut expired = context("https://broker.example");
        expired
            .env
            .insert("BCODE_AUTH_BROKER_EXPIRES_AT".into(), "1".into());
        assert!(Broker::from_context(&expired).is_err());
    }
    #[test]
    fn route_cannot_escape_and_poll_rejects_private_events_or_gaps() {
        for id in ["../leases", "x?token=y", "x/y", ""] {
            assert!(turn_path(id, "poll").is_err());
        }
        let page = wire::PollResponse {
            events: vec![wire::SequencedEvent {
                sequence: 2,
                event: model::ProviderTurnEvent::TurnStarted,
            }],
            next_sequence: 2,
            terminal: false,
        };
        assert!(page_events(page, 0).is_err());
        let page = wire::PollResponse {
            events: vec![wire::SequencedEvent {
                sequence: 1,
                event: model::ProviderTurnEvent::ProviderMetadata {
                    metadata: bcode_model::ProviderMetadata {
                        key: "private".into(),
                        value: "untrusted".into(),
                    },
                },
            }],
            next_sequence: 1,
            terminal: false,
        };
        assert!(page_events(page, 0).is_err());
    }
    #[test]
    fn normalized_request_preserves_tools_and_has_no_auth() {
        let mut request: model::ModelTurnRequest = serde_json::from_value(serde_json::json!({
            "session_id": "00000000-0000-0000-0000-000000000001", "turn_id": "test-turn",
            "model_id": "broker-scoped", "messages": [{"role": "user", "content": [{"type": "text", "text": "hello"}]}]
        })).expect("model request");
        request.provider_context = context("https://broker.example");
        let body = start_body(&request).expect("text accepted");
        let encoded = serde_json::to_string(&body).expect("body");
        assert!(!encoded.contains("private-lease"));
        assert!(!encoded.contains("provider_context"));
        assert!(encoded.contains("hello"));
        request.tools.push(model::ToolDefinition {
            name: "shell".to_owned(),
            description: "execute".to_owned(),
            input_schema: serde_json::json!({"type":"object"}),
        });
        let body = start_body(&request).expect("normalized tools accepted");
        assert_eq!(body.tools, request.tools);
        let remote: wire::StartRequest = serde_json::from_value(serde_json::json!({
            "scope_id": "test", "expires_at": now() + 60, "request_id": body.request_id,
            "messages": body.messages, "tools": body.tools,
            "tool_call_policy": body.tool_call_policy, "tool_schema_mode": body.tool_schema_mode,
            "max_output_tokens": body.max_output_tokens,
        }))
        .expect("exact gateway schema");
        assert!(remote.validate_public().is_ok());
        request.tools.clear();
        request.messages[0].role = model::MessageRole::Tool;
        assert!(start_body(&request).is_err());
    }
    #[test]
    fn tool_call_poll_and_result_continuation_round_trip() {
        let call = model::ToolCall {
            id: "call-1".to_owned(),
            name: "read".to_owned(),
            arguments: serde_json::json!({"path":"README.md"}),
        };
        let page = wire::PollResponse {
            events: vec![wire::SequencedEvent {
                sequence: 1,
                event: model::ProviderTurnEvent::ToolCallFinished { call: call.clone() },
            }],
            next_sequence: 1,
            terminal: false,
        };
        let (cursor, events) = page_events(page, 0).expect("tool event");
        assert_eq!(cursor, 1);
        assert!(
            matches!(&events[0], model::ProviderTurnEvent::ToolCallFinished { call: delivered } if delivered == &call)
        );
        let request: model::ModelTurnRequest = serde_json::from_value(serde_json::json!({
            "session_id": "00000000-0000-0000-0000-000000000001", "turn_id": "continuation",
            "model_id": "broker-scoped", "tools": [{"name":"read","description":"Read text","input_schema":{"type":"object"}}],
            "tool_call_policy": {"choice":{"mode":"tool","name":"read"}, "parallel":false},
            "tool_schema_mode":"permissive",
            "messages": [
                {"role":"assistant", "content":[{"type":"tool_call","call":call}]},
                {"role":"tool", "content":[{"type":"tool_result","result":{"call_id":"call-1","output":"file text","is_error":false,"content":[{"type":"text","text":"file text"}]}}]}
            ]
        })).expect("continuation");
        let body = start_body(&request).expect("tool result admitted");
        assert_eq!(body.messages, request.messages);
        assert_eq!(body.tool_call_policy, request.tool_call_policy);
        let encoded = serde_json::to_string(&body).expect("body");
        assert!(encoded.contains("call-1"));
        assert!(!encoded.contains("provider_context"));
    }
    #[test]
    fn start_reservations_are_unique_and_bounded() {
        let broker = Broker::from_context(&context("https://broker.example")).expect("broker");
        let mut state = State::default();
        state.reserve_start("start", now() + 60).expect("reserve");
        assert_eq!(
            state.reserve_start("start", now() + 60),
            Err("broker_start_outcome_unverified")
        );
        for index in 1..MAX_TURNS {
            state.turns.insert(format!("turn-{index}"), broker.clone());
        }
        assert_eq!(
            state.reserve_start("other", now() + 60),
            Err("broker_turn_capacity")
        );
    }
    fn shut_down(plugin: &AuthBrokerProviderPlugin) -> author::Result<()> {
        futures::executor::block_on(plugin.shutdown())
    }
    #[test]
    fn run_turn_validates_before_any_broker_request() {
        let mut request: model::ModelTurnRequest = serde_json::from_value(serde_json::json!({
            "session_id": "00000000-0000-0000-0000-000000000001", "turn_id": "test-turn",
            "model_id": "other", "messages": [{"role": "user", "content": [{"type": "text", "text": "hello"}]}]
        })).expect("model request");
        request.provider_context = context("https://broker.example");
        let plugin = AuthBrokerProviderPlugin::default();
        let error = |request: &model::ModelTurnRequest, cancelled: bool| {
            let cancellation = bmux_plugin_sdk::ServiceCancellation::new();
            if cancelled {
                cancellation.cancel();
            }
            let call = Call::detached();
            let turn = plugin.run_turn(
                &call,
                request.clone(),
                TurnEvents::new(|_| panic!("a refused turn emits nothing")),
                cancellation,
            );
            let refused =
                author::error_response(&futures::executor::block_on(turn).expect_err("rejected"));
            refused.error.expect("service error").code
        };
        assert_eq!(error(&request, false), "broker_model_must_be_scoped");
        request.model_id = "broker-scoped".into();
        assert_eq!(error(&request, true), "broker_cancelled");
        let state = plugin.state.lock().expect("state");
        let idle = state.starts.is_empty() && state.turns.is_empty();
        drop(state);
        assert!(idle);
    }
    #[test]
    fn subscription_auth_is_never_accepted() {
        let mut context = context("https://broker.example");
        context.auth = Some(model::ProviderAuthContext::default());
        assert!(Broker::from_context(&context).is_err());
    }
    #[test]
    fn poll_preserves_text_and_cursor() {
        let page = wire::PollResponse {
            events: vec![wire::SequencedEvent {
                sequence: 1,
                event: model::ProviderTurnEvent::TextDelta {
                    text: "hello".into(),
                },
            }],
            next_sequence: 1,
            terminal: false,
        };
        let (cursor, events) = page_events(page, 0).expect("page");
        assert_eq!(cursor, 1);
        assert!(
            matches!(&events[0], model::ProviderTurnEvent::TextDelta { text } if text == "hello")
        );
    }
}

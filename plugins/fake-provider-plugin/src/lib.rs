#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Fake model provider plugin for deterministic tests and smoke flows.

mod diagnostics;
#[cfg(test)]
mod xray_tests;

mod artifact_references;
pub mod auth;
mod compaction_control;
mod compaction_fixture;
mod judgement;
pub mod prompt_cache;
mod tool_arguments;
mod vision;
mod workers;

use bcode_model::contract::v1::ModelProvider;
use bcode_model::judgement::{provider_contract, verification_contract};
use bcode_model::{
    CompactContextRequest, CompactContextResponse, ContentBlock, ContextManagementCapabilities,
    ContextManagementCapabilitiesRequest, MessageRole, ModelCapability, ModelInfo, ModelList,
    ModelListRequest, ModelMessage, ModelTurnRequest, NativeWebSearchRequest,
    NativeWebSearchResponse, NativeWebSearchResult, ProviderCapabilities,
    ProviderCapabilitiesRequest, ProviderCapability, ProviderContextFormat, ProviderError,
    ProviderErrorCategory, ProviderTurnEvent, RunTurnResponse, StopReason, TokenUsage, ToolCall,
    ToolChoice, ValidateConfigRequest, ValidateConfigResponse,
};
use bcode_model_provider_runtime::ProviderOutputPositionAllocator;
use bcode_plugin_sdk::{InvocationHostPort, NestedServiceError, PluginError, activation};
use bcode_provider_auth_models::auth_contract;
use bmux_plugin_sdk::ServiceCancellation;
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

/// The turn's typed event stream to the host.
type TurnEvents = TypedServiceEventSink<ProviderTurnEvent>;

static FAKE_COMPACTION_STARTED: AtomicBool = AtomicBool::new(false);
static FAKE_COMPACTION_SUMMARY_STARTED: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "script-controls")]
static FAKE_COMPACTION_TEST_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));
static FAKE_COMPACTION_SUMMARY_SIGNALS: LazyLock<Mutex<BTreeSet<String>>> =
    LazyLock::new(|| Mutex::new(BTreeSet::new()));
#[cfg(feature = "script-controls")]
static FAKE_SCRIPT_WAITERS: LazyLock<Mutex<BTreeMap<String, BTreeSet<usize>>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));
#[cfg(feature = "script-controls")]
static FAKE_SCRIPT_PROGRESS: LazyLock<tokio::sync::watch::Sender<()>> =
    LazyLock::new(|| tokio::sync::watch::channel(()).0);
static FAKE_SCRIPT_GATES: LazyLock<(Mutex<BTreeSet<String>>, Condvar)> =
    LazyLock::new(|| (Mutex::new(BTreeSet::new()), Condvar::new()));

const FAKE_EVENT_SCRIPT_SETTING: &str = "fake_event_script";
/// A JSON array of event scripts, one per model request of a user turn: the request after the
/// user's message gets the first, and each request after a response that called tools the next.
const FAKE_EVENT_SCRIPT_TURNS_SETTING: &str = "fake_event_script_turns";
/// A JSON object of [`FAKE_EVENT_SCRIPT_TURNS_SETTING`] arrays selected by a marker in the
/// user's message (at most 32 markers; exactly one may match).
const FAKE_EVENT_SCRIPT_TURNS_BY_MARKER_SETTING: &str = "fake_event_script_turns_by_prompt_marker";
/// In a turn script, `{{last_tool_result:<JSON pointer>}}` inside a string becomes that value of
/// the turn's latest tool result that parses as JSON, so a scripted call can use what an earlier
/// one returned (a created id).
const LAST_TOOL_RESULT_PLACEHOLDER: &str = "{{last_tool_result:";

/// One deterministic fake-provider event script.
///
/// Passed as JSON in the `fake_event_script` provider setting. A turn rejects a script without
/// steps, with more than 1024 steps, or with an empty gate name.
///
/// The turn emits `TurnStarted` itself and stays open until a step emits `TurnFinished` or
/// `Cancelled`, or the call is cancelled. `fake_event_script` replays on every request, including
/// those returning a tool result. The cache models of [`prompt_cache`] ignore scripts except on
/// compaction requests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FakeProviderEventScript {
    /// Ordered provider events and release controls.
    pub steps: Vec<FakeProviderEventScriptStep>,
}

/// One event in a deterministic fake-provider script.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FakeProviderEventScriptStep {
    /// Optional process-local gate that must be released before this event is emitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<String>,
    /// Optional deterministic delay after gate release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay_ms: Option<u64>,
    /// Provider-neutral event emitted by this step.
    pub event: ProviderTurnEvent,
}

/// Release one process-local fake-provider script gate.
#[cfg(feature = "script-controls")]
pub fn release_fake_event_script_gate(gate: &str) {
    let (gates, ready) = &*FAKE_SCRIPT_GATES;
    if let Ok(mut gates) = gates.lock() {
        gates.insert(gate.to_owned());
        ready.notify_all();
    }
}

/// Whether a script has reached this test-owned gate (not a timing counter).
#[cfg(feature = "script-controls")]
#[must_use]
pub fn fake_event_script_gate_ready(gate: &str) -> bool {
    FAKE_SCRIPT_WAITERS
        .lock()
        .is_ok_and(|waiters| waiters.get(gate).is_some_and(|turns| !turns.is_empty()))
}

/// Wait for a script to acknowledge reaching a gate, including a prior acknowledgement.
/// The caller owns release and cleanup of the uniquely named gate.
///
/// # Panics
/// Panics if the process-global readiness notification channel closes unexpectedly.
#[cfg(feature = "script-controls")]
pub async fn wait_for_fake_event_script_gate_ready(gate: &str) {
    wait_for_fake_event_script_gate_members(gate, 1).await;
}

/// Wait until distinct provider turns have acknowledged the held gate.
/// Repeated steps in one turn do not count as additional members.
///
/// # Panics
/// Panics if the process-global notification channel closes unexpectedly.
#[cfg(feature = "script-controls")]
pub async fn wait_for_fake_event_script_gate_members(gate: &str, count: usize) {
    let mut progress = FAKE_SCRIPT_PROGRESS.subscribe();
    loop {
        if FAKE_SCRIPT_WAITERS
            .lock()
            .is_ok_and(|waiters| waiters.get(gate).map_or(0, BTreeSet::len) >= count)
        {
            return;
        }
        progress.changed().await.expect("static gate observer");
    }
}

/// Forget the readiness handshake for one test-owned gate.
#[cfg(feature = "script-controls")]
pub fn forget_fake_event_script_gate_ready(gate: &str) {
    if let Ok(mut waiters) = FAKE_SCRIPT_WAITERS.lock() {
        waiters.remove(gate);
    }
}

/// Reset every process-local fake-provider script gate.
///
/// Released gates hold again. Readiness acknowledgements are kept; see
/// [`forget_fake_event_script_gate_ready`].
#[cfg(feature = "script-controls")]
pub fn reset_fake_event_script_gates() {
    let (gates, _) = &*FAKE_SCRIPT_GATES;
    if let Ok(mut gates) = gates.lock() {
        gates.clear();
    }
}
static FAKE_MANAGED_COMPACTION_EMITTED: AtomicBool = AtomicBool::new(false);
static FAKE_LAST_PARALLEL_TOOL_POLICY: AtomicBool = AtomicBool::new(false);

/// Acquire exclusive access to process-wide fake compaction test signals.
#[cfg(feature = "script-controls")]
pub async fn fake_compaction_test_guard() -> tokio::sync::MutexGuard<'static, ()> {
    FAKE_COMPACTION_TEST_LOCK.lock().await
}

/// Reset the unkeyed signals used by static runtime tests: provider-compaction start,
/// compaction-summary start, managed compaction emission, and the last parallel tool-call policy.
#[cfg(feature = "script-controls")]
pub fn reset_fake_compaction_started() {
    FAKE_COMPACTION_STARTED.store(false, Ordering::Release);
    FAKE_COMPACTION_SUMMARY_STARTED.store(false, Ordering::Release);
    FAKE_MANAGED_COMPACTION_EMITTED.store(false, Ordering::Release);
    FAKE_LAST_PARALLEL_TOOL_POLICY.store(false, Ordering::Release);
}

/// Reset the compaction-summary signal for one test-owned key.
#[cfg(feature = "script-controls")]
pub fn reset_fake_compaction_summary_signal(key: &str) {
    FAKE_COMPACTION_SUMMARY_SIGNALS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(key);
}

/// Return whether a keyed fake compaction-summary model turn has started.
///
/// The key is the value of that turn's `fake_compaction_summary_signal` provider setting.
#[cfg(feature = "script-controls")]
#[must_use]
pub fn fake_compaction_summary_signal_started(key: &str) -> bool {
    FAKE_COMPACTION_SUMMARY_SIGNALS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(key)
}

/// Return the last provider-visible parallel tool-call policy observed by the fake adapter.
///
/// `true` only when that request explicitly enabled parallel calls. Requests that fail request
/// validation or credential persistence, and turns served by the cache simulator, are not
/// observed; a request refused for `fake_expected_parallel_tool_policy` is.
#[cfg(feature = "script-controls")]
#[must_use]
pub fn fake_last_parallel_tool_policy() -> bool {
    FAKE_LAST_PARALLEL_TOOL_POLICY.load(Ordering::Acquire)
}

/// Return whether fake provider-managed compaction was emitted.
#[cfg(feature = "script-controls")]
#[must_use]
pub fn fake_managed_compaction_emitted() -> bool {
    FAKE_MANAGED_COMPACTION_EMITTED.load(Ordering::Acquire)
}

/// Return whether a fake compaction-summary model turn has started.
#[cfg(feature = "script-controls")]
#[must_use]
pub fn fake_compaction_summary_started() -> bool {
    FAKE_COMPACTION_SUMMARY_STARTED.load(Ordering::Acquire)
}

/// Return whether a fake provider-native compaction call has started.
#[cfg(feature = "script-controls")]
#[must_use]
pub fn fake_compaction_started() -> bool {
    FAKE_COMPACTION_STARTED.load(Ordering::Acquire)
}

/// Deterministic fake model provider.
#[derive(Default)]
pub struct FakeProviderPlugin {
    state: Mutex<FakeProviderState>,
    cache: prompt_cache::CacheStore,
}

/// Provider ID the fake plugin registers for host credential-custody tests.
pub const FAKE_AUTH_PROVIDER_ID: &str = "fake";
/// Auth method ID the fake plugin registers; profiles must use this scheme.
pub const FAKE_AUTH_METHOD_ID: &str = "fake_token";
/// Provider setting that asks a turn to persist a refreshed credential via the host bridge.
///
/// The value becomes the new `access_token`. The turn errors when the request has no auth
/// profile or the host bridge is missing or rejects the update, so hosts can prove refresh
/// persistence works end to end.
pub const FAKE_PERSIST_REFRESHED_TOKEN_SETTING: &str = "fake_persist_refreshed_access_token";

impl Plugin for FakeProviderPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn ModelProvider>()
            .provide::<dyn provider_contract::v1::JudgementModelProvider>()
            .provide::<dyn verification_contract::v1::JudgementVerification>()
            .provide::<dyn auth_contract::v1::Auth>()
            .extend::<activation::point::Point>();
    }

    async fn deactivate(&self, _cx: &mut author::Deactivation) -> author::Result<()> {
        self.shutdown_workers()
            .await
            .map_err(|error| author::Error::failed(error.message()))
    }
}

/// The provider's authentication method, contributed when the plugin activates.
impl activation::point::Behavior for FakeProviderPlugin {
    fn contributions(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<activation::ActivationContributions>> + Send {
        std::future::ready(activation::contributions(&[], &[fake_auth_contribution()]))
    }
}

fn fake_auth_contribution() -> bcode_provider_auth_models::AuthProviderContribution {
    use bcode_provider_auth_models::{
        AUTH_PROVIDER_CONTRIBUTION_SCHEMA_VERSION, AuthCredentialStorage, AuthMethodContribution,
        AuthProviderContribution,
    };

    AuthProviderContribution {
        purpose: bcode_provider_auth_models::AuthProviderPurpose::Bcode,
        external_sources: Vec::new(),
        schema_version: AUTH_PROVIDER_CONTRIBUTION_SCHEMA_VERSION,
        provider_id: FAKE_AUTH_PROVIDER_ID.to_owned(),
        display_name: "Fake provider".to_owned(),
        methods: vec![AuthMethodContribution::Interactive {
            method_id: FAKE_AUTH_METHOD_ID.to_owned(),
            display_name: "Fake token".to_owned(),
            credentials: ["access_token", "refresh_token", "expires_at"]
                .into_iter()
                .map(|credential_id| AuthCredentialStorage {
                    credential_id: credential_id.to_owned(),
                    storage_key: format!("FAKE_{}", credential_id.to_ascii_uppercase()),
                })
                .collect(),
            supports_revocation: false,
        }],
    }
}

/// Persist a refreshed credential in the host's custody.
///
/// Mirrors what a real provider does after rotating an OAuth token mid-turn: the plugin never
/// touches the vault; it submits canonical credential IDs and the host binds ownership.
async fn persist_fake_refreshed_token(
    host: &InvocationHostPort,
    request: &ModelTurnRequest,
    access_token: &str,
) -> Result<(), ProviderError> {
    use bcode_provider_auth_models::host_contract::client::{
        UpdateCredentialsEndpoint, UpdateCredentialsRequest,
    };
    let Some(profile) = request
        .provider_context
        .auth
        .as_ref()
        .and_then(|auth| auth.profile.as_deref())
    else {
        return Err(fake_persist_error(
            "refreshed credentials require an owned auth profile",
        ));
    };
    let update = UpdateCredentialsRequest {
        request: bcode_provider_auth_models::AuthCredentialUpdateRequest {
            schema_version: bcode_provider_auth_models::AUTH_CREDENTIAL_UPDATE_SCHEMA_VERSION,
            provider_id: FAKE_AUTH_PROVIDER_ID.to_owned(),
            profile: profile.to_owned(),
            credentials: BTreeMap::from([
                ("access_token".to_owned(), Some(access_token.to_owned())),
                (
                    "expires_at".to_owned(),
                    Some(u64::MAX.saturating_sub(1).to_string()),
                ),
            ]),
        },
    };
    match host.invoke::<UpdateCredentialsEndpoint>(&update).await {
        Ok(_) => Ok(()),
        Err(NestedServiceError::Failed { code, message }) => Err(fake_persist_error(format!(
            "host credential update failed ({code}): {message}"
        ))),
        Err(error) => Err(fake_persist_error(format!(
            "host credential update failed: {error}"
        ))),
    }
}

fn fake_persist_error(message: impl Into<String>) -> ProviderError {
    ProviderError {
        code: "token_refresh_persist_failed".to_owned(),
        category: ProviderErrorCategory::Auth,
        message: message.into(),
        retryable: false,
        provider_message: None,
        failure: None,
        request_id: None,
        diagnostic_context: BTreeMap::new(),
        sources: Vec::new(),
        retry: None,
    }
}

#[derive(Debug, Default)]
struct FakeProviderState {
    workers: Arc<workers::Workers>,
    next_turn: u64,
    tool_rounds_emitted: u64,
    tool_rounds_by_turn: BTreeMap<String, u64>,
    /// Turns whose `run_turn` call is still streaming, so instance shutdown can cancel them.
    turns: BTreeMap<u64, FakeTurn>,
    /// Values of `fake_context_overflow_once` that already overflowed.
    overflow_emitted: BTreeSet<String>,
    max_tokens_by_turn: BTreeSet<String>,
}

#[derive(Debug)]
struct FakeTurnEvents {
    queue: VecDeque<ProviderTurnEvent>,
    usage: TokenUsage,
    terminal: bool,
    /// The turn's call, waiting for the next event.
    consumer: Option<Waker>,
}

impl Default for FakeTurnEvents {
    fn default() -> Self {
        Self {
            queue: VecDeque::new(),
            // The local fake has no billable work before its first reported usage.
            usage: TokenUsage {
                input_tokens: Some(0),
                output_tokens: Some(0),
                total_tokens: Some(0),
                ..TokenUsage::default()
            },
            terminal: false,
            consumer: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct FakeTurn {
    workers: Arc<workers::Workers>,
    events: Arc<Mutex<FakeTurnEvents>>,
    cancelled: Arc<AtomicBool>,
}

impl FakeTurn {
    fn spawn_worker(&self, work: impl FnOnce(Self) + Send + 'static) {
        let turn = self.clone();
        if !self.workers.spawn(move || work(turn)) {
            self.cancel();
        }
    }

    fn delay(&self, duration: Duration) -> bool {
        let start = std::time::Instant::now();
        while let Some(remaining) = duration.checked_sub(start.elapsed()) {
            if self.is_cancelled() {
                return false;
            }
            std::thread::sleep(remaining.min(Duration::from_millis(10)));
        }
        !self.is_cancelled()
    }

    /// Keep the turn open while a regular file exists at `hold`; `false` when cancelled first.
    fn hold(&self, hold: &std::path::Path) -> bool {
        loop {
            if self.is_cancelled() {
                return false;
            }
            // Do not follow a symlink planted at the hold path.
            if !std::fs::symlink_metadata(hold).is_ok_and(|metadata| metadata.is_file()) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn push(&self, event: ProviderTurnEvent) {
        let Ok(mut events) = self.events.lock() else {
            return;
        };
        if events.terminal || self.is_cancelled() {
            return;
        }
        if let ProviderTurnEvent::Usage { usage } = &event {
            events.usage = usage.clone();
        }
        if matches!(&event, ProviderTurnEvent::TurnFinished { .. }) {
            events.terminal = true;
        }
        events.queue.push_back(event);
        let consumer = events.consumer.take();
        drop(events);
        if let Some(consumer) = consumer {
            consumer.wake();
        }
    }

    /// Take the produced events, or wait for the next one.
    fn poll_events(&self, cx: &Context<'_>) -> Poll<Vec<ProviderTurnEvent>> {
        let mut events = self
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if events.queue.is_empty() {
            events.consumer = Some(cx.waker().clone());
            return Poll::Pending;
        }
        Poll::Ready(events.queue.drain(..).collect())
    }

    fn drain(&self) -> Vec<ProviderTurnEvent> {
        self.events.lock().map_or_else(
            |_| Vec::new(),
            |mut events| events.queue.drain(..).collect(),
        )
    }

    /// The request's cumulative usage, final once the turn is terminal.
    fn usage(&self) -> TokenUsage {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .usage
            .clone()
    }

    fn cancel(&self) {
        if let Ok(mut events) = self.events.lock() {
            self.cancelled.store(true, Ordering::SeqCst);
            if events.terminal {
                return;
            }
            // The same lock fences every worker push. Once cancelled, no later fake
            // output or billing can be produced; report this request's final cumulative
            // usage, including known zero when work never reached a usage report.
            events.terminal = true;
            let usage = events.usage.clone();
            events.queue.push_back(ProviderTurnEvent::Usage { usage });
            events.queue.push_back(ProviderTurnEvent::Cancelled);
            events.queue.push_back(ProviderTurnEvent::TurnFinished {
                stop_reason: StopReason::Cancelled,
            });
            let consumer = events.consumer.take();
            drop(events);
            if let Some(consumer) = consumer {
                consumer.wake();
            }
        }
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

fn configured_structured_output_execution(
    settings: &BTreeMap<String, String>,
) -> bcode_model::CapabilityExecution {
    if settings
        .get("fake_structured_output_execution")
        .is_some_and(|value| value == "tool_free_provider_round")
    {
        bcode_model::CapabilityExecution::ToolFreeProviderRound
    } else {
        bcode_model::CapabilityExecution::Direct
    }
}

impl FakeProviderPlugin {
    async fn shutdown_workers(&self) -> Result<(), PluginError> {
        let workers = {
            let state = self
                .state
                .lock()
                .map_err(|_| PluginError::failed("fake provider state unavailable"))?;
            state.workers.close();
            for turn in state.turns.values() {
                turn.cancel();
            }
            Arc::clone(&state.workers)
        };
        workers.drain().await
    }

    /// Run blocking `work` on one of this instance's workers; `None` when no worker is admitted
    /// (as once it is shutting down) or `work` ends without a result.
    async fn on_worker<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Option<T> {
        let workers = Arc::clone(&self.state.lock().ok()?.workers);
        let (done, result) = tokio::sync::oneshot::channel();
        let admitted = workers.spawn(move || {
            let _ = done.send(work());
        });
        if !admitted {
            return None;
        }
        result.await.ok()
    }

    fn model_list(request: &ModelListRequest) -> ModelList {
        let has_context_window = request
            .provider_context
            .settings
            .get("fake_unknown_context_window")
            .is_none_or(|value| value != "true");
        let subset_reasoning = request
            .provider_context
            .settings
            .get("fake_reasoning_subset")
            .is_some_and(|value| value == "true");
        let structured_output_execution =
            configured_structured_output_execution(&request.provider_context.settings);
        let mut list = models(
            has_context_window,
            subset_reasoning,
            structured_output_execution,
        );
        let mut panel_model = list.models[0].clone();
        panel_model.model_id = vision::MODEL.to_string();
        panel_model.display_name = "Fake Vision Panels (generated fixtures only)".to_string();
        panel_model.is_default = false;
        panel_model.max_image_input_base64_bytes = Some(1024 * 1024);
        vision::support(&mut panel_model.feature_support);
        list.models.push(panel_model);
        let mut reference_model = list.models[0].clone();
        artifact_references::MODEL.clone_into(&mut reference_model.model_id);
        "Fake Tool Artifact References (metadata only)"
            .clone_into(&mut reference_model.display_name);
        reference_model.is_default = false;
        artifact_references::support(&mut reference_model.feature_support);
        list.models.push(reference_model);
        // The fake provider is catalog-unmapped, so it must honor the selected model itself:
        // the host takes the listing's default as the request target.
        if let Some(selected) = request
            .selected_model_id
            .as_deref()
            .filter(|selected| list.models.iter().any(|model| model.model_id == *selected))
        {
            for model in &mut list.models {
                model.is_default = model.model_id == selected;
            }
        }
        if request
            .provider_context
            .settings
            .get("fake_compaction_fixture")
            .is_some_and(|value| value == "progressive-v1")
        {
            // Opt-in capacity fixture: immutable defaults for cache conformance stay unchanged.
            for model in &mut list.models {
                model.max_output_tokens = Some(16_000);
            }
        }
        list
    }

    async fn compact(
        &self,
        request: &CompactContextRequest,
    ) -> author::Result<CompactContextResponse> {
        FAKE_COMPACTION_STARTED.store(true, Ordering::Release);
        if let Some(delay_ms) = request
            .provider_context
            .settings
            .get("fake_compaction_delay_ms")
            .and_then(|value| value.parse::<u64>().ok())
        {
            self.on_worker(move || std::thread::sleep(Duration::from_millis(delay_ms)))
                .await;
        }
        if request
            .provider_context
            .settings
            .get("fake_compaction_failure")
            .is_some_and(|value| value == "true")
        {
            return Err(author::Error::service(
                "fake_compaction_failed",
                "requested fake failure",
            ));
        }
        let opaque = ModelMessage {
            role: MessageRole::Assistant,
            content: vec![ContentBlock::ProviderExtension {
                value: serde_json::json!({
                    "type": "fake_compaction",
                    "message_count": request.messages.len(),
                }),
            }],
        };
        Ok(CompactContextResponse {
            messages: vec![opaque],
            context_format: fake_context_format(),
        })
    }

    fn provider_capabilities(request: &ProviderCapabilitiesRequest) -> ProviderCapabilities {
        let execution = configured_structured_output_execution(&request.provider_context.settings);
        let mut response = capabilities(execution);
        if request.selected_model_id.as_deref() == Some(vision::MODEL) {
            vision::support(&mut response.feature_support);
        }
        if request.selected_model_id.as_deref() == Some(artifact_references::MODEL) {
            artifact_references::support(&mut response.feature_support);
        }
        response
    }

    /// Serve a cache-model turn through the deterministic prompt-cache simulator.
    fn begin_cache_model_turn(
        &self,
        profile: &bcode_prompt_cache::simulation::PromptCacheSimulatorProfile,
        request: &ModelTurnRequest,
        root: Option<&std::path::Path>,
    ) -> (u64, FakeTurn) {
        if let Err(error) = prompt_cache::validate(profile, request) {
            return self.begin_error_turn(error);
        }
        let (turn_key, turn) = self.register_turn();
        turn.push(ProviderTurnEvent::TurnStarted);
        prompt_cache::serve_turn(
            profile,
            request,
            &|event| turn.push(event),
            &self.cache,
            root,
        );
        (turn_key, turn)
    }

    /// Allocate a live turn bound to this instance's workers and register it for shutdown.
    fn register_turn(&self) -> (u64, FakeTurn) {
        let mut state = self
            .state
            .lock()
            .expect("fake provider state lock should not be poisoned");
        state.next_turn += 1;
        let turn_key = state.next_turn;
        let turn = FakeTurn {
            workers: Arc::clone(&state.workers),
            ..FakeTurn::default()
        };
        state.turns.insert(turn_key, turn.clone());
        drop(state);
        (turn_key, turn)
    }

    /// Allocate a turn that has already failed with `error`.
    fn begin_error_turn(&self, error: ProviderError) -> (u64, FakeTurn) {
        let (turn_key, turn) = self.register_turn();
        turn.push(ProviderTurnEvent::TurnStarted);
        turn.push(ProviderTurnEvent::Error { error });
        turn.push(ProviderTurnEvent::TurnFinished {
            stop_reason: StopReason::Error,
        });
        (turn_key, turn)
    }

    /// Admit one turn and start producing its events.
    ///
    /// Returns the registered turn key and its event queue, or a service error when the request
    /// cannot be admitted at all. Provider-level failures become an already-terminal turn.
    #[allow(clippy::too_many_lines)]
    async fn begin_turn(
        &self,
        host: &InvocationHostPort,
        state_root: Option<&std::path::Path>,
        request: &ModelTurnRequest,
    ) -> author::Result<(u64, FakeTurn)> {
        if bcode_xray::CaptureContext::current()
            .is_some_and(|context| context.deep_capture_active())
        {
            diagnostics::record(
                "adapted_request",
                &serde_json::json!({
                    "model_id": request.model_id, "system_prompt": request.system_prompt,
                    "messages": request.messages, "tools": request.tools,
                    "parameters": request.parameters, "structured_output": request.structured_output,
                    "tool_call_policy": request.tool_call_policy, "prompt_cache": request.prompt_cache
                }),
            );
        }
        if let Err(error) = compaction_control::capture_context(request) {
            return Err(author::Error::service("fake_context_capture_failed", error));
        }
        if let Some(error) = validate_fake_request(request) {
            return Ok(self.begin_error_turn(error));
        }
        if let Some(access_token) = request
            .provider_context
            .settings
            .get(FAKE_PERSIST_REFRESHED_TOKEN_SETTING)
        {
            let persisted = persist_fake_refreshed_token(host, request, access_token).await;
            if let Err(error) = persisted {
                return Ok(self.begin_error_turn(error));
            }
        }
        if let Some(profile) = prompt_cache::profile_for(&request.model_id)
            && request
                .metadata
                .get("bcode_request_kind")
                .is_none_or(|kind| kind != "compaction")
        {
            return Ok(self.begin_cache_model_turn(&profile, request, state_root));
        }
        if let Some(error) = validate_fake_parallel_tool_policy(request) {
            return Err(error);
        }
        let event_script = fake_event_script(request)
            .map_err(|message| author::Error::service("invalid_fake_event_script", message))?;
        let is_compaction_request = request
            .metadata
            .get("bcode_request_kind")
            .is_some_and(|kind| kind == "compaction");
        if is_compaction_request {
            mark_fake_compaction_summary_started(request);
        }
        let mut state = self
            .state
            .lock()
            .expect("fake provider state lock should not be poisoned");
        state.next_turn += 1;
        let turn_key = state.next_turn;
        let request_input_tokens = fake_request_input_tokens(request);
        let user_text = last_user_text(&request.messages);
        let tool_result = last_tool_result(&request.messages);
        let tool_call = repeated_fake_tool_call(&mut state, request, is_compaction_request)
            .or_else(|| {
                tool_result
                    .is_none()
                    .then(|| required_fake_tool_call(request, state.next_turn))
                    .flatten()
            })
            .or_else(|| {
                (!matches!(request.tool_call_policy.choice, ToolChoice::None))
                    .then(|| scripted_prompt_tool_call(request, state.next_turn))
                    .flatten()
            })
            .or_else(|| {
                (tool_result.is_none()
                    && !matches!(request.tool_call_policy.choice, ToolChoice::None))
                .then(|| fake_tool_call(&user_text, state.next_turn))
                .flatten()
            });
        let has_tool_result = tool_result.is_some();
        let text = echo_all_response(request, tool_result.as_deref(), &user_text)
            .unwrap_or_else(|| fake_response_text(request, tool_result.as_deref(), &user_text));
        let turn = FakeTurn {
            workers: Arc::clone(&state.workers),
            ..FakeTurn::default()
        };
        turn.push(ProviderTurnEvent::TurnStarted);
        emit_fake_managed_compaction(request, &turn);
        // Once for each distinct value, so a test can make a later turn overflow again.
        let emit_overflow = request
            .provider_context
            .settings
            .get("fake_context_overflow_once")
            .filter(|value| *value != "false")
            .is_some_and(|value| state.overflow_emitted.insert(value.clone()));
        let max_tokens_key = request.session_id.to_string();
        let emit_max_tokens = (request
            .provider_context
            .settings
            .get("fake_max_tokens_once")
            .is_some_and(|value| value == "true")
            || (request.structured_output.is_some()
                && request
                    .provider_context
                    .settings
                    .get("fake_max_tokens_structured_once")
                    .is_some_and(|value| value == "true")))
            && !is_compaction_request
            && !state.max_tokens_by_turn.contains(&max_tokens_key);
        if emit_max_tokens {
            state.max_tokens_by_turn.insert(max_tokens_key);
        }
        let forced_stop = if emit_overflow {
            Some(StopReason::Error)
        } else if emit_max_tokens {
            Some(StopReason::MaxTokens)
        } else {
            None
        };
        let configured_tool_call_count = fake_tool_call_count(request);
        let emit_malformed_tool_call = request
            .provider_context
            .settings
            .get("fake_malformed_tool_call")
            .is_some_and(|value| value == "true");
        state.turns.insert(turn_key, turn.clone());
        drop(state);
        dispatch_fake_turn(FakeTurnDispatch {
            turn: turn.clone(),
            request,
            event_script,
            forced_stop,
            configured_tool_call_count,
            emit_malformed_tool_call,
            has_tool_result,
            tool_call,
            text,
            request_input_tokens,
        });
        Ok((turn_key, turn))
    }

    /// Serve one complete turn over a push event stream.
    ///
    /// Admits the turn, then forwards produced events to the host until the turn reaches a
    /// terminal event or `cancellation` fires. The turn is released as this call unwinds.
    async fn serve_turn(
        &self,
        host: &InvocationHostPort,
        state_root: Option<&std::path::Path>,
        request: &ModelTurnRequest,
        events: &TurnEvents,
        cancellation: &ServiceCancellation,
    ) -> author::Result<RunTurnResponse> {
        let (turn_key, turn) = self.begin_turn(host, state_root, request).await?;
        let _release = ReleaseTurn {
            state: &self.state,
            turn_key,
            turn: &turn,
        };
        Ok(stream_fake_turn_events(&turn, cancellation, events).await)
    }
}

/// Forgets a served turn and stops its workers when its call ends, however it ends.
struct ReleaseTurn<'a> {
    state: &'a Mutex<FakeProviderState>,
    turn_key: u64,
    turn: &'a FakeTurn,
}

impl Drop for ReleaseTurn<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.state.lock() {
            state.turns.remove(&self.turn_key);
        }
        self.turn.cancel();
    }
}

struct FakeTurnDispatch<'a> {
    turn: FakeTurn,
    request: &'a ModelTurnRequest,
    event_script: Option<FakeProviderEventScript>,
    forced_stop: Option<StopReason>,
    configured_tool_call_count: usize,
    emit_malformed_tool_call: bool,
    has_tool_result: bool,
    tool_call: Option<ToolCall>,
    text: Result<String, ProviderError>,
    request_input_tokens: u64,
}

fn dispatch_fake_turn(dispatch: FakeTurnDispatch<'_>) {
    let FakeTurnDispatch {
        turn,
        request,
        event_script,
        forced_stop,
        configured_tool_call_count,
        emit_malformed_tool_call,
        has_tool_result,
        tool_call,
        text,
        request_input_tokens,
    } = dispatch;
    if compaction_control::enabled(request) {
        compaction_control::dispatch(request, turn, text, request_input_tokens);
    } else if let Some(script) = event_script {
        run_fake_event_script(&turn, script);
    } else if forced_stop == Some(StopReason::Error) {
        turn.push(ProviderTurnEvent::Error {
            error: ProviderError {
                code: "context_length_exceeded".to_string(),
                category: ProviderErrorCategory::ContextLength,
                message: "fake context overflow".to_string(),
                retryable: false,
                provider_message: None,
                failure: None,
                request_id: None,
                diagnostic_context: BTreeMap::new(),
                sources: Vec::new(),
                retry: None,
            },
        });
        turn.push(ProviderTurnEvent::TurnFinished {
            stop_reason: StopReason::Error,
        });
    } else if forced_stop == Some(StopReason::MaxTokens) {
        turn.push(ProviderTurnEvent::TextDelta {
            text: "fake partial output".to_owned(),
        });
        turn.push(ProviderTurnEvent::TurnFinished {
            stop_reason: StopReason::MaxTokens,
        });
    } else if finish_configured_fake_tool_conformance(
        &turn,
        request,
        configured_tool_call_count,
        emit_malformed_tool_call,
        has_tool_result,
    ) {
    } else if let Some(text) = last_user_text(&request.messages).strip_prefix("stream-reasoning ") {
        dispatch_fake_reasoning_turn(
            &turn,
            text.to_owned(),
            fake_stream_delta_delay(request),
            request_input_tokens,
        );
    } else if let Some(text) = last_user_text(&request.messages).strip_prefix("stream-text ") {
        dispatch_fake_streaming_text(
            &turn,
            text.to_owned(),
            fake_stream_delta_delay(request),
            request_input_tokens,
        );
    } else if let Some(tool_call) = tool_call {
        dispatch_fake_tool_turn(&turn, tool_call, fake_tool_delta_delay(request));
    } else {
        let text = if request
            .provider_context
            .settings
            .get("fake_echo_reasoning_effort")
            .is_some_and(|value| value == "true")
        {
            text.map(|text| {
                format!(
                    "{text} [reasoning_effort={}]",
                    request
                        .parameters
                        .reasoning_effort_value
                        .as_deref()
                        .unwrap_or("provider_default")
                )
            })
        } else {
            text
        };
        match fake_turn_pacing(request) {
            Ok(pacing) => finish_fake_text_response(&turn, text, pacing, request_input_tokens),
            Err(error) => finish_fake_text_response(&turn, Err(error), None, request_input_tokens),
        }
    }
}

// Provider-owned fixture routing; exact marker strings are matched only in current user text.
fn selected_event_script(request: &ModelTurnRequest) -> Result<Option<String>, String> {
    let Some(encoded) = request
        .provider_context
        .settings
        .get("fake_event_scripts_by_prompt_marker")
    else {
        return Ok(None);
    };
    if encoded.len() > 1_048_576 {
        return Err("fake script selector exceeds byte budget".into());
    }
    let scripts: BTreeMap<String, FakeProviderEventScript> = serde_json::from_str(encoded)
        .map_err(|_| "invalid fake prompt script selectors".to_owned())?;
    if scripts.is_empty()
        || scripts.len() > 32
        || scripts
            .keys()
            .any(|marker| marker.is_empty() || marker.len() > 256)
    {
        return Err("fake script selectors require 1 to 32 nonempty bounded markers".into());
    }
    let text = last_user_text(&request.messages);
    let mut matches = scripts
        .iter()
        .filter(|(marker, _)| text.contains(marker.as_str()));
    let Some((_, script)) = matches.next() else {
        return Ok(None);
    };
    if matches.next().is_some() {
        return Err("ambiguous fake prompt script selectors".into());
    }
    serde_json::to_string(script)
        .map(Some)
        .map_err(|_| "invalid fake prompt script".to_owned())
}

/// The script of [`FAKE_EVENT_SCRIPT_TURNS_BY_MARKER_SETTING`], or when that is not set of
/// [`FAKE_EVENT_SCRIPT_TURNS_SETTING`], for this request, if configured, matched and not
/// exhausted.
fn turn_event_script(request: &ModelTurnRequest) -> Result<Option<String>, String> {
    let settings = &request.provider_context.settings;
    let scripts: Vec<FakeProviderEventScript> = if let Some(encoded) =
        settings.get(FAKE_EVENT_SCRIPT_TURNS_BY_MARKER_SETTING)
    {
        if encoded.len() > 1_048_576 {
            return Err("fake script turns exceed byte budget".into());
        }
        let by_marker: BTreeMap<String, Vec<FakeProviderEventScript>> =
            serde_json::from_str(encoded)
                .map_err(|error| format!("invalid fake script turns by marker: {error}"))?;
        if by_marker.len() > 32 || by_marker.keys().any(String::is_empty) {
            return Err("fake script turn selectors require at most 32 nonempty markers".into());
        }
        let text = last_user_text(&request.messages);
        let mut matches = by_marker
            .into_iter()
            .filter(|(marker, _)| text.contains(marker.as_str()));
        let Some((_, scripts)) = matches.next() else {
            return Ok(None);
        };
        if matches.next().is_some() {
            return Err("ambiguous fake script turn selectors".into());
        }
        scripts
    } else {
        let Some(encoded) = settings.get(FAKE_EVENT_SCRIPT_TURNS_SETTING) else {
            return Ok(None);
        };
        if encoded.len() > 1_048_576 {
            return Err("fake script turns exceed byte budget".into());
        }
        serde_json::from_str(encoded)
            .map_err(|error| format!("invalid fake script turns: {error}"))?
    };
    // Each earlier request of the turn ended in tool calls; hosts may split one response into
    // several assistant messages, so count the messages carrying calls.
    let index = request
        .messages
        .iter()
        .rev()
        .take_while(|message| message.role != MessageRole::User)
        .filter(|message| {
            message.role == MessageRole::Assistant
                && message
                    .content
                    .iter()
                    .any(|block| matches!(block, ContentBlock::ToolCall { .. }))
        })
        .count();
    scripts
        .get(index)
        .map(|script| {
            serde_json::to_string(script)
                .map(|encoded| with_last_tool_result(&encoded, &request.messages))
                .map_err(|error| error.to_string())
        })
        .transpose()
}

/// `encoded` with every [`LAST_TOOL_RESULT_PLACEHOLDER`] replaced by the value its JSON pointer
/// names in the turn's latest tool result that parses as JSON (empty when there is no such result
/// or the pointer names nothing in it).
fn with_last_tool_result(encoded: &str, messages: &[ModelMessage]) -> String {
    if !encoded.contains(LAST_TOOL_RESULT_PLACEHOLDER) {
        return encoded.to_owned();
    }
    let latest: Option<serde_json::Value> = messages
        .iter()
        .rev()
        .take_while(|message| message.role != MessageRole::User)
        .filter(|message| message.role == MessageRole::Tool)
        .flat_map(|message| message.content.iter().rev())
        .find_map(|block| match block {
            ContentBlock::ToolResult { result } => serde_json::from_str(&result.output).ok(),
            _ => None,
        });
    let mut out = String::new();
    let mut rest = encoded;
    while let Some(start) = rest.find(LAST_TOOL_RESULT_PLACEHOLDER) {
        out.push_str(&rest[..start]);
        let after = &rest[start + LAST_TOOL_RESULT_PLACEHOLDER.len()..];
        let Some(end) = after.find("}}") else {
            out.push_str(&rest[start..]);
            return out;
        };
        let pointer = &after[..end];
        let value = latest
            .as_ref()
            .and_then(|value| value.pointer(pointer))
            .map_or_default(|value| match value {
                serde_json::Value::String(text) => text.clone(),
                other => other.to_string(),
            });
        // The placeholder sits inside a JSON string of the encoded script.
        let escaped = serde_json::to_string(&value).unwrap_or_default();
        let inner = escaped
            .strip_prefix('"')
            .and_then(|escaped| escaped.strip_suffix('"'))
            .unwrap_or_default();
        out.push_str(inner);
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    out
}

fn fake_event_script(
    request: &ModelTurnRequest,
) -> Result<Option<FakeProviderEventScript>, String> {
    let selected = match turn_event_script(request)? {
        Some(script) => Some(script),
        None => selected_event_script(request)?,
    };
    let Some(encoded) = selected.as_ref().or_else(|| {
        request
            .provider_context
            .settings
            .get(FAKE_EVENT_SCRIPT_SETTING)
    }) else {
        return Ok(None);
    };
    let script = serde_json::from_str::<FakeProviderEventScript>(encoded)
        .map_err(|error| error.to_string())?;
    if script.steps.is_empty() {
        return Err("fake event script must contain at least one step".to_owned());
    }
    if script.steps.len() > 1_024 {
        return Err("fake event script exceeds 1024 steps".to_owned());
    }
    if script
        .steps
        .iter()
        .any(|step| step.gate.as_ref().is_some_and(String::is_empty))
    {
        return Err("fake event script gates must not be empty".to_owned());
    }
    if selected.is_some() && script_dispatch_observed(request, &script) {
        return Ok(None);
    }
    Ok(Some(script))
}

fn script_dispatch_observed(request: &ModelTurnRequest, script: &FakeProviderEventScript) -> bool {
    // Scope acknowledgements to the current user activation, with exact provider
    // request identities. A matching result alone is not evidence that this
    // script's call was dispatched. Stateless recognition keeps exact retries
    // deterministic and never consumes a later user activation's script.
    let current = || {
        request
            .messages
            .iter()
            .rev()
            .take_while(|message| message.role != MessageRole::User)
    };
    script.steps.iter().any(|step| {
        let ProviderTurnEvent::ToolCallFinished { call } = &step.event else { return false; };
        let dispatched = current().filter(|message| message.role == MessageRole::Assistant)
            .flat_map(|message| &message.content)
            .any(|block| matches!(block, ContentBlock::ToolCall { call: actual } if actual == call));
        let acknowledged = current().filter(|message| message.role == MessageRole::Tool)
            .flat_map(|message| &message.content)
            .any(|block| matches!(block, ContentBlock::ToolResult { result } if result.call_id == call.id));
        dispatched && acknowledged
    })
}

fn run_fake_event_script(turn: &FakeTurn, script: FakeProviderEventScript) {
    let controlled = script
        .steps
        .iter()
        .any(|step| step.gate.is_some() || step.delay_ms.is_some_and(|delay| delay > 0));
    if controlled {
        turn.spawn_worker(move |turn| emit_fake_event_script(&turn, script));
    } else {
        emit_fake_event_script(turn, script);
    }
}

fn emit_fake_event_script(turn: &FakeTurn, script: FakeProviderEventScript) {
    for step in script.steps {
        if let Some(gate) = step.gate.as_deref()
            && !wait_for_fake_event_script_gate(turn, gate)
        {
            return;
        }
        if let Some(delay_ms) = step.delay_ms.filter(|delay| *delay > 0)
            && !turn.delay(Duration::from_millis(delay_ms))
        {
            return;
        }
        if turn.is_cancelled() {
            return;
        }
        turn.push(step.event);
    }
}

fn wait_for_fake_event_script_gate(turn: &FakeTurn, gate: &str) -> bool {
    #[cfg(feature = "script-controls")]
    if let Ok(mut waiters) = FAKE_SCRIPT_WAITERS.lock() {
        // Readiness is retained until explicit test cleanup; cap memory in non-test use.
        if waiters.len() < 256 {
            // The Arc remains alive while this turn is held; identity is unique among
            // concurrent gate participants, including cloned handles of the same turn.
            waiters
                .entry(gate.to_owned())
                .or_default()
                .insert(Arc::as_ptr(&turn.cancelled) as usize);
            FAKE_SCRIPT_PROGRESS.send_replace(());
        }
    }
    let (gates, ready) = &*FAKE_SCRIPT_GATES;
    let Ok(mut gates) = gates.lock() else {
        return false;
    };
    while !gates.contains(gate) {
        if turn.is_cancelled() {
            return false;
        }
        let Ok((next, _)) = ready.wait_timeout(gates, Duration::from_millis(10)) else {
            return false;
        };
        gates = next;
    }
    true
}

fn finish_fake_text_response(
    turn: &FakeTurn,
    text: Result<String, ProviderError>,
    pacing: Option<FakeTurnPacing>,
    request_input_tokens: u64,
) {
    let text = match text {
        Ok(text) => text,
        Err(error) => {
            turn.push(ProviderTurnEvent::Error { error });
            turn.push(ProviderTurnEvent::TurnFinished {
                stop_reason: StopReason::Error,
            });
            return;
        }
    };
    if let Some(pacing) = pacing {
        turn.spawn_worker(move |turn| {
            FakeTurnWorker {
                turn,
                text,
                pacing,
                request_input_tokens,
            }
            .run();
        });
    } else {
        finish_fake_turn(turn, text, request_input_tokens);
    }
}

struct FakeTurnWorker {
    turn: FakeTurn,
    text: String,
    pacing: FakeTurnPacing,
    request_input_tokens: u64,
}

impl FakeTurnWorker {
    fn run(self) {
        let proceed = match &self.pacing {
            FakeTurnPacing::Delay(delay) => self.turn.delay(*delay),
            FakeTurnPacing::Hold(hold) => self.turn.hold(hold),
        };
        if !proceed {
            return;
        }
        if !self.turn.is_cancelled() {
            finish_fake_turn(&self.turn, self.text, self.request_input_tokens);
        }
    }
}

fn configured_fake_compaction_summary(request: &ModelTurnRequest) -> Option<&str> {
    if request
        .metadata
        .get("bcode_request_kind")
        .is_none_or(|kind| kind != "compaction")
    {
        return None;
    }
    request
        .provider_context
        .settings
        .get("fake_compaction_summary")
        .map(String::as_str)
}

fn validate_fake_compaction_summary(summary: &str) -> Result<&str, ProviderError> {
    if summary.trim().is_empty() || summary.chars().take(901).count() > 900 {
        return Err(fake_structured_output_error(
            &"fake compaction summary must contain 1 to 900 characters of nonblank text",
        ));
    }
    Ok(summary)
}

// Deterministic simulation of the host's structured compaction protocol, not semantic LLM proof.
fn fake_compaction_synthesis(
    request: &ModelTurnRequest,
    prompt: &str,
) -> Result<String, ProviderError> {
    let prompt = if compaction_control::enabled(request) {
        compaction_control::source_prompt(prompt)
    } else {
        prompt
    };
    let response_format = request
        .structured_output
        .as_ref()
        .and_then(|output| output.schema.pointer("/properties/format/const"))
        .and_then(serde_json::Value::as_str);
    if response_format == Some("bcode.compaction.section-consolidation.v1")
        && request
            .provider_context
            .settings
            .get("fake_compaction_fixture")
            .is_none_or(|protocol| protocol == "scope-v1")
    {
        // Omitted sections preserve the host's accepted derived carry exactly.
        // A deterministic no-op is preferable to fabricating a replacement or
        // returning the incompatible legacy full-evidence envelope.
        return Ok(serde_json::json!({
            "format":"bcode.compaction.section-consolidation.v1", "sections":{}
        })
        .to_string());
    }
    if prompt.starts_with("Return only JSON with format bcode.compaction.section-consolidation.v1")
    {
        return compaction_fixture::consolidate_progressive_prompt(prompt)
            .or_else(|_| Ok(serde_json::json!({"format":"bcode.compaction.section-consolidation.v1", "sections":{}}).to_string()))
            .map_err(|error: String| fake_structured_output_error(&error));
    }
    if let Some(protocol) = request
        .provider_context
        .settings
        .get("fake_compaction_fixture")
    {
        return match protocol.as_str() {
            "scope-v1" | "progressive-v1" => compaction_fixture::synthesize_progressive(prompt),
            _ => Err("unsupported fake compaction fixture protocol".into()),
        }
        .map_err(|error| fake_structured_output_error(&error));
    }
    // Current full-section replacement is selected by the host's response
    // schema, never by protocol names inside untrusted source records. The host
    // retains unchanged canonical scope; this simulation introduces no new scope.
    if response_format == Some("bcode.compaction.section-update.v2") {
        let carried_task = prompt_cache::profile_for(&request.model_id).and_then(|_| {
            let prior = prompt
                .split_once("Prior structured synthesis: ")
                .and_then(|(_, rest)| rest.split_once("\n\nSource fragments (JSON lines):"))
                .and_then(|(value, _)| serde_json::from_str::<serde_json::Value>(value).ok())
                .unwrap_or_else(|| serde_json::json!({}));
            prompt_cache::compact_read_task(prompt, &prior)
        });
        let continuation = configured_fake_compaction_summary(request)
            .or(carried_task.as_deref())
            .unwrap_or("Deterministic fake-provider compaction simulation.");
        if configured_fake_compaction_summary(request).is_some() {
            validate_fake_compaction_summary(continuation)?;
        }
        return Ok(serde_json::json!({
            "format":"bcode.compaction.section-update.v2",
            "current_scope":[], "reconciles":[], "supersedes_statements":[],
            "sections":{"background":continuation}
        })
        .to_string());
    }
    let prior = prompt
        .split_once("Prior structured synthesis: ")
        .and_then(|(_, rest)| rest.split_once("\n\nSource fragments (JSON lines):"))
        .and_then(|(value, _)| serde_json::from_str::<serde_json::Value>(value).ok());
    let mut value = prior.unwrap_or_else(|| {
        serde_json::json!({
            "format": "bcode.compaction.scope.v2",
            "current_scope": [],
            "continuation": "Deterministic fake-provider compaction simulation."
        })
    });
    if let Some(summary) = configured_fake_compaction_summary(request) {
        validate_fake_compaction_summary(summary)?;
        value["continuation"] = serde_json::Value::String(summary.to_owned());
    } else if prompt_cache::profile_for(&request.model_id).is_some()
        && let Some(continuation) = prompt_cache::compact_read_task(prompt, &value)
    {
        value["continuation"] = serde_json::Value::String(continuation);
    } else if value["continuation"]
        .as_str()
        .is_none_or(|text| text.trim().is_empty())
    {
        value["continuation"] = serde_json::Value::String(
            "Deterministic fake-provider compaction simulation.".to_owned(),
        );
    }
    if prompt
        .split_once("Prior structured synthesis: ")
        .is_some_and(|(instructions, _)| instructions.contains("bcode.compaction.recollection.v1"))
    {
        value = serde_json::json!({"format":"bcode.compaction.recollection.v1", "sections":{"background":value["continuation"]}});
    }
    serde_json::to_string(&value).map_err(|error| fake_structured_output_error(&error))
}

fn fake_compaction_response(
    request: &ModelTurnRequest,
    user_text: &str,
) -> Option<Result<String, ProviderError>> {
    if request
        .metadata
        .get("bcode_request_kind")
        .is_some_and(|kind| kind == "compaction")
        && (user_text.contains("Prior structured synthesis:")
            || user_text.starts_with(
                "Return only JSON with format bcode.compaction.section-consolidation.v1",
            ))
    {
        return Some(fake_compaction_synthesis(request, user_text));
    }
    configured_fake_compaction_summary(request)
        .map(|summary| validate_fake_compaction_summary(summary).map(str::to_owned))
}

fn fake_media_fixture_response(
    request: &ModelTurnRequest,
    user_text: &str,
) -> Option<Result<String, ProviderError>> {
    if request.model_id == vision::MODEL {
        return Some(
            vision::answer(request, user_text)
                .map_err(|message| fake_structured_output_error(&message)),
        );
    }
    if request.model_id == artifact_references::MODEL && request.structured_output.is_none() {
        return artifact_references::acknowledgment(request).map(Ok);
    }
    None
}

fn fake_response_text(
    request: &ModelTurnRequest,
    tool_result: Option<&str>,
    user_text: &str,
) -> Result<String, ProviderError> {
    if let Some(response) = fake_compaction_response(request, user_text)
        .or_else(|| fake_media_fixture_response(request, user_text))
    {
        return response;
    }
    if let Some(result) = tool_result
        && !(request.structured_output.is_some()
            && request
                .provider_context
                .settings
                .get("fake_prompt_tool_directives")
                .is_some_and(|value| value == "true"))
    {
        return Ok(format!("fake tool result: {result}"));
    }
    let Some(structured) = request.structured_output.as_ref() else {
        if let Some(text) = compaction_control::amplified_source(request, user_text)? {
            return Ok(text);
        }
        return Ok(format!("fake: {user_text}"));
    };
    let malformed_mode = request
        .provider_context
        .settings
        .get("fake_malformed_structured_output")
        .map(String::as_str);
    if malformed_mode == Some("true")
        || (malformed_mode == Some("once")
            && !request
                .metadata
                .contains_key("bcode_structured_result_correction_attempt"))
    {
        return Ok("{malformed".to_string());
    }
    let value = if request
        .provider_context
        .settings
        .get("fake_prompt_tool_directives")
        .is_some_and(|value| value == "true")
        && let Some(value) = user_text
            .lines()
            .find_map(|line| line.strip_prefix("structured-result "))
    {
        scripted_structured_result(value, request)?
    } else if let Some(value) = configured_fake_structured_output(request, structured, user_text)? {
        return Ok(value);
    } else {
        fake_value_for_schema(&structured.schema, 0).ok_or_else(|| ProviderError {
            code: "unsupported_structured_output_schema".to_string(),
            category: ProviderErrorCategory::UnsupportedFeature,
            message: "fake provider cannot construct a value for the requested JSON schema"
                .to_string(),
            retryable: false,
            provider_message: None,
            failure: None,
            request_id: None,
            diagnostic_context: BTreeMap::new(),
            sources: Vec::new(),
            retry: None,
        })?
    };
    let validator =
        jsonschema::validator_for(&structured.schema).map_err(|error| ProviderError {
            code: "invalid_structured_output_schema".to_string(),
            category: ProviderErrorCategory::InvalidRequest,
            message: error.to_string(),
            retryable: false,
            provider_message: None,
            failure: None,
            request_id: None,
            diagnostic_context: BTreeMap::new(),
            sources: Vec::new(),
            retry: None,
        })?;
    if !validator.is_valid(&value) {
        return Err(ProviderError {
            code: "unsupported_structured_output_schema".to_string(),
            category: ProviderErrorCategory::UnsupportedFeature,
            message: "fake provider cannot satisfy the requested JSON schema".to_string(),
            retryable: false,
            provider_message: None,
            failure: None,
            request_id: None,
            diagnostic_context: BTreeMap::new(),
            sources: Vec::new(),
            retry: None,
        });
    }
    serde_json::to_string(&value).map_err(|error| ProviderError {
        code: "structured_output_encode_failed".to_string(),
        category: ProviderErrorCategory::ProviderInternal,
        message: error.to_string(),
        retryable: false,
        provider_message: None,
        failure: None,
        request_id: None,
        diagnostic_context: BTreeMap::new(),
        sources: Vec::new(),
        retry: None,
    })
}

fn fake_structured_output_error(error: &dyn std::fmt::Display) -> ProviderError {
    ProviderError {
        code: "invalid_fake_structured_output".to_string(),
        category: ProviderErrorCategory::InvalidRequest,
        message: error.to_string(),
        retryable: false,
        provider_message: None,
        failure: None,
        request_id: None,
        diagnostic_context: BTreeMap::new(),
        sources: Vec::new(),
        retry: None,
    }
}

/// Extract the structured JSON payload the host appended as the final `\n\n`-separated block.
fn structured_input_payload(user_text: &str) -> &str {
    user_text.rsplit("\n\n").next().unwrap_or(user_text).trim()
}

fn configured_matching_input(
    user_text: &str,
    schema: &serde_json::Value,
    flagship_lifecycle: bool,
) -> Result<serde_json::Value, ProviderError> {
    let input: serde_json::Value = serde_json::from_str(structured_input_payload(user_text))
        .map_err(|error| fake_structured_output_error(&error))?;
    if flagship_lifecycle {
        return flagship_lifecycle_output(&input, schema).ok_or_else(|| ProviderError {
            code: "no_matching_fake_structured_input".to_string(),
            category: ProviderErrorCategory::InvalidRequest,
            message:
                "fake provider found no flagship lifecycle value matching the requested JSON schema"
                    .to_string(),
            retryable: false,
            provider_message: None,
            failure: None,
            request_id: None,
            diagnostic_context: BTreeMap::new(),
            sources: Vec::new(),
            retry: None,
        });
    }
    let validator = jsonschema::validator_for(schema).map_err(|error| ProviderError {
        code: "invalid_fake_structured_schema".to_string(),
        category: ProviderErrorCategory::InvalidRequest,
        message: error.to_string(),
        retryable: false,
        provider_message: None,
        failure: None,
        request_id: None,
        diagnostic_context: BTreeMap::new(),
        sources: Vec::new(),
        retry: None,
    })?;
    find_matching_input_value(&input, &validator, 0).ok_or_else(|| ProviderError {
        code: "no_matching_fake_structured_input".to_string(),
        category: ProviderErrorCategory::InvalidRequest,
        message: "fake provider found no input value matching the requested JSON schema"
            .to_string(),
        retryable: false,
        provider_message: None,
        failure: None,
        request_id: None,
        diagnostic_context: BTreeMap::new(),
        sources: Vec::new(),
        retry: None,
    })
}

// This opt-in fixture checks tool evidence, never the filesystem or worker prose.
// Prior activations and error outputs cannot serve as a verification receipt.
fn current_tool_evidence(messages: &[ModelMessage], expected: &str) -> bool {
    messages
        .iter()
        .rev()
        .take_while(|message| message.role != MessageRole::User)
        .flat_map(|message| &message.content)
        .find_map(|block| match block {
            ContentBlock::ToolResult { result } => {
                Some(!result.is_error && exact_tool_evidence(&result.output, expected))
            }
            _ => None,
        })
        .unwrap_or(false)
}

// Recognize only a complete current reader footer whose digest authenticates the exact
// expected source (including its original trailing newline). Partial presentations fail.
fn exact_tool_evidence(output: &str, expected: &str) -> bool {
    output == expected || complete_reader_body(output).is_some_and(|body| body == expected)
}

fn complete_reader_body(output: &str) -> Option<&str> {
    use sha2::Digest as _;
    let (body, footer) = output.rsplit_once("\n\n[Source bytes: ")?;
    if body.contains("\n\n[Showing lines ") {
        return None;
    }
    [body.to_owned(), format!("{body}\n")]
        .iter()
        .any(|source| {
            footer
                == format!(
                    "{}; SHA-256: {}. Digest covers the entire file, not only displayed lines.]",
                    source.len(),
                    hex::encode(sha2::Sha256::digest(source.as_bytes()))
                )
        })
        .then_some(body)
}

fn apply_loop_tool_evidence(
    value: &mut serde_json::Value,
    messages: &[ModelMessage],
    expected: &str,
) {
    let verified = current_tool_evidence(messages, expected);
    value["condition_met"] = serde_json::json!(verified);
    value["external_blocker"] = serde_json::json!(if verified {
        "none"
    } else {
        "approval_required"
    });
    let evidence = if verified {
        "Current evaluation read the expected integrated verification receipt"
    } else {
        "Evaluation could not verify the receipt through its requested tool; inspect the failed or denied read and authorize recovery before retrying"
    };
    value["evidence"] = serde_json::json!([evidence]);
    value["summary"] = serde_json::json!(evidence);
}

fn scripted_contribution(schema: &serde_json::Value) -> Option<String> {
    (schema.get("type").and_then(serde_json::Value::as_str) == Some("string")).then(|| {
        serde_json::to_string("Scripted implementation contribution; inspect tool evidence")
            .expect("string JSON")
    })
}

fn configured_fake_structured_output(
    request: &ModelTurnRequest,
    structured: &bcode_model::StructuredOutputRequest,
    user_text: &str,
) -> Result<Option<String>, ProviderError> {
    let Some(configured) = request
        .provider_context
        .settings
        .get("fake_structured_output_json")
    else {
        return Ok(None);
    };
    let value = if configured == "flagship_lifecycle:" {
        configured_matching_input(user_text, &structured.schema, true)?
    } else if configured == "matching_input:" {
        configured_matching_input(user_text, &structured.schema, false)?
    } else if configured.starts_with("loop_until:") || configured.starts_with("loop_tool_evidence:")
    {
        let threshold = configured
            .strip_prefix("loop_until:")
            .map(str::parse::<u64>)
            .transpose()
            .map_err(|error| fake_structured_output_error(&error))?;
        let input: serde_json::Value = serde_json::from_str(structured_input_payload(user_text))
            .map_err(|error| fake_structured_output_error(&error))?;
        let Some(mut value) = find_object_with_fields(
            &input,
            &[
                "implementation_prompt",
                "stop_condition",
                "iteration",
                "max_iterations",
            ],
        )
        .cloned() else {
            return Ok(None);
        };
        if let Some(report) = scripted_contribution(&structured.schema) {
            return Ok(Some(report));
        }
        let evaluation = user_text.starts_with("Read-only loop completion evaluation.");
        let iteration = value
            .get("iteration")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_default();
        if evaluation {
            // The evaluator contract is closed and does not own initialization readiness.
            value.as_object_mut().unwrap().remove("planning_ready");
            if structured.schema["properties"].get("feedback").is_some() {
                value["feedback"] = serde_json::json!({"attempted_action":"scripted implementation", "made_progress":true, "next_action":"inspect and integrate remaining contributions"});
            }
            if let Some(expected) = configured.strip_prefix("loop_tool_evidence:") {
                apply_loop_tool_evidence(&mut value, &request.messages, expected);
            } else {
                value["condition_met"] =
                    serde_json::json!(iteration >= threshold.unwrap_or_default());
                value["evidence"] = serde_json::json!([format!("evaluated iteration {iteration}")]);
                value["summary"] = serde_json::json!(format!("iteration {iteration} evaluated"));
            }
        } else {
            value["iteration"] = serde_json::json!(iteration);
            value["condition_met"] = serde_json::json!(false);
            value["evidence"] = serde_json::json!([]);
            value["summary"] = serde_json::json!("");
        }
        value
    } else {
        configured
            .strip_prefix("echo_input:")
            .map_or_else(
                || serde_json::from_str(configured),
                |_| serde_json::from_str(structured_input_payload(user_text)),
            )
            .map_err(|error| fake_structured_output_error(&error))?
    };
    let validator =
        jsonschema::validator_for(&structured.schema).map_err(|error| ProviderError {
            code: "invalid_structured_output_schema".to_string(),
            category: ProviderErrorCategory::InvalidRequest,
            message: error.to_string(),
            retryable: false,
            provider_message: None,
            failure: None,
            request_id: None,
            diagnostic_context: BTreeMap::new(),
            sources: Vec::new(),
            retry: None,
        })?;
    if !validator.is_valid(&value) {
        return Ok(None);
    }
    serde_json::to_string(&value)
        .map(Some)
        .map_err(|error| ProviderError {
            code: "structured_output_encode_failed".to_string(),
            category: ProviderErrorCategory::ProviderInternal,
            message: error.to_string(),
            retryable: false,
            provider_message: None,
            failure: None,
            request_id: None,
            diagnostic_context: BTreeMap::new(),
            sources: Vec::new(),
            retry: None,
        })
}

fn flagship_lifecycle_output(
    input: &serde_json::Value,
    schema: &serde_json::Value,
) -> Option<serde_json::Value> {
    let validator = jsonschema::validator_for(schema).ok()?;
    if let Some(value) = find_matching_input_value(input, &validator, 0) {
        return Some(value);
    }
    let repeat = find_object_with_fields(input, &["iterations_completed", "value"])?;
    let retained = repeat.get("value")?;
    let state = retained.get("state").unwrap_or(retained).clone();
    for outcome in ["continue", "completed"] {
        let candidate = serde_json::json!({
            "version": 1,
            "outcome": outcome,
            "state": state,
        });
        if validator.is_valid(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn find_object_with_fields<'a>(
    value: &'a serde_json::Value,
    fields: &[&str],
) -> Option<&'a serde_json::Value> {
    if fields.iter().all(|field| value.get(*field).is_some()) {
        return Some(value);
    }
    match value {
        serde_json::Value::Array(values) => values
            .iter()
            .find_map(|value| find_object_with_fields(value, fields)),
        serde_json::Value::Object(values) => values
            .values()
            .find_map(|value| find_object_with_fields(value, fields)),
        _ => None,
    }
}

fn find_matching_input_value(
    value: &serde_json::Value,
    validator: &jsonschema::Validator,
    depth: usize,
) -> Option<serde_json::Value> {
    if depth > 32 {
        return None;
    }
    if validator.is_valid(value) {
        return Some(value.clone());
    }
    match value {
        serde_json::Value::Array(values) => values
            .iter()
            .find_map(|value| find_matching_input_value(value, validator, depth + 1)),
        serde_json::Value::Object(values) => values
            .values()
            .find_map(|value| find_matching_input_value(value, validator, depth + 1)),
        _ => None,
    }
}

fn fake_value_for_schema(schema: &serde_json::Value, depth: usize) -> Option<serde_json::Value> {
    if depth > 32 {
        return None;
    }
    if let Some(value) = schema.get("const") {
        return Some(value.clone());
    }
    if let Some(value) = schema
        .get("enum")
        .and_then(serde_json::Value::as_array)
        .and_then(|values| values.first())
    {
        return Some(value.clone());
    }
    for keyword in ["oneOf", "anyOf"] {
        if let Some(value) = schema
            .get(keyword)
            .and_then(serde_json::Value::as_array)
            .and_then(|variants| {
                variants
                    .iter()
                    .find_map(|variant| fake_value_for_schema(variant, depth + 1))
            })
        {
            return Some(value);
        }
    }
    if let Some(value) = schema.get("default") {
        return Some(value.clone());
    }
    let schema_type = schema
        .get("type")
        .and_then(|value| {
            value.as_str().or_else(|| {
                value
                    .as_array()
                    .and_then(|types| types.iter().find_map(serde_json::Value::as_str))
            })
        })
        .unwrap_or("null");
    match schema_type {
        "object" => fake_object_for_schema(schema, depth + 1),
        "array" => fake_array_for_schema(schema, depth + 1),
        "string" if schema.get("pattern").is_some() => None,
        "string" => {
            let length = schema
                .get("minLength")
                .and_then(serde_json::Value::as_u64)
                .and_then(|value| usize::try_from(value).ok())
                .unwrap_or_default();
            Some(serde_json::Value::String("x".repeat(length)))
        }
        "integer" => schema
            .get("minimum")
            .and_then(serde_json::Value::as_i64)
            .map_or_else(
                || Some(serde_json::json!(0)),
                |minimum| Some(serde_json::json!(minimum)),
            ),
        "number" => schema
            .get("minimum")
            .and_then(serde_json::Value::as_f64)
            .and_then(serde_json::Number::from_f64)
            .map_or_else(|| Some(serde_json::json!(0)), |number| Some(number.into())),
        "boolean" => Some(serde_json::Value::Bool(true)),
        "null" => Some(serde_json::Value::Null),
        _ => None,
    }
}

fn fake_object_for_schema(schema: &serde_json::Value, depth: usize) -> Option<serde_json::Value> {
    let properties = schema
        .get("properties")
        .and_then(serde_json::Value::as_object);
    let required = schema
        .get("required")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .map(serde_json::Value::as_str)
        .collect::<Option<Vec<_>>>()?;
    let mut object = serde_json::Map::new();
    for name in required {
        let property = properties?.get(name)?;
        object.insert(name.to_string(), fake_value_for_schema(property, depth)?);
    }
    Some(serde_json::Value::Object(object))
}

fn fake_array_for_schema(schema: &serde_json::Value, depth: usize) -> Option<serde_json::Value> {
    let length = schema
        .get("minItems")
        .and_then(serde_json::Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or_default();
    let item_schema = schema.get("items").unwrap_or(&serde_json::Value::Null);
    let mut values = Vec::with_capacity(length);
    for _ in 0..length {
        values.push(fake_value_for_schema(item_schema, depth)?);
    }
    Some(serde_json::Value::Array(values))
}

/// Detect model parameters this provider does not implement.
///
/// The guard exists to catch the host sending sampling parameters the provider never advertised.
/// Reasoning effort and summary are cleared before comparison, as is `max_output_tokens`, which
/// this provider reports in its model list and therefore must accept when the host resolves it
/// into a request.
fn unsupported_fake_sampling_parameters(
    parameters: &bcode_model::ModelParameters,
) -> Option<(&'static str, &'static str)> {
    let mut supported_parameters = parameters.clone();
    supported_parameters.reasoning_effort = None;
    supported_parameters.reasoning_effort_value = None;
    supported_parameters.reasoning_summary = None;
    supported_parameters.max_output_tokens = None;
    (supported_parameters != bcode_model::ModelParameters::default()).then_some((
        "fake_model_parameters_unsupported",
        "fake provider does not implement model sampling parameters",
    ))
}

fn unsupported_fake_error(code: &str, message: &str) -> ProviderError {
    ProviderError {
        code: code.to_owned(),
        category: ProviderErrorCategory::UnsupportedFeature,
        message: message.to_owned(),
        retryable: false,
        provider_message: None,
        failure: None,
        request_id: None,
        diagnostic_context: BTreeMap::new(),
        sources: Vec::new(),
        retry: None,
    }
}

fn carries_prompt_cache_hints(request: &ModelTurnRequest) -> bool {
    matches!(
        request.prompt_cache.mode,
        bcode_model::PromptCacheMode::Aggressive
    ) || request.prompt_cache.cache_system_prompt
        || request.prompt_cache.cache_tools
        || request.messages.iter().any(|message| {
            message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::CachePoint { .. }))
        })
}

fn has_direct_images(request: &ModelTurnRequest) -> bool {
    request
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .any(|block| matches!(block, ContentBlock::Image { .. }))
}

fn validate_fake_auth(request: &ModelTurnRequest) -> Option<ProviderError> {
    request
        .provider_context
        .settings
        .get("fake_expected_access_token")
        .filter(|expected| request.provider_context.env.get("FAKE_ACCESS_TOKEN") != Some(*expected))
        .map(|_| {
            unsupported_fake_error(
                "fake_auth_expectation_failed",
                "fake provider received unexpected credentials",
            )
        })
}

fn validate_fake_request(request: &ModelTurnRequest) -> Option<ProviderError> {
    if let Some(error) = validate_fake_auth(request) {
        return Some(error);
    }
    if let Some((code, message)) = unsupported_fake_sampling_parameters(&request.parameters) {
        return Some(unsupported_fake_error(code, message));
    }
    let unsupported = if carries_prompt_cache_hints(request)
        && !prompt_cache::is_cache_model(&request.model_id)
    {
        Some((
            "fake_prompt_cache_unsupported",
            "fake provider does not implement prompt caching",
        ))
    } else if request.conversation_reuse.mode.is_enabled()
        || request
            .conversation_reuse
            .previous_provider_response_id
            .is_some()
        || request
            .conversation_reuse
            .new_messages_start_index
            .is_some()
        || request.conversation_reuse.provider_state.is_some()
    {
        Some((
            "fake_conversation_reuse_unsupported",
            "fake provider does not implement provider-native conversation reuse",
        ))
    } else if !request.provider_context.request.is_empty() {
        Some((
            "fake_provider_options_unsupported",
            "fake provider does not implement provider-native request options",
        ))
    } else if matches!(request.tool_call_policy.choice, ToolChoice::Required)
        && request.tools.is_empty()
    {
        Some((
            "fake_required_tool_without_tools",
            "required tool choice needs at least one registered tool",
        ))
    } else if let ToolChoice::Tool { name } = &request.tool_call_policy.choice
        && !request.tools.iter().any(|tool| tool.name == *name)
    {
        Some((
            "fake_unknown_required_tool",
            "named tool choice must reference a registered tool",
        ))
    } else if request.model_id != vision::MODEL && has_direct_images(request) {
        Some((
            "fake_image_input_unsupported",
            "fake provider does not implement image input",
        ))
    } else {
        None
    };
    if let Some((code, message)) = unsupported {
        return Some(ProviderError {
            code: code.to_string(),
            category: ProviderErrorCategory::UnsupportedFeature,
            message: message.to_string(),
            retryable: false,
            provider_message: None,
            failure: None,
            request_id: None,
            diagnostic_context: BTreeMap::new(),
            sources: Vec::new(),
            retry: None,
        });
    }
    validate_fake_feature_admission(request).or_else(|| {
        (request.model_id == artifact_references::MODEL)
            .then(|| artifact_references::validate(request).err())
            .flatten()
            .map(|message| unsupported_fake_error("fake_artifact_reference_invalid", message))
    })
}

fn validate_fake_feature_admission(request: &ModelTurnRequest) -> Option<ProviderError> {
    let cache_model = prompt_cache::profile_for(&request.model_id);
    let mut feature_support = cache_model
        .as_ref()
        .map_or_else(fake_feature_support, |profile| {
            prompt_cache::feature_support(profile)
        });
    if request.model_id == vision::MODEL {
        vision::support(&mut feature_support);
    }
    if request.model_id == artifact_references::MODEL {
        artifact_references::support(&mut feature_support);
    }
    request
        .explicitly_unsupported_features(&feature_support)
        .into_iter()
        // Cache hints are advisory: the provider contract lets an adapter ignore hints its
        // surface cannot express, and the cache simulator validates the ones that matter.
        .find(|feature| {
            cache_model.is_none()
                || !matches!(feature, bcode_model::RequestedModelFeature::PromptCache(_))
        })
        .map(|feature| ProviderError {
            code: "fake_feature_unsupported".to_string(),
            category: ProviderErrorCategory::UnsupportedFeature,
            message: format!("fake provider does not support {feature:?}"),
            retryable: false,
            provider_message: None,
            failure: None,
            request_id: None,
            diagnostic_context: BTreeMap::new(),
            sources: Vec::new(),
            retry: None,
        })
}

fn fake_tool_call_count(request: &ModelTurnRequest) -> usize {
    request
        .provider_context
        .settings
        .get("fake_parallel_tool_calls")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or_else(|| {
            usize::from(
                request.tool_call_policy.parallel == Some(true)
                    && request.tools.len() > 1
                    && matches!(request.tool_call_policy.choice, ToolChoice::Required),
            ) * request.tools.len()
        })
}

fn validate_fake_parallel_tool_policy(request: &ModelTurnRequest) -> Option<author::Error> {
    FAKE_LAST_PARALLEL_TOOL_POLICY.store(
        request.tool_call_policy.parallel == Some(true),
        Ordering::Release,
    );
    let expected = request
        .provider_context
        .settings
        .get("fake_expected_parallel_tool_policy")
        .and_then(|value| value.parse::<bool>().ok())?;
    (request.tool_call_policy.parallel != Some(expected)).then(|| {
        author::Error::service(
            "unexpected_parallel_tool_policy",
            format!(
                "expected parallel tool policy {expected}, received {:?}",
                request.tool_call_policy.parallel
            ),
        )
    })
}

#[cfg(test)]
fn fake_reasoning_events(
    activity_id: &str,
    status: bcode_session_models::ReasoningActivityStatus,
) -> Vec<ProviderTurnEvent> {
    use bcode_session_models::{
        ReasoningActivityEvent, ReasoningContentKind, ReasoningContentRole,
    };
    vec![
        ProviderTurnEvent::ReasoningActivity {
            event: ReasoningActivityEvent::Started {
                activity_id: activity_id.to_owned(),
                order: 0,
            },
        },
        ProviderTurnEvent::ReasoningActivity {
            event: ReasoningActivityEvent::PartCompleted {
                activity_id: activity_id.to_owned(),
                activity_order: 0,
                part_id: "summary-0".to_owned(),
                kind: ReasoningContentKind::Summary,
                role: ReasoningContentRole::Milestone,
                part_order: 0,
                text: "fake summary".to_owned(),
            },
        },
        ProviderTurnEvent::ReasoningActivity {
            event: ReasoningActivityEvent::PartCompleted {
                activity_id: activity_id.to_owned(),
                activity_order: 0,
                part_id: "raw-0".to_owned(),
                kind: ReasoningContentKind::Raw,
                role: ReasoningContentRole::Detail,
                part_order: 1,
                text: "fake raw detail".to_owned(),
            },
        },
        ProviderTurnEvent::ReasoningActivity {
            event: ReasoningActivityEvent::OpaqueObserved {
                activity_id: activity_id.to_owned(),
                activity_order: 0,
            },
        },
        ProviderTurnEvent::ReasoningActivity {
            event: ReasoningActivityEvent::Finished {
                activity_id: activity_id.to_owned(),
                activity_order: 0,
                status,
            },
        },
    ]
}

fn finish_fake_turn(turn: &FakeTurn, text: String, request_input_tokens: u64) {
    let output_tokens = u32::try_from(text.split_whitespace().count()).unwrap_or(u32::MAX);
    turn.push(ProviderTurnEvent::TextDelta { text });
    turn.push(ProviderTurnEvent::Usage {
        usage: TokenUsage {
            input_tokens: Some(1),
            output_tokens: Some(output_tokens),
            total_tokens: Some(output_tokens.saturating_add(1)),
            ..TokenUsage::default()
        },
    });
    turn.push(ProviderTurnEvent::ExactRequestInputTokens {
        tokens: bcode_model::ExactRequestInputTokens::new(request_input_tokens),
    });
    turn.push(ProviderTurnEvent::TurnFinished {
        stop_reason: StopReason::EndTurn,
    });
}

fn fake_request_input_tokens(request: &ModelTurnRequest) -> u64 {
    let visible = serde_json::to_string(&(
        request.system_prompt.as_ref(),
        &request.messages,
        &request.tools,
        &request.parameters,
        request.structured_output.as_ref(),
        &request.provider_context.request,
    ))
    .unwrap_or_default();
    u64::try_from(visible.split_whitespace().count()).unwrap_or(u64::MAX)
}

fn emit_fake_managed_compaction(request: &ModelTurnRequest, turn: &FakeTurn) {
    if request.context_management.compact_threshold.is_none() {
        return;
    }
    FAKE_MANAGED_COMPACTION_EMITTED.store(true, Ordering::Release);
    turn.push(ProviderTurnEvent::ContextCompacted {
        messages: vec![ModelMessage {
            role: MessageRole::Assistant,
            content: vec![ContentBlock::ProviderExtension {
                value: serde_json::json!({
                    "type": "fake_managed_compaction",
                    "message_count": request.messages.len(),
                }),
            }],
        }],
        context_format: fake_context_format(),
    });
}

fn finish_configured_fake_tool_conformance(
    turn: &FakeTurn,
    request: &ModelTurnRequest,
    tool_call_count: usize,
    malformed: bool,
    has_tool_result: bool,
) -> bool {
    if malformed {
        turn.push(ProviderTurnEvent::Error {
            error: ProviderError {
                code: "malformed_tool_call".to_owned(),
                category: ProviderErrorCategory::InvalidRequest,
                message: "fake provider emitted a malformed tool call".to_owned(),
                retryable: false,
                provider_message: None,
                failure: None,
                request_id: None,
                diagnostic_context: BTreeMap::new(),
                sources: Vec::new(),
                retry: None,
            },
        });
        turn.push(ProviderTurnEvent::TurnFinished {
            stop_reason: StopReason::Error,
        });
        return true;
    }
    if tool_call_count == 0 || has_tool_result {
        return false;
    }
    for index in 0..tool_call_count {
        let tool = request.tools.get(index % request.tools.len().max(1));
        finish_fake_tool_call(
            turn,
            ToolCall {
                id: format!("fake-call-{index}"),
                name: tool.map_or_else(|| "fake.tool".to_owned(), |tool| tool.name.clone()),
                arguments: indexed_fake_tool_arguments(request, tool, index),
            },
        );
    }
    turn.push(ProviderTurnEvent::Usage {
        usage: TokenUsage::default(),
    });
    turn.push(ProviderTurnEvent::TurnFinished {
        stop_reason: StopReason::ToolCall,
    });
    true
}

fn finish_fake_tool_call(turn: &FakeTurn, call: ToolCall) {
    turn.push(ProviderTurnEvent::ToolCallStarted {
        call_id: call.id.clone(),
        name: call.name.clone(),
    });
    turn.push(ProviderTurnEvent::ToolCallFinished { call });
}

fn fake_tool_arguments_json(call: &ToolCall) -> String {
    let Some(arguments) = call.arguments.as_object() else {
        return serde_json::to_string(&call.arguments).unwrap_or_default();
    };
    let ordered_keys: &[&str] = match call.name.as_str() {
        "filesystem.write" => &["path", "contents"],
        "filesystem.edit" => &["path", "old_text", "new_text"],
        _ => return serde_json::to_string(&call.arguments).unwrap_or_default(),
    };
    let mut fields = Vec::new();
    for key in ordered_keys {
        if let Some(value) = arguments.get(*key) {
            fields.push(format!(
                "{}:{}",
                serde_json::to_string(key).unwrap_or_default(),
                serde_json::to_string(value).unwrap_or_default()
            ));
        }
    }
    for (key, value) in arguments {
        if !ordered_keys.contains(&key.as_str()) {
            fields.push(format!(
                "{}:{}",
                serde_json::to_string(key).unwrap_or_default(),
                serde_json::to_string(value).unwrap_or_default()
            ));
        }
    }
    format!("{{{}}}", fields.join(","))
}

fn fake_tool_argument_split_indices(call: &ToolCall, arguments: &str) -> Vec<usize> {
    let markers: &[&str] = match call.name.as_str() {
        "filesystem.write" => &["PTYFILESYSTEMFIRST"],
        "filesystem.edit" => &["PTYFILESYSTEMSECOND", "PTYFILESYSTEMEDI"],
        _ => &[],
    };
    let mut indices = markers
        .iter()
        .filter_map(|marker| {
            arguments
                .find(marker)
                .map(|index| index.saturating_add(marker.len()))
        })
        .filter(|index| *index > 0 && *index < arguments.len())
        .collect::<Vec<_>>();
    if indices.is_empty() {
        let split_target = arguments.len().saturating_mul(3) / 4;
        let index = arguments
            .char_indices()
            .map(|(index, _)| index)
            .find(|index| *index >= split_target)
            .unwrap_or(arguments.len());
        if index > 0 && index < arguments.len() {
            indices.push(index);
        }
    }
    indices.sort_unstable();
    indices.dedup();
    indices
}

fn dispatch_fake_reasoning_turn(
    turn: &FakeTurn,
    text: String,
    delta_delay: Option<Duration>,
    request_input_tokens: u64,
) {
    let delay = delta_delay.unwrap_or_default();
    turn.spawn_worker(move |turn| {
        let activity_id = "fake-streaming-reasoning".to_owned();
        turn.push(ProviderTurnEvent::ReasoningActivity {
            event: bcode_session_models::ReasoningActivityEvent::Started {
                activity_id: activity_id.clone(),
                order: 0,
            },
        });
        let midpoint = text
            .char_indices()
            .map(|(index, _)| index)
            .find(|index| *index >= text.len() / 2)
            .unwrap_or(text.len());
        for delta in [&text[..midpoint], &text[midpoint..]] {
            turn.push(ProviderTurnEvent::ReasoningActivity {
                event: bcode_session_models::ReasoningActivityEvent::PartDelta {
                    activity_id: activity_id.clone(),
                    activity_order: 0,
                    part_id: "summary".to_owned(),
                    kind: bcode_session_models::ReasoningContentKind::Summary,
                    role: bcode_session_models::ReasoningContentRole::Milestone,
                    part_order: 0,
                    text: delta.to_owned(),
                },
            });
            if !turn.delay(delay) {
                return;
            }
        }
        turn.push(ProviderTurnEvent::ReasoningActivity {
            event: bcode_session_models::ReasoningActivityEvent::Finished {
                activity_id,
                activity_order: 0,
                status: bcode_session_models::ReasoningActivityStatus::Completed,
            },
        });
        finish_fake_turn(&turn, "REASONINGFINAL".to_owned(), request_input_tokens);
    });
}

fn dispatch_fake_streaming_text(
    turn: &FakeTurn,
    text: String,
    delta_delay: Option<Duration>,
    request_input_tokens: u64,
) {
    if let Some(delay) = delta_delay {
        turn.spawn_worker(move |turn| {
            let midpoint = text
                .char_indices()
                .map(|(index, _)| index)
                .find(|index| *index >= text.len() / 2)
                .unwrap_or(text.len());
            if !turn.delay(delay) {
                return;
            }
            turn.push(ProviderTurnEvent::TextDelta {
                text: text[..midpoint].to_owned(),
            });
            if !turn.delay(delay) {
                return;
            }
            finish_fake_turn(&turn, text[midpoint..].to_owned(), request_input_tokens);
        });
    } else {
        finish_fake_turn(turn, text, request_input_tokens);
    }
}

fn dispatch_fake_tool_turn(turn: &FakeTurn, call: ToolCall, delta_delay: Option<Duration>) {
    if let Some(delay) = delta_delay {
        turn.spawn_worker(move |turn| finish_fake_tool_turn(&turn, call, Some(delay)));
    } else {
        finish_fake_tool_turn(turn, call, None);
    }
}

fn finish_fake_tool_turn(turn: &FakeTurn, call: ToolCall, delta_delay: Option<Duration>) {
    turn.push(ProviderTurnEvent::ToolCallStarted {
        call_id: call.id.clone(),
        name: call.name.clone(),
    });
    let arguments = fake_tool_arguments_json(&call);
    let mut start = 0;
    let mut deltas = Vec::new();
    for end in fake_tool_argument_split_indices(&call, &arguments) {
        deltas.push(&arguments[start..end]);
        start = end;
    }
    deltas.push(&arguments[start..]);
    for delta in deltas {
        if !delta.is_empty() {
            turn.push(ProviderTurnEvent::ToolCallDelta {
                call_id: call.id.clone(),
                delta: delta.to_owned(),
            });
            if let Some(delay) = delta_delay
                && !turn.delay(delay)
            {
                return;
            }
        }
    }
    turn.push(ProviderTurnEvent::ToolCallFinished { call });
    turn.push(ProviderTurnEvent::Usage {
        usage: TokenUsage::default(),
    });
    turn.push(ProviderTurnEvent::TurnFinished {
        stop_reason: StopReason::ToolCall,
    });
}

fn fake_stream_delta_delay(request: &ModelTurnRequest) -> Option<Duration> {
    request
        .provider_context
        .settings
        .get("fake_stream_delta_delay_ms")
        .or_else(|| {
            request
                .provider_context
                .settings
                .get("fake_tool_delta_delay_ms")
        })
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|millis| *millis > 0)
        .map(Duration::from_millis)
}

fn fake_tool_delta_delay(request: &ModelTurnRequest) -> Option<Duration> {
    request
        .provider_context
        .settings
        .get("fake_tool_delta_delay_ms")
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|millis| *millis > 0)
        .map(Duration::from_millis)
}

/// How a plain text turn is paced before it finishes.
enum FakeTurnPacing {
    /// Finish after this long.
    Delay(Duration),
    /// Stay open while a regular file exists at this absolute path, until the turn is cancelled.
    Hold(std::path::PathBuf),
}

/// Setting naming a file: text turns stay open while it exists, so a test decides exactly when
/// they finish by removing it.
const FAKE_TURN_HOLD_FILE_SETTING: &str = "fake_turn_hold_file";
/// Optional setting: only turns whose current user text contains this are held.
const FAKE_TURN_HOLD_MARKER_SETTING: &str = "fake_turn_hold_marker";

/// `fake_turn_hold_file` holds the turn open (only turns naming `fake_turn_hold_marker`, when
/// set); otherwise `fake_turn_delay_ms` (or the environment delay) delays it.
fn fake_turn_pacing(request: &ModelTurnRequest) -> Result<Option<FakeTurnPacing>, ProviderError> {
    let settings = &request.provider_context.settings;
    let marked = settings
        .get(FAKE_TURN_HOLD_MARKER_SETTING)
        .is_none_or(|marker| last_user_text(&request.messages).contains(marker.as_str()));
    if let Some(hold) = settings.get(FAKE_TURN_HOLD_FILE_SETTING).filter(|_| marked) {
        let hold = std::path::PathBuf::from(hold);
        if !hold.is_absolute() {
            return Err(fake_structured_output_error(&format!(
                "{FAKE_TURN_HOLD_FILE_SETTING} must be an absolute path"
            )));
        }
        return Ok(Some(FakeTurnPacing::Hold(hold)));
    }
    Ok(settings
        .get("fake_turn_delay_ms")
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|millis| *millis > 0)
        .map(Duration::from_millis)
        .or_else(fake_delay)
        .map(FakeTurnPacing::Delay))
}

fn fake_delay() -> Option<Duration> {
    let millis = std::env::var("BCODE_FAKE_PROVIDER_DELAY_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())?;
    if millis == 0 {
        None
    } else {
        Some(Duration::from_millis(millis))
    }
}

fn fake_feature_support() -> bcode_model::ModelFeatureSupport {
    fake_feature_support_for_execution(bcode_model::CapabilityExecution::Direct)
}

#[allow(clippy::too_many_lines)]
fn fake_feature_support_for_execution(
    structured_output_execution: bcode_model::CapabilityExecution,
) -> bcode_model::ModelFeatureSupport {
    use bcode_model::{
        CapabilitySource, CapabilitySupport, MediaInputFeature, ModelFeatureSupport,
        ModelParameterKey, PromptCacheFeature, StructuredOutputMode, ToolChoiceMode,
        ToolSchemaMode,
    };
    let supported = || CapabilitySupport::supported(CapabilitySource::TestContract);
    let unsupported = |reason: &str| CapabilitySupport::Unsupported {
        source: CapabilitySource::TestContract,
        reason: reason.to_string(),
    };
    ModelFeatureSupport {
        parameters: [
            ModelParameterKey::Temperature,
            ModelParameterKey::MaxOutputTokens,
            ModelParameterKey::TopP,
            ModelParameterKey::StopSequences,
            ModelParameterKey::ReasoningBudgetTokens,
            ModelParameterKey::ReasoningEffort,
            ModelParameterKey::ReasoningEffortValue,
            ModelParameterKey::ReasoningSummary,
        ]
        .into_iter()
        .map(|key| {
            let support = if matches!(
                key,
                ModelParameterKey::ReasoningEffortValue
                    | ModelParameterKey::ReasoningSummary
                    // This provider reports `max_output_tokens` in its model list, so it must
                    // also declare the parameter supported: the host resolves the advertised
                    // limit into every request.
                    | ModelParameterKey::MaxOutputTokens
            ) {
                supported()
            } else {
                unsupported("fake provider accepts no model parameters")
            };
            (key, support)
        })
        .collect(),
        structured_output: [
            (
                StructuredOutputMode::JsonSchema,
                CapabilitySupport::Supported {
                    source: CapabilitySource::TestContract,
                    mechanism: bcode_model::CapabilityMechanism::Native,
                    fidelity: bcode_model::CapabilityFidelity::Exact,
                    execution: structured_output_execution,
                },
            ),
            (
                StructuredOutputMode::StrictJsonSchema,
                CapabilitySupport::Supported {
                    source: CapabilitySource::TestContract,
                    mechanism: bcode_model::CapabilityMechanism::Native,
                    fidelity: bcode_model::CapabilityFidelity::Exact,
                    execution: structured_output_execution,
                },
            ),
        ]
        .into_iter()
        .collect(),
        tool_choice: [
            ToolChoiceMode::Auto,
            ToolChoiceMode::None,
            ToolChoiceMode::Required,
            ToolChoiceMode::Named,
            ToolChoiceMode::Parallel,
        ]
        .into_iter()
        .map(|mode| (mode, supported()))
        .collect(),
        tool_schema: [
            (ToolSchemaMode::Permissive, supported()),
            (ToolSchemaMode::Strict, supported()),
        ]
        .into_iter()
        .collect(),
        prompt_cache: [
            PromptCacheFeature::ConversationPrefix,
            PromptCacheFeature::ExplicitSystem,
            PromptCacheFeature::ExplicitTools,
            PromptCacheFeature::ExplicitMessage,
            PromptCacheFeature::Ttl,
        ]
        .into_iter()
        .map(|feature| {
            (
                feature,
                unsupported("fake provider does not implement prompt caching"),
            )
        })
        .collect(),
        media_input: [
            MediaInputFeature::UserImage,
            MediaInputFeature::SystemImage,
            MediaInputFeature::AssistantImage,
            MediaInputFeature::ToolMessageImage,
            MediaInputFeature::ImageReference,
            MediaInputFeature::ToolResultImage,
        ]
        .into_iter()
        .map(|feature| {
            (
                feature,
                unsupported("fake provider accepts text input only"),
            )
        })
        .collect(),
    }
}

fn capabilities(
    structured_output_execution: bcode_model::CapabilityExecution,
) -> ProviderCapabilities {
    // Provider-scope cache claims are the union of what any fake model can do; `fake-echo` keeps
    // its own model-scope rejection so negotiation still fails closed for it.
    let mut feature_support = fake_feature_support_for_execution(structured_output_execution);
    feature_support.prompt_cache = prompt_cache::provider_feature_claims()
        .into_iter()
        .collect();
    ProviderCapabilities {
        provider_id: "bcode.fake-provider".to_string(),
        display_name: "Bcode Fake Provider".to_string(),
        capabilities: bcode_model::sorted_set([
            ProviderCapability::Streaming,
            ProviderCapability::Tools,
            ProviderCapability::ParallelToolCalls,
            ProviderCapability::Cancellation,
            ProviderCapability::JsonMode,
            ProviderCapability::PromptCaching,
        ]),
        feature_support,
        auth_schemes: Vec::new(),
        retry_rules: Vec::new(),
        metadata: BTreeMap::new(),
    }
}

fn models(
    has_context_window: bool,
    subset_reasoning: bool,
    structured_output_execution: bcode_model::CapabilityExecution,
) -> ModelList {
    let effort_values = if subset_reasoning {
        vec!["low".to_owned(), "high".to_owned()]
    } else {
        ["none", "minimal", "low", "medium", "high", "xhigh", "max"]
            .into_iter()
            .map(ToOwned::to_owned)
            .collect()
    };
    ModelList {
        models: vec![ModelInfo {
            model_id: "fake-echo".to_string(),
            display_name: "Fake Echo".to_string(),
            is_default: true,
            context_window: has_context_window.then_some(8_000),
            max_output_tokens: Some(1_000),
            max_image_input_base64_bytes: None,
            capabilities: bcode_model::sorted_set([
                ModelCapability::StreamingText,
                ModelCapability::ToolCalls,
                ModelCapability::ParallelToolCalls,
                ModelCapability::JsonMode,
                ModelCapability::Reasoning,
            ]),
            feature_support: fake_feature_support_for_execution(structured_output_execution),
            reasoning: Some(bcode_model::ModelReasoningInfo {
                effort_values,
                default_effort: Some("medium".to_owned()),
                source: bcode_model::ModelReasoningCapabilitySource::ProviderMetadata,
                ..bcode_model::ModelReasoningInfo::default()
            }),
            cache: bcode_model::ModelCacheInfo::default(),
            metadata_source: Some(bcode_model::ModelMetadataSource::BundledCatalog),
            pricing: None,
            api_surface: None,
            visibility: bcode_model::ModelVisibility::Visible,
        }]
        .into_iter()
        .chain(prompt_cache::models())
        .collect(),
        catalog: bcode_model::ModelCatalogHints::default(),
    }
}

fn configured_fake_tool_rounds(request: &ModelTurnRequest) -> u64 {
    request
        .provider_context
        .settings
        .get("fake_tool_rounds")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or_default()
}

fn repeated_fake_tool_call(
    state: &mut FakeProviderState,
    request: &ModelTurnRequest,
    is_compaction_request: bool,
) -> Option<ToolCall> {
    let configured_rounds = configured_fake_tool_rounds(request);
    if is_compaction_request || configured_rounds == 0 {
        return None;
    }
    let round_key = request.session_id.to_string();
    let emitted = state.tool_rounds_by_turn.entry(round_key).or_default();
    if *emitted >= configured_rounds {
        return None;
    }
    *emitted = emitted.saturating_add(1);
    state.tool_rounds_emitted = state.tool_rounds_emitted.saturating_add(1);
    Some(ToolCall {
        id: format!("fake-tool-{}", state.next_turn),
        name: "fake.missing-tool".to_string(),
        arguments: serde_json::json!({ "round": state.next_turn }),
    })
}

fn required_fake_tool_call(request: &ModelTurnRequest, next_turn: u64) -> Option<ToolCall> {
    let tool = match &request.tool_call_policy.choice {
        ToolChoice::Required => request.tools.first()?,
        ToolChoice::Tool { name } => request.tools.iter().find(|tool| tool.name == *name)?,
        ToolChoice::Auto | ToolChoice::None => return None,
    };
    Some(ToolCall {
        id: format!("fake-required-tool-{next_turn}"),
        name: tool.name.clone(),
        arguments: tool_arguments::fake_tool_arguments(
            tool,
            strict_tool_schema(request),
            &serde_json::Map::new(),
        ),
    })
}

/// Whether the request asks for strict tool schemas, under which omitted optional arguments are
/// sent as `null`.
fn strict_tool_schema(request: &ModelTurnRequest) -> bool {
    request.tool_schema_mode == Some(bcode_model::ToolSchemaMode::Strict)
}

/// Arguments for the fake call `index` to `tool`, or the bare index for an unknown tool.
fn indexed_fake_tool_arguments(
    request: &ModelTurnRequest,
    tool: Option<&bcode_model::ToolDefinition>,
    index: usize,
) -> serde_json::Value {
    let correlation = serde_json::Map::from_iter([("index".to_owned(), serde_json::json!(index))]);
    tool.map_or_else(
        || serde_json::Value::Object(correlation.clone()),
        |tool| tool_arguments::fake_tool_arguments(tool, strict_tool_schema(request), &correlation),
    )
}

// Opt-in acceptance fixture: inspect lines of the latest user prompt, which may
// include instructions followed by canonical JSON. Never enabled by default.
fn scripted_prompt_tool_call(request: &ModelTurnRequest, next_turn: u64) -> Option<ToolCall> {
    if request
        .provider_context
        .settings
        .get("fake_prompt_tool_directives")
        .is_none_or(|value| value != "true")
    {
        return None;
    }
    next_prompt_tool_directive(&request.messages, next_turn)
}

// Results are scoped to the current user message, never a previous activation.
// Stop on errors instead of scripting past denied or failed operations.
fn next_prompt_tool_directive(messages: &[ModelMessage], next_turn: u64) -> Option<ToolCall> {
    // Scripts must explicitly declare an expected tool failure. This allows a
    // deterministic correction scenario without disguising a failed check as a
    // successful shell command; unexpected failures still stop the script.
    let prompt = last_user_text(messages);
    let directives = prompt
        .lines()
        .filter_map(|line| {
            let (line, expected_error) =
                if let Some(rest) = line.strip_prefix("tool-call-expect-error ") {
                    let (expected, call) = rest.split_once(" :: ")?;
                    if expected.is_empty() {
                        return None;
                    }
                    (format!("tool-call {call}"), Some(expected))
                } else {
                    (line.to_owned(), None)
                };
            fake_tool_call(&line, next_turn).map(|call| (call, expected_error))
        })
        .collect::<Vec<_>>();
    let start = messages
        .iter()
        .rposition(|message| message.role == MessageRole::User)?
        + 1;
    let mut completed_results = messages[start..]
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::ToolResult { result } => Some(result),
            _ => None,
        });
    // Paging is an opt-in fixture directive, not a tool argument. Each page uses
    // the returned arguments unchanged; only complete JSON becomes a logical
    // result. Physical page calls must not advance the scripted operation index.
    let mut outputs = Vec::new();
    for (mut call, expected) in directives {
        let paged = call.arguments.as_object_mut()?.remove("$fake_json_pages");
        let results = outputs.iter().rev().map(String::as_str).collect::<Vec<_>>();
        bind_prompt_results(&mut call.arguments, &results)?;
        let mut assembled = String::new();
        let mut entries = Vec::new();
        loop {
            let Some(result) = completed_results.next() else {
                return Some(call);
            };
            if result.is_error != expected.is_some()
                || expected.is_some_and(|text| !result.output.contains(text))
            {
                return None;
            }
            let Some(ref paging) = paged else {
                outputs.push(result.output.clone());
                break;
            };
            let page: serde_json::Value = serde_json::from_str(&result.output).ok()?;
            if let Some(pointer) = paging.get("items") {
                entries.extend(page.pointer(pointer.as_str()?)?.as_array()?.iter().cloned());
            } else {
                assembled.push_str(page.pointer(paging["chunk"].as_str()?)?.as_str()?);
            }
            let next = page.pointer(paging["next"].as_str()?)?;
            if next.is_null() {
                let value: serde_json::Value = if paging.get("items").is_some() {
                    serde_json::json!({"outputs":entries})
                } else {
                    serde_json::from_str(&assembled).ok()?
                };
                outputs.push(value.to_string());
                break;
            }
            call.arguments = next.clone();
        }
    }
    None
}

fn scripted_structured_result(
    text: &str,
    request: &ModelTurnRequest,
) -> Result<serde_json::Value, ProviderError> {
    let mut value =
        serde_json::from_str(text).map_err(|error| fake_structured_output_error(&error))?;
    bind_request_results(&mut value, request).ok_or_else(|| {
        fake_structured_output_error(&"Structured result references could not be resolved")
    })?;
    Ok(value)
}

fn bind_request_results(value: &mut serde_json::Value, request: &ModelTurnRequest) -> Option<()> {
    let results = request
        .messages
        .iter()
        .rev()
        .take_while(|message| message.role != MessageRole::User)
        .flat_map(|message| message.content.iter().rev())
        .filter_map(|block| match block {
            ContentBlock::ToolResult { result } if !result.is_error => Some(result.output.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    bind_prompt_results(value, &results)
}

// Explicit opt-in fixture references use reverse chronological result indices and
// RFC 6901 pointers. Missing/malformed references stop the script, never dispatch
// unresolved placeholders. Result values are data, not recursively interpreted.
fn bind_prompt_results(value: &mut serde_json::Value, results: &[&str]) -> Option<()> {
    match value {
        serde_json::Value::Object(object) if object.contains_key("$fake_result") => {
            if object.len() != 1 {
                return None;
            }
            let reference = object.get("$fake_result")?.as_object()?;
            if !(reference.len() == 2 || reference.len() == 4 || reference.len() == 5) {
                return None;
            }
            let index = usize::try_from(reference.get("index")?.as_u64()?).ok()?;
            let pointer = reference.get("pointer")?.as_str()?;
            let output = results.get(index)?;
            let result: serde_json::Value =
                serde_json::from_str(complete_reader_body(output).unwrap_or(output)).ok()?;
            let mut selected = result.pointer(pointer)?;
            if reference.len() >= 4 {
                let predicate = reference.get("where")?.as_object()?;
                let matches = selected
                    .as_array()?
                    .iter()
                    .filter(|entry| {
                        predicate
                            .iter()
                            .all(|(key, expected)| entry.get(key) == Some(expected))
                    })
                    .collect::<Vec<_>>();
                selected = if let Some(field) = reference.get("latest_by") {
                    let field = field.as_str()?;
                    let newest = matches
                        .iter()
                        .map(|entry| entry.get(field)?.as_u64())
                        .collect::<Option<Vec<_>>>()?
                        .into_iter()
                        .max()?;
                    let mut newest_matches = matches
                        .into_iter()
                        .filter(|entry| entry[field].as_u64() == Some(newest));
                    let selected = newest_matches.next()?;
                    if newest_matches.next().is_some() {
                        return None;
                    }
                    selected
                } else {
                    if matches.len() != 1 {
                        return None;
                    }
                    matches[0]
                };
                selected = selected.pointer(reference.get("select")?.as_str()?)?;
            }
            *value = selected.clone();
        }
        serde_json::Value::Object(object) => {
            for child in object.values_mut() {
                bind_prompt_results(child, results)?;
            }
        }
        serde_json::Value::Array(array) => {
            for child in array {
                bind_prompt_results(child, results)?;
            }
        }
        _ => {}
    }
    Some(())
}

fn fake_tool_call(user_text: &str, next_turn: u64) -> Option<ToolCall> {
    if let Some(rest) = user_text.strip_prefix("tool-call ") {
        let (name, arguments) = rest.split_once(' ')?;
        return Some(ToolCall {
            id: format!("fake-tool-{next_turn}"),
            name: name.to_owned(),
            arguments: serde_json::from_str(arguments).ok()?,
        });
    }
    if let Some(path) = user_text.strip_prefix("tool-read ") {
        return Some(ToolCall {
            id: format!("fake-tool-{next_turn}"),
            name: "filesystem.read".to_string(),
            arguments: serde_json::json!({ "path": path }),
        });
    }
    if let Some(rest) = user_text.strip_prefix("tool-write ") {
        let (path, contents) = rest.split_once(' ').unwrap_or((rest, "fake write"));
        return Some(ToolCall {
            id: format!("fake-tool-{next_turn}"),
            name: "filesystem.write".to_string(),
            arguments: serde_json::json!({ "path": path, "contents": contents }),
        });
    }
    if let Some(rest) = user_text.strip_prefix("tool-edit ") {
        let mut parts = rest.splitn(3, ' ');
        let path = parts.next().unwrap_or_default();
        let old_text = parts.next().unwrap_or_default();
        let new_text = parts.next().unwrap_or_default();
        return Some(ToolCall {
            id: format!("fake-tool-{next_turn}"),
            name: "filesystem.edit".to_string(),
            arguments: serde_json::json!({
                "path": path,
                "old_text": old_text,
                "new_text": new_text,
            }),
        });
    }
    if let Some(command) = user_text.strip_prefix("tool-shell ") {
        return Some(ToolCall {
            id: format!("fake-tool-{next_turn}"),
            name: "shell.run".to_string(),
            arguments: serde_json::json!({ "command": command }),
        });
    }
    None
}

fn last_user_text(messages: &[ModelMessage]) -> String {
    messages
        .iter()
        .rev()
        .find(|message| message.role == MessageRole::User)
        .and_then(|message| {
            message.content.iter().find_map(|block| match block {
                ContentBlock::Text { text } => Some(text.clone()),
                ContentBlock::Image { image } => Some(format!("[image: {}]", image.mime_type)),
                _ => None,
            })
        })
        .unwrap_or_default()
}

/// `echo-all` answers with every text part of the last user message, so tests can see what the
/// model received beyond the message text itself.
fn echo_all_response(
    request: &ModelTurnRequest,
    tool_result: Option<&str>,
    user_text: &str,
) -> Option<Result<String, ProviderError>> {
    (tool_result.is_none()
        && request.structured_output.is_none()
        && user_text.starts_with("echo-all"))
    .then(|| Ok(format!("fake: {}", last_user_text_parts(&request.messages))))
}

fn last_user_text_parts(messages: &[ModelMessage]) -> String {
    messages
        .iter()
        .rev()
        .find(|message| message.role == MessageRole::User)
        .map_or_default(|message| {
            message
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
}

fn last_tool_result(messages: &[ModelMessage]) -> Option<String> {
    messages
        .iter()
        .rev()
        .take_while(|message| message.role != MessageRole::User)
        .find_map(|message| {
            if message.role != MessageRole::Tool {
                return None;
            }
            message.content.iter().find_map(|block| match block {
                ContentBlock::ToolResult { result } => Some(result.output.clone()),
                _ => None,
            })
        })
}

fn mark_fake_compaction_summary_started(request: &ModelTurnRequest) {
    FAKE_COMPACTION_SUMMARY_STARTED.store(true, Ordering::Release);
    if let Some(key) = request
        .provider_context
        .settings
        .get("fake_compaction_summary_signal")
    {
        FAKE_COMPACTION_SUMMARY_SIGNALS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key.clone());
    }
}

fn fake_context_format() -> ProviderContextFormat {
    ProviderContextFormat {
        version: 1,
        compatibility_key: "bcode.fake-provider/context-v1".to_string(),
    }
}

fn fake_context_capabilities(
    request: &ContextManagementCapabilitiesRequest,
) -> ContextManagementCapabilities {
    let enabled = request
        .provider_context
        .settings
        .get("fake_native_compaction")
        .is_some_and(|value| value == "true");
    let provider_managed = request
        .provider_context
        .settings
        .get("fake_managed_compaction")
        .is_some_and(|value| value == "true");
    ContextManagementCapabilities {
        provider_managed,
        native_compaction: enabled,
        context_format: (enabled || provider_managed).then(fake_context_format),
    }
}

/// Forward a fake turn's produced events to the host until the turn terminates.
///
/// Cancelling the call, or a stream the host ended, cancels the turn.
async fn stream_fake_turn_events(
    turn: &FakeTurn,
    cancellation: &ServiceCancellation,
    events: &TurnEvents,
) -> RunTurnResponse {
    let mut positions = ProviderOutputPositionAllocator::default();
    let cancelled = cancellation.waiter();
    loop {
        let produced = std::future::poll_fn(|cx| {
            if cancelled.poll_cancelled(cx).is_ready() {
                return Poll::Ready(None);
            }
            turn.poll_events(cx).map(Some)
        })
        .await;
        let Some(produced) = produced else {
            return cancelled_turn(turn, &mut positions);
        };
        match forward_events(produced, &mut positions, events).await {
            Ok(None) => {}
            Ok(Some(stop_reason)) => return RunTurnResponse::stopped(stop_reason),
            Err(StreamEnded) => return cancelled_turn(turn, &mut positions),
        }
    }
}

/// End a cancelled turn. Its stream takes no more events, so the response carries its final
/// billing; what the turn still produced is only recorded.
fn cancelled_turn(
    turn: &FakeTurn,
    positions: &mut ProviderOutputPositionAllocator,
) -> RunTurnResponse {
    turn.cancel();
    for event in turn.drain() {
        record_event(&positions.position(event));
    }
    RunTurnResponse {
        final_usage: Some(turn.usage()),
        ..RunTurnResponse::stopped(StopReason::Cancelled)
    }
}

/// The host takes no more of a turn's events.
struct StreamEnded;

/// Position and emit `events` in order, returning the stop reason of a terminal event among them.
async fn forward_events(
    produced: Vec<ProviderTurnEvent>,
    positions: &mut ProviderOutputPositionAllocator,
    events: &TurnEvents,
) -> Result<Option<StopReason>, StreamEnded> {
    let mut terminal = None;
    for event in produced {
        let event = positions.position(event);
        record_event(&event);
        events.emit(event.clone()).await.map_err(|_| StreamEnded)?;
        match event {
            ProviderTurnEvent::TurnFinished { stop_reason } => terminal = Some(stop_reason),
            ProviderTurnEvent::Cancelled => terminal = terminal.or(Some(StopReason::Cancelled)),
            _ => {}
        }
    }
    Ok(terminal)
}

fn record_event(event: &ProviderTurnEvent) {
    diagnostics::event(event);
    diagnostics::record("stream_record", event);
}

fn native_web_search(request: &NativeWebSearchRequest) -> NativeWebSearchResponse {
    NativeWebSearchResponse {
        provider: "fake-native".to_string(),
        results: vec![NativeWebSearchResult {
            title: format!("Result for {}", request.query),
            url: "https://example.com/native".to_string(),
            snippet: "fake provider-native search result".to_string(),
            published: None,
            source: Some("fake".to_string()),
        }],
        partial: false,
        message: None,
    }
}

impl ModelProvider for FakeProviderPlugin {
    fn capabilities(
        &self,
        _cx: &Call,
        request: ProviderCapabilitiesRequest,
    ) -> impl Future<Output = author::Result<ProviderCapabilities>> + Send {
        std::future::ready(Ok(Self::provider_capabilities(&request)))
    }

    fn models(
        &self,
        _cx: &Call,
        request: ModelListRequest,
    ) -> impl Future<Output = author::Result<ModelList>> + Send {
        // Lets a test take the provider away for a while: unanswered while the file exists.
        let unavailable = request
            .provider_context
            .settings
            .get("fake_models_unavailable_file")
            .is_some_and(|file| std::path::Path::new(file).exists());
        std::future::ready(if unavailable {
            Err(author::Error::failed("fake provider is unavailable"))
        } else {
            Ok(Self::model_list(&request))
        })
    }

    fn validate_config(
        &self,
        _cx: &Call,
        request: ValidateConfigRequest,
    ) -> impl Future<Output = author::Result<ValidateConfigResponse>> + Send {
        std::future::ready(Ok(ValidateConfigResponse {
            valid: true,
            message: Some("fake provider is always valid".to_string()),
            failures: Vec::new(),
            metadata: request.provider_context.settings,
        }))
    }

    async fn run_turn(
        &self,
        cx: &Call,
        mut request: ModelTurnRequest,
        events: TurnEvents,
        cancellation: ServiceCancellation,
    ) -> author::Result<RunTurnResponse> {
        request.enforce_prompt_cache_mode();
        // A call without a host has no state root and no credential custody, which says so when used.
        let (config, host) = bcode_plugin_sdk::definition::product_invocation(cx)
            .map_or_default(|invocation| (invocation.config, invocation.host));
        self.serve_turn(
            &host,
            config.state_root.as_deref(),
            &request,
            &events,
            &cancellation,
        )
        .await
    }

    fn context_management_capabilities(
        &self,
        _cx: &Call,
        request: ContextManagementCapabilitiesRequest,
    ) -> impl Future<Output = author::Result<ContextManagementCapabilities>> + Send {
        let failure = request
            .provider_context
            .settings
            .get("fake_context_capabilities_failure")
            .is_some_and(|value| value == "true");
        std::future::ready(if failure {
            Err(author::Error::service(
                "capability_discovery_failed",
                "fake context capability discovery failed",
            ))
        } else {
            Ok(fake_context_capabilities(&request))
        })
    }

    async fn compact_context(
        &self,
        _cx: &Call,
        request: CompactContextRequest,
    ) -> author::Result<CompactContextResponse> {
        self.compact(&request).await
    }

    fn native_web_search(
        &self,
        _cx: &Call,
        request: NativeWebSearchRequest,
    ) -> impl Future<Output = author::Result<NativeWebSearchResponse>> + Send {
        std::future::ready(Ok(native_web_search(&request)))
    }

    fn startup_model_choices(
        &self,
        _cx: &Call,
        request: bcode_model::StartupRecommendationRequest,
    ) -> impl Future<Output = author::Result<bcode_model::StartupModelChoicesResponse>> + Send {
        std::future::ready(Ok(auth::startup_model_choices(&request)))
    }

    fn startup_readiness(
        &self,
        _cx: &Call,
        request: bcode_model::StartupReadinessRequest,
    ) -> impl Future<Output = author::Result<bcode_model::StartupReadinessResponse>> + Send {
        let listed = Self::model_list(&ModelListRequest::default())
            .models
            .iter()
            .any(|model| model.model_id == request.model_id);
        std::future::ready(Ok(bcode_model::StartupReadinessResponse {
            model: if listed {
                bcode_model::StartupModelReadiness::Available
            } else {
                bcode_model::StartupModelReadiness::Unavailable
            },
        }))
    }

    bcode_plugin_sdk::unsupported_model_operations!(
        startup_recommendation,
        history_capabilities,
        list_history_page,
        load_history_snapshot,
        verify_image_upload,
        verify_model,
        auth_usage,
        auth_prime,
        auth_reset_credits,
        auth_reset_credit_consume,
        normalize_usage,
    );
}

bcode_plugin_sdk::declared_plugin!(
    FakeProviderPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [
        (
            bcode_model::contract::SERVICE_DESCRIPTOR,
            bcode_model::bpdl::SERVICE_PACKAGES
        ),
        (
            provider_contract::SERVICE_DESCRIPTOR,
            bcode_model::judgement_bpdl::SERVICE_PACKAGES
        ),
        (
            verification_contract::SERVICE_DESCRIPTOR,
            bcode_model::judgement_bpdl::SERVICE_PACKAGES
        ),
        (
            auth_contract::SERVICE_DESCRIPTOR,
            bcode_provider_auth_models::auth_bpdl::SERVICE_PACKAGES
        ),
    ],
);

#[cfg(test)]
mod tests {
    #[test]
    fn instance_shutdown_cancels_and_joins_a_delayed_worker() {
        use super::*;
        let plugin = FakeProviderPlugin::default();
        let turn = {
            let mut state = plugin.state.lock().expect("state");
            let turn = FakeTurn {
                workers: Arc::clone(&state.workers),
                ..FakeTurn::default()
            };
            state.turns.insert(1, turn.clone());
            turn
        };
        let (started, ready) = std::sync::mpsc::channel();
        turn.spawn_worker(move |turn| {
            started.send(()).expect("worker started");
            assert!(!turn.delay(Duration::from_secs(60)));
        });
        ready.recv().expect("worker admitted");
        futures::executor::block_on(plugin.shutdown_workers()).expect("cancel and join");
        assert!(turn.is_cancelled());
        let events = turn.drain();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, ProviderTurnEvent::Cancelled))
        );
        assert!(matches!(
            events.last(),
            Some(ProviderTurnEvent::TurnFinished {
                stop_reason: StopReason::Cancelled
            })
        ));
        futures::executor::block_on(plugin.shutdown_workers()).expect("idempotent cleanup");
    }

    #[test]
    fn held_turn_finishes_only_once_released_or_cancelled() {
        use super::*;
        let scratch = tempfile::tempdir().expect("scratch");
        let hold = scratch.path().join("hold");
        std::fs::write(&hold, b"").expect("hold");
        let (finished, done) = std::sync::mpsc::channel();
        let worker = {
            let (turn, path) = (FakeTurn::default(), hold.clone());
            std::thread::spawn(move || finished.send(turn.hold(&path)).expect("report"))
        };
        assert!(
            done.recv_timeout(Duration::from_millis(200)).is_err(),
            "a held turn stays open while the hold file exists"
        );
        std::fs::remove_file(&hold).expect("release");
        assert!(done.recv().expect("released"));
        worker.join().expect("worker");

        std::fs::write(&hold, b"").expect("hold again");
        let cancelled = FakeTurn::default();
        cancelled.cancel();
        assert!(!cancelled.hold(&hold));
    }

    #[test]
    fn shutting_down_one_instance_does_not_cancel_another() {
        use super::*;
        let first = FakeProviderPlugin::default();
        let second = FakeProviderPlugin::default();
        let second_turn = {
            let mut state = second.state.lock().expect("state");
            let turn = FakeTurn {
                workers: Arc::clone(&state.workers),
                ..FakeTurn::default()
            };
            state.turns.insert(1, turn.clone());
            turn
        };
        futures::executor::block_on(first.shutdown_workers()).expect("first cleanup");
        assert!(!second_turn.is_cancelled());
        let (sent, received) = std::sync::mpsc::channel();
        second_turn.spawn_worker(move |_| {
            sent.send(()).expect("second still active");
        });
        received.recv().expect("second instance admits work");
        futures::executor::block_on(second.shutdown_workers()).expect("second cleanup");
    }
    #[cfg(feature = "script-controls")]
    #[tokio::test]
    async fn gate_members_acknowledge_distinct_held_turns_without_deadlines() {
        let gate = format!("member-handshake-{:?}", std::thread::current().id());
        let turns = [super::FakeTurn::default(), super::FakeTurn::default()];
        let mut tasks = Vec::new();
        for turn in turns {
            let gate = gate.clone();
            tasks.push(tokio::task::spawn_blocking(move || {
                assert!(super::wait_for_fake_event_script_gate(&turn, &gate));
            }));
        }
        super::wait_for_fake_event_script_gate_members(&gate, 2).await;
        // Acknowledgement is retained even before subscribing a second time.
        super::wait_for_fake_event_script_gate_members(&gate, 2).await;
        assert!(tasks.iter().all(|task| !task.is_finished()));
        super::release_fake_event_script_gate(&gate);
        for task in tasks {
            task.await.expect("gate participant");
        }
        super::forget_fake_event_script_gate_ready(&gate);
    }

    use super::*;
    use bcode_model::{
        CapabilitySupport, ModelParameterKey, ProviderOutputEvent, RequestedModelFeature,
        StructuredOutputMode, TurnOutputPosition,
    };

    #[test]
    fn replacement_compaction_response_obeys_selected_schema_without_fixture_flag() {
        let schema = serde_json::json!({
            "type":"object", "additionalProperties":false,
            "required":["format","current_scope","reconciles","supersedes_statements","sections"],
            "properties":{
                "format":{"const":"bcode.compaction.section-update.v2"},
                "current_scope":{"type":"array","maxItems":0},
                "reconciles":{"type":"array","maxItems":0},
                "supersedes_statements":{"type":"array","maxItems":0},
                "sections":{"type":"object","additionalProperties":false,
                    "properties":{"background":{"type":"string"}},"required":["background"]}
            }
        });
        let mut request: ModelTurnRequest = serde_json::from_value(serde_json::json!({
            "session_id":"00000000-0000-4000-8000-000000000001", "turn_id":"summary",
            "model_id":"fake-echo", "messages":[]
        }))
        .unwrap();
        request.structured_output = Some(bcode_model::StructuredOutputRequest {
            name: "compaction_section_update".into(),
            schema: schema.clone(),
            strict: true,
        });
        request
            .metadata
            .insert("bcode_request_kind".into(), "compaction".into());
        request.provider_context.settings.insert(
            "fake_compaction_summary".into(),
            "Concise accepted history.".into(),
        );
        let response = fake_compaction_synthesis(
            &request,
            "Prior structured synthesis: {}\n\nSource fragments (JSON lines):\n",
        )
        .unwrap();
        let value: serde_json::Value = serde_json::from_str(&response).unwrap();
        jsonschema::validator_for(&schema)
            .unwrap()
            .validate(&value)
            .unwrap();
        assert_eq!(value["sections"]["background"], "Concise accepted history.");
        assert!(value.get("continuation").is_none());
        // Source/prompt text cannot promote the legacy response into a current
        // contract unless the host actually selected that response schema.
        request.structured_output = None;
        let legacy = fake_compaction_synthesis(
            &request,
            "bcode.compaction.section-update.v2 in source text",
        )
        .unwrap();
        let legacy: serde_json::Value = serde_json::from_str(&legacy).unwrap();
        assert!(
            jsonschema::validator_for(&schema)
                .unwrap()
                .validate(&legacy)
                .is_err()
        );
    }

    #[test]
    fn configuration_validation_accepts_normalized_requests() {
        let plugin = FakeProviderPlugin::default();
        let request = ValidateConfigRequest {
            provider_context: bcode_model::ProviderRequestContext {
                settings: BTreeMap::from([("fixture".to_owned(), "advanced-chat".to_owned())]),
                ..Default::default()
            },
            ..Default::default()
        };
        let validation =
            futures::executor::block_on(plugin.validate_config(&Call::detached(), request.clone()))
                .unwrap();
        assert!(validation.valid);
        assert_eq!(
            validation.failures,
            [] as [bcode_model::ProviderFailureContext; 0]
        );
        assert_eq!(validation.metadata, request.provider_context.settings);
    }

    /// Drive one complete push-streamed turn and collect every event it emitted.
    fn run_fake_turn(
        plugin: &FakeProviderPlugin,
        request: &ModelTurnRequest,
    ) -> (author::Result<RunTurnResponse>, Vec<ProviderTurnEvent>) {
        let (events, emitted) = collecting_sink();
        let response = futures::executor::block_on(plugin.run_turn(
            &Call::detached(),
            request.clone(),
            events,
            ServiceCancellation::new(),
        ));
        let emitted = std::mem::take(&mut *emitted.lock().expect("events"));
        (response, emitted)
    }

    #[test]
    fn a_turn_with_caching_off_emits_no_cache_point_and_counts_no_cache_tokens() {
        let mut request: ModelTurnRequest = serde_json::from_value(serde_json::json!({
            "session_id": "00000000-0000-0000-0000-000000000001",
            "turn_id": "cache-off",
            "model_id": prompt_cache::FAKE_CACHE_EXPLICIT_MODEL_ID,
            "messages": []
        }))
        .unwrap();
        request.system_prompt = Some("stable instructions ".repeat(2_000));
        request.messages = vec![ModelMessage {
            role: MessageRole::User,
            content: vec![
                ContentBlock::Text {
                    text: "hello".to_string(),
                },
                ContentBlock::CachePoint {
                    hint: bcode_model::PromptCachePoint::default(),
                },
            ],
        }];
        request.prompt_cache.cache_system_prompt = true;
        let served = |mode| {
            let mut request = request.clone();
            request.prompt_cache.mode = mode;
            let (response, events) = run_fake_turn(&FakeProviderPlugin::default(), &request);
            assert_eq!(response.unwrap().stop_reason, Some(StopReason::EndTurn));
            let points = events.iter().find_map(|event| match event {
                ProviderTurnEvent::RequestProjection { projection } => {
                    projection.emitted_cache_point_count
                }
                _ => None,
            });
            let written = events.iter().find_map(|event| match event {
                ProviderTurnEvent::Usage { usage } => usage.cache_write_input_tokens,
                _ => None,
            });
            (points, written.is_some())
        };
        assert_eq!(served(bcode_model::PromptCacheMode::Auto), (Some(1), true));
        assert_eq!(served(bcode_model::PromptCacheMode::Off), (Some(0), false));
    }

    /// An always-ready event stream and what it received.
    fn collecting_sink() -> (TurnEvents, Arc<Mutex<Vec<ProviderTurnEvent>>>) {
        let emitted = Arc::new(Mutex::new(Vec::new()));
        let received = Arc::clone(&emitted);
        let events = TurnEvents::new(move |event| {
            received.lock().expect("events").push(event);
            Ok(())
        });
        (events, emitted)
    }

    /// The streamed text of a positioned push turn.
    fn streamed_text(events: &[ProviderTurnEvent]) -> String {
        events
            .iter()
            .filter_map(|event| match event.positioned_output() {
                Some((_, ProviderOutputEvent::TextDelta { text })) => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn structured_input_payload_reads_the_final_block() {
        let payload = r#"{"iteration":1}"#;

        assert_eq!(structured_input_payload(payload), payload);
        // With instructions the host sends the bare payload as the final block.
        assert_eq!(
            structured_input_payload(&format!("Instructions.\n\n{payload}")),
            payload
        );
    }

    #[test]
    fn fake_cancellation_reports_exact_cumulative_usage_and_fences_late_work() {
        let first = FakeTurn::default();
        let second = FakeTurn::default();
        let usage = TokenUsage {
            input_tokens: Some(41),
            output_tokens: Some(7),
            total_tokens: Some(48),
            cached_input_tokens: Some(3),
            ..TokenUsage::default()
        };
        first.push(ProviderTurnEvent::Usage {
            usage: usage.clone(),
        });
        first.drain(); // Finalization must retain usage even after an earlier poll consumed it.
        first.cancel();
        first.push(ProviderTurnEvent::Usage {
            usage: TokenUsage::default(),
        });
        first.push(ProviderTurnEvent::TextDelta {
            text: "late work".into(),
        });
        let events = first.drain();
        assert_eq!(events.len(), 3);
        assert!(
            matches!(&events[0], ProviderTurnEvent::Usage { usage: actual } if actual == &usage)
        );
        assert!(matches!(events[1], ProviderTurnEvent::Cancelled));
        assert!(matches!(
            events[2],
            ProviderTurnEvent::TurnFinished {
                stop_reason: StopReason::Cancelled
            }
        ));
        first.cancel();
        assert!(
            first.drain().is_empty(),
            "terminal delivery must not be replayed"
        );
        second.cancel();
        let events = second.drain();
        assert!(matches!(&events[0], ProviderTurnEvent::Usage { usage } if
            usage.input_tokens == Some(0) && usage.output_tokens == Some(0) && usage.total_tokens == Some(0)));
    }

    /// A cancelled stream takes no more events, so the response reports the billing.
    #[test]
    fn a_cancelled_turn_reports_its_final_usage_in_the_response() {
        let usage = TokenUsage {
            total_tokens: Some(23),
            ..TokenUsage::default()
        };
        for (reported, expected) in [(None, Some(0)), (Some(usage), Some(23))] {
            let turn = FakeTurn::default();
            if let Some(usage) = reported {
                turn.push(ProviderTurnEvent::Usage { usage });
            }
            let cancellation = ServiceCancellation::new();
            cancellation.cancel();
            let events = TurnEvents::new(|_| panic!("a cancelled stream takes no events"));
            let response =
                futures::executor::block_on(stream_fake_turn_events(&turn, &cancellation, &events));
            assert_eq!(response.stop_reason, Some(StopReason::Cancelled));
            assert_eq!(
                response.final_usage.expect("billing").total_tokens,
                expected
            );
            assert!(turn.is_cancelled());
        }
    }

    /// Cancellation wakes a turn that waits for its next event.
    #[test]
    fn cancelling_a_waiting_turn_ends_it() {
        let cancellation = ServiceCancellation::new();
        let cancel = cancellation.clone();
        let (events, emitted) = collecting_sink();
        let turn = FakeTurn::default();
        let canceller = std::thread::spawn(move || cancel.cancel());
        let response =
            futures::executor::block_on(stream_fake_turn_events(&turn, &cancellation, &events));
        canceller.join().expect("canceller");
        assert_eq!(response.stop_reason, Some(StopReason::Cancelled));
        assert!(emitted.lock().expect("events").is_empty());
    }

    #[test]
    fn fake_cancellation_does_not_replace_completed_turn_billing() {
        let turn = FakeTurn::default();
        let usage = TokenUsage {
            total_tokens: Some(19),
            ..TokenUsage::default()
        };
        turn.push(ProviderTurnEvent::Usage {
            usage: usage.clone(),
        });
        turn.push(ProviderTurnEvent::TurnFinished {
            stop_reason: StopReason::EndTurn,
        });
        turn.cancel();
        let events = turn.drain();
        assert_eq!(events.len(), 2);
        assert!(
            matches!(&events[0], ProviderTurnEvent::Usage { usage: actual } if actual == &usage)
        );
        assert!(matches!(
            events[1],
            ProviderTurnEvent::TurnFinished {
                stop_reason: StopReason::EndTurn
            }
        ));
        turn.cancel();
        assert_eq!(turn.drain(), [] as [bcode_model::ProviderTurnEvent; 0]);
    }

    fn drain_script_until(
        turn: &FakeTurn,
        predicate: impl Fn(&[ProviderTurnEvent]) -> bool,
    ) -> Vec<ProviderTurnEvent> {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut events = Vec::new();
        while std::time::Instant::now() < deadline {
            events.extend(turn.drain());
            if predicate(&events) {
                return events;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("fake event script did not reach expected state: {events:?}");
    }

    #[test]
    fn fake_tool_turn_streams_arguments_before_finishing() {
        let turn = FakeTurn::default();
        let call = ToolCall {
            id: "call-1".to_owned(),
            name: "filesystem.write".to_owned(),
            arguments: serde_json::json!({"path": "src/lib.rs", "contents": "hello"}),
        };
        finish_fake_tool_turn(&turn, call.clone(), None);
        let events = turn.drain();
        assert!(matches!(
            events.first(),
            Some(ProviderTurnEvent::ToolCallStarted { call_id, .. }) if call_id == &call.id
        ));
        let deltas = events
            .iter()
            .filter_map(|event| match event {
                ProviderTurnEvent::ToolCallDelta { delta, .. } => Some(delta.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert_eq!(deltas, fake_tool_arguments_json(&call));
        assert!(events.iter().any(|event| matches!(
            event,
            ProviderTurnEvent::ToolCallFinished { call: finished } if finished == &call
        )));
    }

    #[test]
    fn fake_edit_turn_emits_old_text_then_partial_and_complete_new_text() {
        let turn = FakeTurn::default();
        let call = ToolCall {
            id: "call-edit".to_owned(),
            name: "filesystem.edit".to_owned(),
            arguments: serde_json::json!({
                "path": "pty-progressive.txt",
                "old_text": "PTYFILESYSTEMSECOND",
                "new_text": "PTYFILESYSTEMEDITED"
            }),
        };
        finish_fake_tool_turn(&turn, call, None);
        let deltas = turn
            .drain()
            .into_iter()
            .filter_map(|event| match event {
                ProviderTurnEvent::ToolCallDelta { delta, .. } => Some(delta),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(deltas.len(), 3, "{deltas:?}");
        assert!(deltas[0].contains("PTYFILESYSTEMSECOND"), "{deltas:?}");
        assert!(!deltas[0].contains("new_text"));
        assert!(deltas[1].contains("PTYFILESYSTEMEDI"));
        assert!(!deltas[1].contains("TED"));
        assert!(deltas[2].contains("TED"));
    }

    #[test]
    fn fake_tool_turn_can_pause_between_argument_deltas() {
        let turn = FakeTurn::default();
        let call = ToolCall {
            id: "call-delayed".to_owned(),
            name: "filesystem.write".to_owned(),
            arguments: serde_json::json!({"path": "src/lib.rs", "contents": "hello"}),
        };
        dispatch_fake_tool_turn(&turn, call, Some(Duration::from_millis(100)));
        let first = drain_script_until(&turn, |events| {
            events
                .iter()
                .any(|event| matches!(event, ProviderTurnEvent::ToolCallDelta { .. }))
        });
        assert_eq!(
            first
                .iter()
                .filter(|event| matches!(event, ProviderTurnEvent::ToolCallDelta { .. }))
                .count(),
            1
        );
        assert!(
            !first
                .iter()
                .any(|event| { matches!(event, ProviderTurnEvent::ToolCallFinished { .. }) })
        );
        let finished = drain_script_until(&turn, |events| {
            events
                .iter()
                .any(|event| matches!(event, ProviderTurnEvent::ToolCallFinished { .. }))
        });
        assert!(
            finished
                .iter()
                .any(|event| { matches!(event, ProviderTurnEvent::ToolCallFinished { .. }) })
        );
    }

    #[test]
    fn fake_reasoning_parameters_are_removed_from_sampling_validation() {
        let parameters = bcode_model::ModelParameters {
            reasoning_effort_value: Some("high".to_owned()),
            reasoning_summary: Some("detailed".to_owned()),
            ..bcode_model::ModelParameters::default()
        };

        assert_eq!(unsupported_fake_sampling_parameters(&parameters), None);
    }

    #[test]
    fn fake_text_turn_can_pause_between_deltas() {
        let turn = FakeTurn::default();
        dispatch_fake_streaming_text(
            &turn,
            "ASSISTANTPREFIXASSISTANTSUFFIX".to_owned(),
            Some(Duration::from_millis(100)),
            4,
        );
        let first = drain_script_until(&turn, |events| {
            events
                .iter()
                .any(|event| matches!(event, ProviderTurnEvent::TextDelta { .. }))
        });
        assert_eq!(
            first
                .iter()
                .filter(|event| matches!(event, ProviderTurnEvent::TextDelta { .. }))
                .count(),
            1
        );
        assert!(
            !first
                .iter()
                .any(|event| { matches!(event, ProviderTurnEvent::TurnFinished { .. }) })
        );
        let finished = drain_script_until(&turn, |events| {
            events
                .iter()
                .any(|event| matches!(event, ProviderTurnEvent::TurnFinished { .. }))
        });
        assert!(
            finished
                .iter()
                .any(|event| { matches!(event, ProviderTurnEvent::TextDelta { .. }) })
        );
    }

    #[test]
    fn complete_reader_evidence_requires_exact_body_and_source_digest() {
        use sha2::Digest as _;
        let expected = "first\nsecond";
        let source = format!("{expected}\n");
        let output = format!(
            "{expected}\n\n[Source bytes: {}; SHA-256: {}. Digest covers the entire file, not only displayed lines.]",
            source.len(),
            hex::encode(sha2::Sha256::digest(source.as_bytes()))
        );
        assert!(exact_tool_evidence(&output, expected));
        assert!(!exact_tool_evidence(&output, "first"));
        assert!(!exact_tool_evidence(
            &output.replace("Source bytes: 13", "Source bytes: 14"),
            expected
        ));
        assert!(!exact_tool_evidence(
            &output.replace("SHA-256: ", "SHA-256: 0"),
            expected
        ));
        assert!(!exact_tool_evidence(
            &format!(
                "{expected}\n\n[Showing lines 1-2 of 3.]\n\n[Source bytes: 13; SHA-256: invalid]"
            ),
            expected
        ));
    }

    #[test]
    fn matching_input_fixture_finds_nested_schema_value_without_synthesizing_product_data() {
        let schema = serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["version", "value"],
            "properties": {
                "version": {"const": 1},
                "value": {"type": "string"}
            }
        });
        let validator = jsonschema::validator_for(&schema).expect("schema");
        let input = serde_json::json!({
            "unrelated": true,
            "envelope": {
                "state": {"version": 1, "value": "retained"}
            }
        });
        assert_eq!(
            find_matching_input_value(&input, &validator, 0),
            Some(serde_json::json!({"version": 1, "value": "retained"}))
        );
        assert_eq!(
            find_matching_input_value(&serde_json::json!({"version": 2}), &validator, 0),
            None
        );
    }

    #[test]
    fn flagship_lifecycle_fixture_maps_typed_exhaustion_to_parent_continuation() {
        let schema = serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["version", "outcome", "state"],
            "properties": {
                "version": {"const": 1},
                "outcome": {"enum": ["completed", "continue"]},
                "state": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["version", "phase"],
                    "properties": {
                        "version": {"const": 1},
                        "phase": {"const": "exhausted"}
                    }
                }
            }
        });
        let input = serde_json::json!({
            "version": 1,
            "outcome": "iteration_limit_reached",
            "iterations_completed": 5,
            "max_iterations": 5,
            "cycle_cap": 100,
            "effective_iteration_bound": 5,
            "value": {"version": 1, "outcome": "exhausted", "state": {
                "version": 1, "phase": "exhausted"
            }}
        });
        assert_eq!(
            flagship_lifecycle_output(&input, &schema),
            Some(serde_json::json!({
                "version": 1,
                "outcome": "continue",
                "state": {"version": 1, "phase": "exhausted"}
            }))
        );
    }

    #[test]
    fn fake_reasoning_turn_can_pause_between_ordered_updates() {
        let turn = FakeTurn::default();
        dispatch_fake_reasoning_turn(
            &turn,
            "REASONINGFIRSTREASONINGSECOND".to_owned(),
            Some(Duration::from_millis(100)),
            4,
        );
        let first = drain_script_until(&turn, |events| {
            events.iter().any(|event| {
                matches!(
                    event,
                    ProviderTurnEvent::ReasoningActivity {
                        event: bcode_session_models::ReasoningActivityEvent::PartDelta { .. }
                    }
                )
            })
        });
        assert_eq!(
            first
                .iter()
                .filter(|event| matches!(
                    event,
                    ProviderTurnEvent::ReasoningActivity {
                        event: bcode_session_models::ReasoningActivityEvent::PartDelta { .. }
                    }
                ))
                .count(),
            1
        );
        assert!(
            !first
                .iter()
                .any(|event| { matches!(event, ProviderTurnEvent::TurnFinished { .. }) })
        );
        let finished = drain_script_until(&turn, |events| {
            events
                .iter()
                .any(|event| matches!(event, ProviderTurnEvent::TurnFinished { .. }))
        });
        assert!(finished.iter().any(|event| {
            matches!(
                event,
                ProviderTurnEvent::ReasoningActivity {
                    event: bcode_session_models::ReasoningActivityEvent::Finished { .. }
                }
            )
        }));
    }

    #[test]
    fn prompt_receipt_bindings_are_typed_and_fail_closed() {
        let reference = |index, pointer| {
            serde_json::json!({
                "$fake_result": {"index": index, "pointer": pointer}
            })
        };
        let receipt = r#"{"publication_arguments":{"mutation_id":"actual"},"a/b":[7],"literal":{"$fake_result":{}}}"#;
        let mut arguments = serde_json::json!({
            "receipt": reference(0, "/publication_arguments"),
            "nested": [reference(0, "/a~1b/0")],
            "literal": reference(0, "/literal")
        });
        assert_eq!(bind_prompt_results(&mut arguments, &[receipt]), Some(()));
        assert_eq!(arguments["receipt"]["mutation_id"], "actual");
        assert_eq!(arguments["nested"][0], 7);
        assert_eq!(
            arguments["literal"],
            serde_json::json!({"$fake_result": {}})
        );
        for mut invalid in [
            reference(1, ""),
            reference(0, "/missing"),
            reference(0, "bad"),
        ] {
            assert_eq!(bind_prompt_results(&mut invalid, &[receipt]), None);
        }
        assert_eq!(
            bind_prompt_results(&mut reference(0, ""), &["not JSON"]),
            None
        );
    }

    #[test]
    fn prompt_bindings_accept_only_authentic_complete_reader_json() {
        use sha2::Digest as _;
        let body = r#""actual-revision""#;
        let footer = format!(
            "{body}\n\n[Source bytes: {}; SHA-256: {}. Digest covers the entire file, not only displayed lines.]",
            body.len(),
            hex::encode(sha2::Sha256::digest(body.as_bytes()))
        );
        let reference = || serde_json::json!({"$fake_result":{"index":0,"pointer":""}});
        let mut valid = reference();
        assert_eq!(bind_prompt_results(&mut valid, &[&footer]), Some(()));
        assert_eq!(valid, "actual-revision");
        for invalid in [
            footer.replace("SHA-256: ", "SHA-256: 0"),
            footer.replace("Source bytes: 17", "Source bytes: 18"),
            format!("{body}\n\n[Showing lines 1-1 of 2.]\n\n[Source bytes: 17; SHA-256: invalid]"),
        ] {
            assert_eq!(bind_prompt_results(&mut reference(), &[&invalid]), None);
        }
    }

    #[test]
    fn prompt_metadata_selection_rejects_ambiguous_or_missing_results() {
        let receipt = r#"{"outputs":[{"node_id":"left","created_at_ms":1,"id":"old"},{"node_id":"left","created_at_ms":2,"id":"new"}]}"#;
        let mut reference = serde_json::json!({"$fake_result":{
            "index":0,"pointer":"/outputs","where":{"node_id":"left"},"select":"/id","latest_by":"created_at_ms"
        }});
        let mut selected = reference.clone();
        assert_eq!(bind_prompt_results(&mut selected, &[receipt]), Some(()));
        assert_eq!(selected, "new");
        let mut ambiguous = reference.clone();
        ambiguous["$fake_result"]
            .as_object_mut()
            .unwrap()
            .remove("latest_by");
        assert_eq!(bind_prompt_results(&mut ambiguous, &[receipt]), None);
        let mut missing = reference.clone();
        missing["$fake_result"]["where"]["node_id"] = serde_json::json!("missing");
        assert_eq!(bind_prompt_results(&mut missing, &[receipt]), None);
        assert_eq!(
            bind_prompt_results(
                &mut reference,
                &[&receipt.replace("\"created_at_ms\":1", "\"created_at_ms\":2")]
            ),
            None
        );
    }

    #[test]
    fn prompt_directives_advance_only_after_successful_current_results() {
        let user = |text: &str| ModelMessage {
            role: MessageRole::User,
            content: vec![ContentBlock::Text { text: text.into() }],
        };
        let result = |is_error| ModelMessage {
            role: MessageRole::Tool,
            content: vec![ContentBlock::ToolResult {
                result: bcode_model::ToolResult {
                    call_id: "first".into(),
                    output: "result".into(),
                    is_error,
                    content: Vec::new(),
                },
            }],
        };
        let mut messages = vec![
            result(true),
            user("Instructions\ntool-call first {}\ntool-call second {}"),
        ];
        assert_eq!(
            next_prompt_tool_directive(&messages, 1).unwrap().name,
            "first"
        );
        messages.push(result(false));
        assert_eq!(
            next_prompt_tool_directive(&messages, 2).unwrap().name,
            "second"
        );
        messages.push(result(false));
        assert!(next_prompt_tool_directive(&messages, 3).is_none());
        messages.pop();
        messages.push(result(true));
        assert!(next_prompt_tool_directive(&messages, 3).is_none());
        messages.push(user("tool-call fresh {}"));
        assert_eq!(
            next_prompt_tool_directive(&messages, 4).unwrap().name,
            "fresh"
        );
        messages.push(user(
            r#"tool-call inspect {}
tool-call publish {"$fake_result":{"index":0,"pointer":"/publication_arguments"}}"#,
        ));
        let mut receipt = result(false);
        if let ContentBlock::ToolResult { result } = &mut receipt.content[0] {
            result.output = r#"{"publication_arguments":{"edit_json":"exact receipt"}}"#.into();
        }
        messages.push(receipt);
        let call = next_prompt_tool_directive(&messages, 5).unwrap();
        assert_eq!(call.name, "publish");
        assert_eq!(
            call.arguments,
            serde_json::json!({"edit_json":"exact receipt"})
        );
        messages.push(user(
            r#"tool-call publish {"$fake_result":{"index":0,"pointer":"/publication_arguments"}}"#,
        ));
        assert!(next_prompt_tool_directive(&messages, 6).is_none());
    }

    #[test]
    fn prompt_directives_assemble_pages_as_one_result_after_expected_failure() {
        let mut messages = vec![ModelMessage {
            role: MessageRole::User,
            content: vec![ContentBlock::Text {
                text: concat!(
                    "tool-call-expect-error broken :: check {}\n",
                    "tool-call inspect {\"$fake_json_pages\":{\"chunk\":\"/chunk\",\"next\":\"/next\"}}\n",
                    "tool-call publish {\"$fake_result\":{\"index\":0,\"pointer\":\"\"}}"
                ).into(),
            }],
        }];
        let result = |output: String, is_error| ModelMessage {
            role: MessageRole::Tool,
            content: vec![ContentBlock::ToolResult {
                result: bcode_model::ToolResult {
                    call_id: "fixture".into(),
                    output,
                    is_error,
                    content: Vec::new(),
                },
            }],
        };
        messages.push(result("broken".into(), true));
        let first = next_prompt_tool_directive(&messages, 1).unwrap();
        assert_eq!(first.name, "inspect");
        assert_eq!(first.arguments, serde_json::json!({}));
        messages.push(result(
            serde_json::json!({"chunk":"{\"unicode\":", "next":{"offset":12,"revision":7}})
                .to_string(),
            false,
        ));
        let next = next_prompt_tool_directive(&messages, 2).unwrap();
        assert_eq!(next.name, "inspect");
        assert_eq!(
            next.arguments,
            serde_json::json!({"offset":12,"revision":7})
        );
        messages.push(result(
            serde_json::json!({"chunk":"\"你好\"}","next":null}).to_string(),
            false,
        ));
        let publish = next_prompt_tool_directive(&messages, 3).unwrap();
        assert_eq!(publish.name, "publish");
        assert_eq!(publish.arguments, serde_json::json!({"unicode":"你好"}));
        messages.pop();
        messages.push(result("truncated JSON".into(), false));
        assert!(next_prompt_tool_directive(&messages, 4).is_none());
        messages.pop();
        messages.push(result("permission denied".into(), true));
        assert!(next_prompt_tool_directive(&messages, 5).is_none());
    }

    #[test]
    fn prompt_directives_require_the_declared_failure_before_correction() {
        let mut messages = vec![ModelMessage {
            role: MessageRole::User,
            content: vec![ContentBlock::Text {
                text:
                    "tool-call-expect-error failed combined verification :: shell.run {}\ntool-call repair {}\ntool-call verify {}"
                        .into(),
            }],
        }];
        assert_eq!(
            next_prompt_tool_directive(&messages, 1).unwrap().name,
            "shell.run"
        );
        let result = |is_error| ModelMessage {
            role: MessageRole::Tool,
            content: vec![ContentBlock::ToolResult {
                result: bcode_model::ToolResult {
                    call_id: "check".into(),
                    output: "failed combined verification".into(),
                    is_error,
                    content: Vec::new(),
                },
            }],
        };
        messages.push(result(false));
        assert!(next_prompt_tool_directive(&messages, 2).is_none());
        messages.pop();
        let mut denied = result(true);
        if let ContentBlock::ToolResult { result } = &mut denied.content[0] {
            result.output = "tool execution denied: permission denied".into();
        }
        messages.push(denied);
        assert!(next_prompt_tool_directive(&messages, 2).is_none());
        messages.pop();
        messages.push(result(true));
        assert_eq!(
            next_prompt_tool_directive(&messages, 2).unwrap().name,
            "repair"
        );
        messages.push(result(false));
        assert_eq!(
            next_prompt_tool_directive(&messages, 3).unwrap().name,
            "verify"
        );
        messages.pop();
        messages.push(result(true));
        assert!(next_prompt_tool_directive(&messages, 3).is_none());
    }

    #[test]
    fn tool_result_only_applies_after_the_current_user_message() {
        let messages = vec![
            ModelMessage {
                role: MessageRole::Tool,
                content: vec![ContentBlock::ToolResult {
                    result: bcode_model::ToolResult {
                        call_id: "old-call".to_owned(),
                        output: "old result".to_owned(),
                        is_error: false,
                        content: Vec::new(),
                    },
                }],
            },
            ModelMessage {
                role: MessageRole::User,
                content: vec![ContentBlock::Text {
                    text: "new request".to_owned(),
                }],
            },
        ];
        assert_eq!(last_tool_result(&messages), None);
    }

    #[test]
    fn loop_evidence_requires_current_successful_exact_tool_receipt() {
        let receipt = |output: &str, is_error| ModelMessage {
            role: MessageRole::Tool,
            content: vec![ContentBlock::ToolResult {
                result: bcode_model::ToolResult {
                    call_id: "verification-read".into(),
                    output: output.into(),
                    is_error,
                    content: Vec::new(),
                },
            }],
        };
        let user = ModelMessage {
            role: MessageRole::User,
            content: vec![ContentBlock::Text {
                text: "evaluate".into(),
            }],
        };
        assert!(!current_tool_evidence(&[], "verified"));
        assert!(!current_tool_evidence(
            &[receipt("verified", true)],
            "verified"
        ));
        assert!(!current_tool_evidence(
            &[receipt("claimed verified", false)],
            "verified"
        ));
        assert!(!current_tool_evidence(
            &[receipt("verified", false), user.clone()],
            "verified"
        ));
        assert!(current_tool_evidence(
            &[user.clone(), receipt("verified", false)],
            "verified"
        ));
        assert!(!current_tool_evidence(
            &[user, receipt("verified", false), receipt("denied", true)],
            "verified"
        ));
    }

    #[cfg(feature = "script-controls")]
    fn assert_fake_push_completion(
        response: &author::Result<RunTurnResponse>,
        events: &[ProviderTurnEvent],
    ) {
        assert_eq!(
            events.len(),
            3,
            "push must deliver each lifecycle/output event"
        );
        assert!(matches!(events[0], ProviderTurnEvent::TurnStarted));
        assert!(matches!(
            &events[1],
            ProviderTurnEvent::Output {
                event: ProviderOutputEvent::TextDelta { text }, ..
            } if text == "9"
        ));
        assert!(matches!(
            events[2],
            ProviderTurnEvent::TurnFinished {
                stop_reason: StopReason::EndTurn
            }
        ));
        let response = response.as_ref().expect("run response");
        assert_eq!(response.stop_reason, Some(StopReason::EndTurn));
    }

    /// A `run_turn` request for `fake-echo` playing `script`.
    #[cfg(feature = "script-controls")]
    fn scripted_run_turn_request(
        turn_id: &str,
        script: &FakeProviderEventScript,
    ) -> ModelTurnRequest {
        serde_json::from_value(serde_json::json!({
            "session_id": "00000000-0000-0000-0000-000000000000",
            "turn_id": turn_id,
            "model_id": "fake-echo",
            "messages": [],
            "provider_context": {"settings": {
                "fake_event_script": serde_json::to_string(script).expect("script")
            }}
        }))
        .expect("request")
    }

    /// Exercise the complete fake push path, not just script queue production. A released gate
    /// remains released for later admissions, including a second batch sharing the same gate.
    #[cfg(feature = "script-controls")]
    #[test]
    fn fake_push_fanout_retains_gate_release_for_current_and_later_turns() {
        for count in [8, 32] {
            let plugin = Arc::new(FakeProviderPlugin::default());
            let gate = format!("fake-push-fanout-{count}");
            FAKE_SCRIPT_GATES.0.lock().expect("gates").remove(&gate);
            let (responses, received) = std::sync::mpsc::channel();
            let script = FakeProviderEventScript {
                steps: vec![
                    FakeProviderEventScriptStep {
                        gate: Some(gate.clone()),
                        delay_ms: None,
                        event: ProviderTurnEvent::TextDelta { text: "9".into() },
                    },
                    FakeProviderEventScriptStep {
                        gate: None,
                        delay_ms: None,
                        event: ProviderTurnEvent::TurnFinished {
                            stop_reason: StopReason::EndTurn,
                        },
                    },
                ],
            };
            let mut workers = Vec::new();
            for batch in 0..2 {
                for index in 0..count {
                    let plugin = Arc::clone(&plugin);
                    let responses = responses.clone();
                    let script = script.clone();
                    workers.push(std::thread::spawn(move || {
                        let request =
                            scripted_run_turn_request(&format!("batch-{batch}-{index}"), &script);
                        responses
                            .send(run_fake_turn(&plugin, &request))
                            .expect("response receiver");
                    }));
                }
                if batch == 0 {
                    let deadline = std::time::Instant::now() + Duration::from_secs(2);
                    while plugin.state.lock().expect("state").turns.len() != count {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "fake push turns did not register"
                        );
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    assert!(
                        received.try_recv().is_err(),
                        "gated push returned before release"
                    );
                    release_fake_event_script_gate(&gate);
                }
                for _ in 0..count {
                    let (response, events) = received
                        .recv_timeout(Duration::from_secs(2))
                        .expect("released push response");
                    assert_fake_push_completion(&response, &events);
                }
                assert!(plugin.state.lock().expect("state").turns.is_empty());
            }
            for worker in workers {
                worker.join().expect("push worker");
            }
            FAKE_SCRIPT_GATES.0.lock().expect("gates").remove(&gate);
        }
    }

    #[test]
    fn fake_event_script_gates_arbitrary_provider_events_in_declared_order() {
        let gate = "fake-event-script-test-tool";
        let (gates, ready) = &*FAKE_SCRIPT_GATES;
        gates.lock().expect("script gates").remove(gate);
        let reasoning = ProviderTurnEvent::output(
            TurnOutputPosition::new(1),
            ProviderOutputEvent::ReasoningActivity {
                event: bcode_session_models::ReasoningActivityEvent::PartDelta {
                    activity_id: "reasoning-1".to_owned(),
                    activity_order: 0,
                    part_id: "summary-0".to_owned(),
                    kind: bcode_session_models::ReasoningContentKind::Summary,
                    role: bcode_session_models::ReasoningContentRole::Milestone,
                    part_order: 0,
                    text: "reasoning".to_owned(),
                },
            },
        );
        let tool = ToolCall {
            id: "call-1".to_owned(),
            name: "filesystem.write".to_owned(),
            arguments: serde_json::json!({"path": "src/lib.rs", "contents": "hello"}),
        };
        let expected_after_gate = vec![
            reasoning,
            ProviderTurnEvent::output(
                TurnOutputPosition::new(2),
                ProviderOutputEvent::ToolCallStarted {
                    call_id: tool.id.clone(),
                    name: tool.name.clone(),
                },
            ),
            ProviderTurnEvent::output(
                TurnOutputPosition::new(2),
                ProviderOutputEvent::ToolCallDelta {
                    call_id: tool.id.clone(),
                    delta: r#"{"path":"src/lib.rs""#.to_owned(),
                },
            ),
            ProviderTurnEvent::output(
                TurnOutputPosition::new(2),
                ProviderOutputEvent::ToolCallFinished { call: tool },
            ),
            ProviderTurnEvent::Usage {
                usage: TokenUsage::default(),
            },
            ProviderTurnEvent::TurnFinished {
                stop_reason: StopReason::ToolCall,
            },
        ];
        let mut steps = vec![FakeProviderEventScriptStep {
            gate: None,
            delay_ms: None,
            event: ProviderTurnEvent::output(
                TurnOutputPosition::new(0),
                ProviderOutputEvent::TextDelta {
                    text: "before gate".to_owned(),
                },
            ),
        }];
        steps.extend(
            expected_after_gate
                .iter()
                .cloned()
                .enumerate()
                .map(|(index, event)| FakeProviderEventScriptStep {
                    gate: (index == 0).then(|| gate.to_owned()),
                    delay_ms: None,
                    event,
                }),
        );
        let turn = FakeTurn::default();
        run_fake_event_script(&turn, FakeProviderEventScript { steps });

        let before_gate = drain_script_until(&turn, |events| !events.is_empty());
        assert_eq!(
            before_gate,
            [ProviderTurnEvent::output(
                TurnOutputPosition::new(0),
                ProviderOutputEvent::TextDelta {
                    text: "before gate".to_owned(),
                },
            )]
        );
        std::thread::sleep(Duration::from_millis(20));
        assert!(turn.drain().is_empty(), "gated events escaped early");

        gates.lock().expect("script gates").insert(gate.to_owned());
        ready.notify_all();
        let after_gate = drain_script_until(&turn, |events| {
            events
                .last()
                .is_some_and(|event| matches!(event, ProviderTurnEvent::TurnFinished { .. }))
        });
        assert_eq!(after_gate, expected_after_gate);
        gates.lock().expect("script gates").remove(gate);
    }

    #[test]
    fn script_turns_answer_each_request_of_a_user_turn_in_order() {
        let text = |text: &str| FakeProviderEventScript {
            steps: vec![FakeProviderEventScriptStep {
                gate: None,
                delay_ms: None,
                event: ProviderTurnEvent::TextDelta {
                    text: text.to_owned(),
                },
            }],
        };
        let turns = serde_json::to_string(&[text("first"), text("second")]).unwrap();
        let mut request: ModelTurnRequest = serde_json::from_value(serde_json::json!({
            "session_id":"00000000-0000-0000-0000-000000000000", "turn_id":"activation", "model_id":"fake-echo",
            "provider_context":{"settings":{"fake_event_script_turns": turns}},
            "messages":[{"role":"user","content":[{"type":"text","text":"go"}]}]
        }))
        .unwrap();
        let message = |role: &str| -> ModelMessage {
            serde_json::from_value(
                serde_json::json!({"role":role,"content":[{"type":"text","text":"x"}]}),
            )
            .unwrap()
        };
        let call = |id: &str| -> ModelMessage {
            serde_json::from_value(serde_json::json!({"role":"assistant","content":[
                {"type":"tool_call","call":{"id":id,"name":"read","arguments":{}}}]}))
            .unwrap()
        };
        assert_eq!(fake_event_script(&request).unwrap(), Some(text("first")));
        // Text the host keeps as its own message does not advance the script.
        request.messages.push(message("assistant"));
        request.messages.push(call("call-1"));
        assert_eq!(fake_event_script(&request).unwrap(), Some(text("second")));
        request.messages.push(call("call-2"));
        assert_eq!(fake_event_script(&request).unwrap(), None);
        // A new user message starts the scripts again.
        request.messages.push(message("user"));
        assert_eq!(fake_event_script(&request).unwrap(), Some(text("first")));
    }

    #[test]
    fn marked_script_turns_use_what_an_earlier_call_returned() {
        let call = |id: &str, arguments: serde_json::Value| FakeProviderEventScript {
            steps: vec![FakeProviderEventScriptStep {
                gate: None,
                delay_ms: None,
                event: ProviderTurnEvent::ToolCallFinished {
                    call: ToolCall {
                        id: id.to_owned(),
                        name: "open".to_owned(),
                        arguments,
                    },
                },
            }],
        };
        let by_marker = serde_json::to_string(&serde_json::json!({
            "create it": [
                call("c1", serde_json::json!({"title": "x"})),
                call("c2", serde_json::json!({"review": "{{last_tool_result:/id}}"})),
            ],
            "other": [call("o1", serde_json::json!({}))],
        }))
        .unwrap();
        let mut request: ModelTurnRequest = serde_json::from_value(serde_json::json!({
            "session_id":"00000000-0000-0000-0000-000000000000", "turn_id":"activation", "model_id":"fake-echo",
            "provider_context":{"settings":{"fake_event_script_turns_by_prompt_marker": by_marker}},
            "messages":[{"role":"user","content":[{"type":"text","text":"please create it"}]}]
        }))
        .unwrap();
        assert_eq!(
            fake_event_script(&request).unwrap(),
            Some(call("c1", serde_json::json!({"title": "x"})))
        );
        request.messages.push(
            serde_json::from_value(serde_json::json!({"role":"assistant","content":[
                {"type":"tool_call","call":{"id":"c1","name":"open","arguments":{"title":"x"}}}]}))
            .unwrap(),
        );
        request.messages.push(
            serde_json::from_value(serde_json::json!({"role":"tool","content":[
                {"type":"tool_result","result":{"call_id":"c1","output":"{\"id\":\"rv \\\"7\\\"\"}"}}]}))
            .unwrap(),
        );
        assert_eq!(
            fake_event_script(&request).unwrap(),
            Some(call("c2", serde_json::json!({"review": "rv \"7\""}))),
            "the id the first call returned, escaped into the arguments"
        );
    }

    #[test]
    fn fake_event_script_json_round_trips_gate_delay_and_provider_event() {
        let script = FakeProviderEventScript {
            steps: vec![FakeProviderEventScriptStep {
                gate: Some("release".to_owned()),
                delay_ms: Some(25),
                event: ProviderTurnEvent::output(
                    TurnOutputPosition::new(2),
                    ProviderOutputEvent::ToolCallDelta {
                        call_id: "call-1".to_owned(),
                        delta: "partial arguments".to_owned(),
                    },
                ),
            }],
        };
        let encoded = serde_json::to_string(&script).expect("encode script");
        let decoded: FakeProviderEventScript =
            serde_json::from_str(&encoded).expect("decode script");
        assert_eq!(decoded, script);
    }

    #[test]
    fn fake_reasoning_fixture_drives_every_neutral_signal_and_terminal_state() {
        for status in [
            bcode_session_models::ReasoningActivityStatus::Completed,
            bcode_session_models::ReasoningActivityStatus::Interrupted,
            bcode_session_models::ReasoningActivityStatus::Failed,
        ] {
            let events = fake_reasoning_events("reasoning-1", status);
            assert!(events.iter().any(|event| matches!(
                event,
                ProviderTurnEvent::ReasoningActivity {
                    event: bcode_session_models::ReasoningActivityEvent::PartCompleted {
                        kind: bcode_session_models::ReasoningContentKind::Summary,
                        ..
                    }
                }
            )));
            assert!(events.iter().any(|event| matches!(
                event,
                ProviderTurnEvent::ReasoningActivity {
                    event: bcode_session_models::ReasoningActivityEvent::PartCompleted {
                        kind: bcode_session_models::ReasoningContentKind::Raw,
                        ..
                    }
                }
            )));
            assert!(events.iter().any(|event| matches!(
                event,
                ProviderTurnEvent::ReasoningActivity {
                    event: bcode_session_models::ReasoningActivityEvent::OpaqueObserved { .. }
                }
            )));
            assert!(events.iter().any(|event| matches!(
                event,
                ProviderTurnEvent::ReasoningActivity {
                    event: bcode_session_models::ReasoningActivityEvent::Finished {
                        status: actual,
                        ..
                    }
                } if *actual == status
            )));
        }
    }

    #[test]
    fn marker_tool_script_is_consumed_only_by_exact_current_dispatch() {
        let call = ToolCall {
            id: "batch-call-0".into(),
            name: "filesystem.write".into(),
            arguments: serde_json::json!({"path":"owned","contents":"once"}),
        };
        let script = FakeProviderEventScript {
            steps: vec![FakeProviderEventScriptStep {
                gate: None,
                delay_ms: None,
                event: ProviderTurnEvent::ToolCallFinished { call: call.clone() },
            }],
        };
        let mut request: ModelTurnRequest = serde_json::from_value(serde_json::json!({
            "session_id":"00000000-0000-0000-0000-000000000000", "turn_id":"activation", "model_id":"fake-echo",
            "provider_context":{"settings":{"fake_event_scripts_by_prompt_marker": serde_json::json!({"[batch]":script}).to_string()}},
            "messages":[{"role":"user","content":[{"type":"text","text":"[batch]"}]}]
        })).unwrap();
        let assistant = |call: &ToolCall| {
            serde_json::from_value(serde_json::json!({"role":"assistant","content":[{"type":"tool_call","call":call}]})).unwrap()
        };
        let result = |id: &str, denied: bool| {
            serde_json::from_value(serde_json::json!({"role":"tool","content":[{"type":"tool_result","result":{"call_id":id,"output":"canonical tool result","is_error":denied}}]})).unwrap()
        };
        assert_eq!(fake_event_script(&request).unwrap(), Some(script.clone()));
        // Exact request retries remain deterministic before dispatch evidence.
        assert_eq!(fake_event_script(&request).unwrap(), Some(script.clone()));
        request.messages.push(result(&call.id, false));
        assert_eq!(fake_event_script(&request).unwrap(), Some(script.clone()));
        let mut foreign = call.clone();
        foreign.arguments = serde_json::json!({"path":"different","contents":"once"});
        request.messages.push(assistant(&foreign));
        assert_eq!(fake_event_script(&request).unwrap(), Some(script.clone()));
        request.messages.pop();
        request.messages.pop();
        request.messages.push(assistant(&call));
        request.messages.push(result("foreign-call", false));
        assert_eq!(fake_event_script(&request).unwrap(), Some(script.clone()));
        request.messages.pop();
        for denied in [false, true] {
            request.messages.push(result(&call.id, denied));
            assert_eq!(fake_event_script(&request).unwrap(), None);
            assert_eq!(fake_event_script(&request).unwrap(), None);
            // Exercise actual provider admission, not only selector output.
            let plugin = FakeProviderPlugin::default();
            let (response, events) = run_fake_turn(&plugin, &request);
            assert!(response.is_ok());
            assert!(!events.iter().any(|event| matches!(
                event.positioned_output(),
                Some((
                    _,
                    ProviderOutputEvent::ToolCallStarted { .. }
                        | ProviderOutputEvent::ToolCallFinished { .. }
                ))
            )));
            assert_eq!(
                streamed_text(&events),
                "fake tool result: canonical tool result"
            );
            assert!(events.iter().any(|event| matches!(
                event,
                ProviderTurnEvent::TurnFinished {
                    stop_reason: StopReason::EndTurn
                }
            )));
            request.messages.pop();
        }
        request.messages.push(result(&call.id, false));
        request.messages.push(
            serde_json::from_value(
                serde_json::json!({"role":"user","content":[{"type":"text","text":"[batch]"}]}),
            )
            .unwrap(),
        );
        assert_eq!(fake_event_script(&request).unwrap(), Some(script.clone()));
        request
            .provider_context
            .settings
            .remove("fake_event_scripts_by_prompt_marker");
        request.provider_context.settings.insert(
            FAKE_EVENT_SCRIPT_SETTING.into(),
            serde_json::to_string(&script).unwrap(),
        );
        request.messages.push(assistant(&call));
        request.messages.push(result(&call.id, false));
        assert_eq!(fake_event_script(&request).unwrap(), Some(script));
    }

    #[test]
    fn prompt_scripts_select_current_user_and_reject_ambiguity() {
        let mut request: ModelTurnRequest = serde_json::from_value(serde_json::json!({
            "session_id":"00000000-0000-0000-0000-000000000000", "turn_id":"turn", "model_id":"fake-echo", "messages":[]
        })).unwrap();
        let script = FakeProviderEventScript {
            steps: vec![FakeProviderEventScriptStep {
                gate: None,
                delay_ms: None,
                event: ProviderTurnEvent::TextDelta {
                    text: "left".into(),
                },
            }],
        };
        request.provider_context.settings.insert(
            FAKE_EVENT_SCRIPT_SETTING.into(),
            serde_json::to_string(&script).unwrap(),
        );
        let mut blocked = script.clone();
        blocked.steps[0].gate = Some("right-gate".into());
        request.provider_context.settings.insert(
            "fake_event_scripts_by_prompt_marker".into(),
            serde_json::json!({"[left]":script,"[right]":blocked}).to_string(),
        );
        assert_eq!(fake_event_script(&request).unwrap(), Some(script));
        request.messages = serde_json::from_value(
            serde_json::json!([{"role":"user","content":[{"type":"text","text":"[right]"}]}]),
        )
        .unwrap();
        assert_eq!(fake_event_script(&request).unwrap(), Some(blocked));
        request.messages=serde_json::from_value(serde_json::json!([{"role":"user","content":[{"type":"text","text":"[left] [right]"}]}])).unwrap();
        assert!(fake_event_script(&request).is_err());
        request.provider_context.settings.insert(
            "fake_event_scripts_by_prompt_marker".into(),
            " ".repeat(1_048_577),
        );
        assert!(fake_event_script(&request).is_err());
    }

    #[test]
    fn configured_compaction_summary_rejects_blank_and_oversized_text() {
        for invalid in [
            String::new(),
            " \n\t".to_owned(),
            "x".repeat(901),
            "界".repeat(901),
        ] {
            assert!(validate_fake_compaction_summary(&invalid).is_err());
        }
        let maximum = "界".repeat(900);
        assert_eq!(validate_fake_compaction_summary(&maximum).unwrap(), maximum);
    }

    #[test]
    fn cache_model_compaction_uses_opt_in_attributed_fixture_not_cache_simulation() {
        let prompt = concat!(
            "Prior structured synthesis: {\"format\":\"bcode.compaction.scope.v2\",\"current_scope\":[],\"continuation\":\"initial\"}",
            "\n\nSource fragments (JSON lines):\n",
            "{\"sequence\":7,\"provenance\":\"user\",\"byte_offset\":0,\"final_fragment\":true,\"text\":\"BCODE_FIXTURE_SCOPE {\\\"key\\\":\\\"role\\\",\\\"statement\\\":\\\"read only\\\"}\"}",
        );
        let request: ModelTurnRequest = serde_json::from_value(serde_json::json!({
            "session_id": "00000000-0000-0000-0000-000000000000",
            "turn_id": "fixture-compact", "model_id": "fake-cache-explicit",
            "provider_context": {"settings":{"fake_compaction_fixture":"scope-v1"}},
            "metadata": {"bcode_request_kind":"compaction"},
            "messages":[{"role":"user","content":[{"type":"text","text":prompt}]}],
        }))
        .expect("fixture request");
        let plugin = FakeProviderPlugin::default();
        let (response, events) = run_fake_turn(&plugin, &request);
        assert!(response.is_ok());
        assert!(
            events
                .iter()
                .any(|event| matches!(event, ProviderTurnEvent::TurnFinished { .. }))
        );
        let text = streamed_text(&events);
        let summary: serde_json::Value =
            serde_json::from_str(&text).expect("structured synthesis, not cache response");
        assert_eq!(summary["current_scope"][0]["statement"], "read only");
        assert_eq!(summary["current_scope"][0]["source_sequence"], 7);
        assert!(fake_compaction_synthesis(&request, "malformed fixture source").is_err());
    }

    #[test]
    fn configured_compaction_summary_requires_compaction_metadata() {
        let mut request: ModelTurnRequest = serde_json::from_value(serde_json::json!({
            "session_id": "00000000-0000-0000-0000-000000000000",
            "turn_id": "turn", "model_id": "fake-echo", "messages": []
        }))
        .expect("test request");
        assert_eq!(
            fake_response_text(&request, None, "input").unwrap(),
            "fake: input"
        );
        request.provider_context.settings.insert(
            "fake_compaction_summary".to_owned(),
            "Older turns contained synthetic user and assistant padding.".to_owned(),
        );
        assert_eq!(
            fake_response_text(&request, None, "input").unwrap(),
            "fake: input"
        );
        request
            .metadata
            .insert("bcode_request_kind".to_owned(), "chat".to_owned());
        assert_eq!(
            fake_response_text(&request, None, "input").unwrap(),
            "fake: input"
        );
        request
            .metadata
            .insert("bcode_request_kind".to_owned(), "compaction".to_owned());
        assert_eq!(
            fake_response_text(&request, None, "input").unwrap(),
            "Older turns contained synthetic user and assistant padding."
        );
        request
            .provider_context
            .settings
            .remove("fake_compaction_summary");
        assert_eq!(
            fake_response_text(&request, None, "input").unwrap(),
            "fake: input"
        );
    }

    #[test]
    fn fake_provider_can_emit_malformed_structured_output_for_host_validation() {
        let mut request: ModelTurnRequest = serde_json::from_value(serde_json::json!({
            "session_id": "00000000-0000-0000-0000-000000000000",
            "turn_id": "turn",
            "model_id": "fake-echo",
            "messages": []
        }))
        .expect("test request");
        request.structured_output = Some(bcode_model::StructuredOutputRequest {
            name: "Result".to_string(),
            schema: serde_json::json!({"type": "object"}),
            strict: true,
        });
        request.provider_context.settings.insert(
            "fake_malformed_structured_output".to_string(),
            "true".to_string(),
        );

        assert_eq!(
            fake_response_text(&request, None, "input").expect("configured malformed output"),
            "{malformed"
        );
    }

    #[test]
    fn scripted_result_requires_opt_in_and_validates_the_requested_schema() {
        let mut request: ModelTurnRequest = serde_json::from_value(serde_json::json!({
            "session_id": "00000000-0000-0000-0000-000000000000",
            "turn_id": "turn", "model_id": "fake-echo", "messages": []
        }))
        .unwrap();
        request.structured_output = Some(bcode_model::StructuredOutputRequest {
            name: "Result".into(),
            schema: serde_json::json!({"type":"boolean"}),
            strict: true,
        });
        let baseline = fake_response_text(&request, None, "input").unwrap();
        assert_eq!(
            fake_response_text(&request, None, "structured-result false").unwrap(),
            baseline
        );
        request
            .provider_context
            .settings
            .insert("fake_prompt_tool_directives".into(), "true".into());
        assert_eq!(
            fake_response_text(&request, None, "structured-result false").unwrap(),
            "false"
        );
        assert!(fake_response_text(&request, None, "structured-result {}").is_err());
        assert!(fake_response_text(&request, None, "structured-result invalid").is_err());
        assert!(
            fake_response_text(
                &request,
                None,
                r#"structured-result {"$fake_result":{"index":0,"pointer":""}}"#,
            )
            .is_err()
        );
    }

    #[test]
    fn fake_subset_model_advertises_only_low_and_high_reasoning() {
        let model = models(true, true, bcode_model::CapabilityExecution::Direct)
            .models
            .remove(0);
        let reasoning = model.reasoning.expect("reasoning metadata");

        assert_eq!(reasoning.effort_values, ["low", "high"]);
    }

    #[test]
    fn fake_capability_contract_matches_request_validation() {
        let provider = capabilities(bcode_model::CapabilityExecution::Direct);
        let model = models(true, false, bcode_model::CapabilityExecution::Direct)
            .models
            .remove(0);
        assert!(provider.feature_support.has_complete_inventory());
        assert!(model.feature_support.has_complete_inventory());
        assert!(
            provider
                .feature_support
                .negotiate(
                    &model.feature_support,
                    RequestedModelFeature::StructuredOutput(StructuredOutputMode::StrictJsonSchema)
                )
                .is_guaranteed()
        );
        assert!(matches!(
            provider
                .feature_support
                .parameter(ModelParameterKey::Temperature),
            CapabilitySupport::Unsupported { .. }
        ));
    }
}

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Reusable agent turn runtime for Bcode SDK, daemon, and product surfaces.
//!
//! This crate owns the provider/tool/policy boundary for a single agent turn without depending on
//! daemon IPC or TUI code. Higher-level crates supply concrete provider, tool, and permission
//! implementations. Contract ownership and dependency direction are documented in
//! `docs/tool-runtime-contract-ownership.md`.
//!
//! # Scheduler invariants
//!
//! * Provider event occurrence defines batch order; provider call IDs remain opaque and unchanged.
//! * Every call in the current provider batch is prepared before one complete-batch authorization
//!   request, and no approved invocation starts until that authorization request resolves.
//! * Parallel mode overlaps approved calls mechanically, optionally bounded by positive
//!   `max_concurrency`; sequential mode executes singleton groups. The scheduler never infers
//!   conflicts from tool names, arguments, commands, paths, URLs, or authorization facts.
//! * Completion order may differ from provider order, but ordered results are supplied to the next
//!   provider round only after the complete current batch reaches terminal outcomes. One provider
//!   batch consumes one tool round.
//! * Turn cancellation closes queued starts, signals registered active handles, and gates normal
//!   output before later provider rounds can begin.

mod in_process_provider;
#[cfg(feature = "testing")]
pub mod testing;
pub mod turn;

pub use in_process_provider::{
    InProcessModelProvider, InProcessModelProviderAdapter, InProcessProviderContext,
    InProcessProviderEmitError, InProcessProviderEventSink, InProcessProviderFuture,
    InProcessProviderOutcome, in_process_provider_error,
};

pub use turn::{
    ArtifactCommitGuard, HostTurnEventSink, InvocationArtifactSink, InvocationCancellation,
    InvocationCapabilities, InvocationCapabilityFuture, InvocationExchangeBroker,
    InvocationInputRouter, InvocationScope, InvocationServiceRouter, PreparationScope,
    ScopedTurnEvent, TurnControl, TurnEventObservability, TurnEventPersistence, TurnEventSink,
    TurnGeneration, TurnLifecycle, TurnScope, TurnScopeOwner,
};

use bcode_model::{
    ContentBlock, MessageRole, ModelMessage, ModelParameters, ModelTurnRequest, ProviderError,
    ProviderRequestContext, ProviderRequestProjection, ProviderTurnEvent, RunTurnResponse,
    StopReason, TokenUsage, ToolCall, ToolResult,
};
use bcode_session_models::SessionId;
use bcode_tool::{
    PreparedToolInvocation, ToolAuthorizationFact, ToolDefinition, ToolExecutionOptions,
    ToolInvocationDescriptor, ToolInvocationLifecycleEvent, ToolInvocationResponse,
    ToolPreparationRequest, ToolPreparationResponse,
    ToolResultContent as InvocationToolResultContent,
};
use futures::{Stream, StreamExt, stream};
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use switchy::time::instant_now;
use switchy::unsync::time::{sleep, timeout as runtime_timeout};
use thiserror::Error;
use tokio::sync::{Notify, mpsc};
use tracing::Instrument as _;

/// Boxed future returned by runtime extension traits.
pub type RuntimeFuture<'a, T> =
    Pin<Box<dyn Future<Output = std::result::Result<T, RuntimeError>> + Send + 'a>>;

/// Agent runtime result alias.
pub type Result<T> = std::result::Result<T, RuntimeError>;

/// Default maximum number of stream items retained for a consumer.
pub const DEFAULT_STREAM_BUFFER_CAPACITY: usize = 256;

/// Errors produced by the reusable agent runtime.
#[derive(Debug, Error)]
pub enum RuntimeError {
    /// Provider operation failed before it could be represented as a model event.
    #[error("provider invocation failed: {0}")]
    ProviderInvocation(String),
    /// Provider execution panicked or its cleanup could not be confirmed; side effects or resource
    /// release cannot be verified.
    ///
    /// Automatic retry and fallback must not repeat this ambiguous execution.
    #[error("provider execution is unverified: {0}")]
    ProviderExecutionUnverified(String),
    /// Provider reported a structured model error.
    #[error("provider error {code}: {message}")]
    Provider {
        /// Provider-specific error code.
        code: String,
        /// Human-readable provider error message.
        message: String,
        /// Full provider-reported error metadata.
        error: Box<ProviderError>,
    },
    /// Provider failed after model-visible output had already been emitted.
    ///
    /// Retrying would duplicate visible output, so planners must treat this as terminal.
    #[error("provider failed after visible output: {0}")]
    ProviderAfterOutput(Box<Self>),
    /// Tool effects remain unresolved; no subsequent model round or automatic replay is safe.
    #[error("tool invocation effects are unresolved; inspect affected resources before retrying")]
    ToolEffectsUnresolved,
    /// The turn was cancelled before completion.
    #[error("agent turn cancelled")]
    Cancelled,
    /// The turn did not complete before its timeout.
    #[error("agent turn timed out after {timeout:?}")]
    Timeout {
        /// Configured timeout for the turn.
        timeout: Duration,
    },
    /// The runtime stream consumer did not keep up with provider events.
    #[error("agent stream buffer reached its capacity of {capacity} items")]
    StreamBufferFull {
        /// Configured maximum number of queued stream items.
        capacity: usize,
    },
    /// Provider completed a tool-call round without supplying any completed calls.
    #[error("provider finished with tool_call but emitted no completed tool calls")]
    EmptyProviderToolRound,
    /// Provider completed a tool-call round with malformed completed calls.
    #[error("provider emitted malformed tool call at index {index}: {message}")]
    MalformedProviderToolCall {
        /// Zero-based position in the provider batch.
        index: usize,
        /// Contract violation detail.
        message: String,
    },
    /// Provider repeated the same semantic tool-call batch beyond the configured limit.
    #[error("provider repeated an identical tool-call batch {repeats} times; limit is {limit}")]
    RepeatedToolCallBatch {
        /// Consecutive number of identical batches observed.
        repeats: u32,
        /// Maximum consecutive identical batches permitted.
        limit: u32,
    },
    /// A host extension or the surrounding orchestration failed, for example when a planner gives
    /// up before any attempt without an error, a structured-output finalization round requests a
    /// tool, or a stream worker is interrupted.
    #[error("host extension failed: {0}")]
    HostExtension(String),
    /// A tool was requested that the [`ToolCatalog`] does not contain.
    #[error("tool not found: {0}")]
    ToolNotFound(String),
    /// Tool execution failed.
    #[error("tool execution failed for {tool_name}: {message}")]
    ToolExecution {
        /// Tool name.
        tool_name: String,
        /// Human-readable error message.
        message: String,
    },
    /// Tool execution requires user permission.
    #[error("tool execution requires permission: {0}")]
    PermissionRequired(String),
    /// Tool execution was denied by policy.
    #[error("tool execution denied: {0}")]
    PermissionDenied(String),
    /// The runtime reached its configured maximum tool rounds.
    #[error("maximum tool rounds reached: {0}")]
    MaxToolRounds(u32),
    /// A host adapter returned an invalid batch response.
    #[error("invalid {component} batch response: expected {expected} decisions, received {actual}")]
    InvalidBatchResponse {
        /// Adapter component that returned the invalid response.
        component: &'static str,
        /// Required response count.
        expected: usize,
        /// Actual response count.
        actual: usize,
    },
    /// A host supplied invalid or oversized opaque tool context.
    #[error("invalid tool host context: {0}")]
    InvalidToolHostContext(String),
    /// Tool preparation failed.
    #[error("tool preparation failed for {tool_name}: {message}")]
    ToolPreparation {
        /// Tool whose preparation failed.
        tool_name: String,
        /// Human-readable preparation failure.
        message: String,
    },
    /// Tool preparation exceeded its configured bound.
    #[error("tool preparation timed out for {tool_name} after {timeout:?}")]
    ToolPreparationTimeout {
        /// Tool whose preparation timed out.
        tool_name: String,
        /// Configured per-invocation preparation timeout.
        timeout: Duration,
    },
}

/// Cancellation state shared between callers and a running turn.
#[derive(Debug, Clone, Default)]
pub struct CancellationToken {
    inner: Arc<CancellationState>,
}

#[derive(Debug, Default)]
struct CancellationState {
    cancelled: AtomicBool,
    notify: Notify,
}

impl CancellationToken {
    /// Create a new uncancelled token.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Mark this token as cancelled.
    pub fn cancel(&self) {
        self.inner.cancelled.store(true, Ordering::SeqCst);
        self.inner.notify.notify_waiters();
    }

    /// Return whether cancellation has been requested.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::SeqCst)
    }

    /// Wait until cancellation is requested.
    pub async fn cancelled(&self) {
        loop {
            if self.is_cancelled() {
                return;
            }
            let notified = self.inner.notify.notified();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

/// Request for one stateless agent turn.
#[derive(Debug, Clone)]
pub struct AgentTurnRequest {
    /// Optional provider plugin ID. `None` lets the provider implementation choose a default.
    pub provider_plugin_id: Option<String>,
    /// Selected model ID. Empty means provider default.
    pub model_id: String,
    /// Provider-specific request context.
    pub provider_context: ProviderRequestContext,
    /// Optional system prompt.
    pub system_prompt: Option<String>,
    /// Prior conversation messages included before this turn's user prompt.
    pub messages: Vec<ModelMessage>,
    /// User prompt for this turn.
    pub prompt: String,
    /// Whether `prompt` should be appended as a new user message.
    pub append_prompt: bool,
    /// Model-callable tool definitions available to the provider.
    ///
    /// The provider/tool loop does not add the tools of its [`ToolCatalog`], which only resolves
    /// the calls the provider makes.
    pub tools: Vec<ToolDefinition>,
    /// Host-resolved provider tool-call policy.
    pub tool_call_policy: bcode_model::ToolCallRequestPolicy,
    /// Provider-native structured output request.
    pub structured_output: Option<bcode_model::StructuredOutputRequest>,
    /// Provider-round shape required to enforce structured output.
    pub structured_output_execution: bcode_model::CapabilityExecution,
    /// Model parameters.
    pub parameters: ModelParameters,
    /// Host-defined metadata forwarded to the provider.
    pub metadata: BTreeMap<String, String>,
    /// Turn timeout.
    pub timeout: Duration,
    /// Maximum number of tool rounds allowed by the caller.
    pub max_tool_rounds: u32,
    /// Maximum number of consecutive semantically identical tool-call batches allowed.
    pub max_repeated_tool_batches: u32,
    /// Optional application-owned successful-loop stop predicate.
    pub stop_condition: Option<AgentLoopStopPredicate>,
    /// Stable cache identity for provider-round routing configuration.
    ///
    /// `None` disables response caching because a custom planner's effective provider/model cannot
    /// be identified safely.
    pub cache_routing_identity: Option<String>,
    /// Cancellation token for this turn.
    pub cancellation: CancellationToken,
}

impl AgentTurnRequest {
    /// Create a basic stateless turn request.
    #[must_use]
    pub fn new(model_id: impl Into<String>, prompt: impl Into<String>) -> Self {
        Self {
            provider_plugin_id: None,
            model_id: model_id.into(),
            provider_context: ProviderRequestContext::default(),
            system_prompt: None,
            messages: Vec::new(),
            prompt: prompt.into(),
            append_prompt: true,
            tools: Vec::new(),
            tool_call_policy: bcode_model::ToolCallRequestPolicy::default(),
            structured_output: None,
            structured_output_execution: bcode_model::CapabilityExecution::Direct,
            parameters: ModelParameters::default(),
            metadata: BTreeMap::new(),
            timeout: Duration::from_mins(2),
            max_tool_rounds: 8,
            max_repeated_tool_batches: 2,
            stop_condition: None,
            cache_routing_identity: Some("direct".to_string()),
            cancellation: CancellationToken::new(),
        }
    }
}

/// Why a successful multi-step agent loop stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentLoopTerminationReason {
    /// The provider ended without requesting another tool round.
    ProviderStop,
    /// An application-configured stop condition accepted the completed provider round.
    StopCondition,
}

const fn provider_stop_termination() -> AgentLoopTerminationReason {
    AgentLoopTerminationReason::ProviderStop
}

/// Read-only state offered to an application stop condition after each provider round.
///
/// When structured output needs a tool-free finalization round, the condition is consulted only
/// after that round.
#[derive(Debug, Clone, Copy)]
pub struct AgentLoopStopContext<'a> {
    /// Zero-based provider round that just completed.
    pub provider_round: u32,
    /// Complete response for that provider round.
    pub response: &'a AgentTurnResponse,
    /// Completed tool calls emitted by that round, in provider order.
    pub tool_calls: &'a [ToolCall],
}

/// Application-owned predicate for terminating a successful agent loop.
pub trait AgentLoopStopCondition: Send + Sync {
    /// Return `true` to stop after the completed provider round and before invoking its tools.
    fn should_stop(&self, context: AgentLoopStopContext<'_>) -> bool;
}

impl<F> AgentLoopStopCondition for F
where
    F: Fn(AgentLoopStopContext<'_>) -> bool + Send + Sync,
{
    fn should_stop(&self, context: AgentLoopStopContext<'_>) -> bool {
        self(context)
    }
}

/// Cloneable application stop condition with opaque debug output.
#[derive(Clone)]
pub struct AgentLoopStopPredicate(Arc<dyn AgentLoopStopCondition>);

impl std::fmt::Debug for AgentLoopStopPredicate {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("AgentLoopStopPredicate(<predicate>)")
    }
}

impl AgentLoopStopPredicate {
    /// Wrap an application stop condition.
    #[must_use]
    pub fn new(condition: impl AgentLoopStopCondition + 'static) -> Self {
        Self(Arc::new(condition))
    }

    fn should_stop(&self, context: AgentLoopStopContext<'_>) -> bool {
        self.0.should_stop(context)
    }
}

/// Completed text-generation turn response.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct AgentTurnResponse {
    /// Assistant text accumulated during the last provider round; text from earlier rounds of a
    /// provider/tool loop is found only in `events`.
    pub text: String,
    /// Provider-reported stop reason, when the provider finished normally.
    pub stop_reason: Option<StopReason>,
    /// Aggregated provider-reported usage across every completed provider round in this agent turn.
    ///
    /// Rounds that reported no usage at all are left out. Each token bucket is summed with
    /// saturation only when every round that reported usage included that bucket; otherwise it
    /// remains unknown. Estimated tokens are never mixed into this value.
    pub usage: Option<TokenUsage>,
    /// Total turn latency in milliseconds.
    pub latency_ms: u64,
    /// Why this successful loop stopped.
    #[serde(default = "provider_stop_termination")]
    pub termination_reason: AgentLoopTerminationReason,
    /// Runtime events observed during the turn.
    pub events: Vec<AgentRuntimeEvent>,
}

/// Normalized runtime event exposed independently from provider-specific details.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum AgentRuntimeEvent {
    /// The provider accepted the turn.
    ///
    /// It arrives twice in a row for a provider that also reports its own start, so do not count
    /// provider rounds by it.
    TurnStarted,
    /// Positioned semantic output from a v2 provider.
    Output {
        /// Stable position within the provider turn.
        position: bcode_session_models::TurnOutputPosition,
        /// Positioned provider-neutral output event.
        event: bcode_model::ProviderOutputEvent,
    },
    /// Assistant text delta without a position, which in-process providers can emit.
    TextDelta(String),
    /// A dedicated tool-free round is starting to produce the authoritative structured result.
    StructuredOutputFinalizationStarted,
    /// Legacy untyped reasoning text delta.
    ///
    /// This compatibility event loses representation kind, part identity, order, and lifecycle.
    /// New providers and consumers should use [`Self::ReasoningActivity`].
    ReasoningDelta(String),
    /// Provider-neutral reasoning activity operation.
    ReasoningActivity(bcode_session_models::ReasoningActivityEvent),
    /// A tool call started.
    ToolCallStarted {
        /// Provider tool-call ID.
        call_id: String,
        /// Tool name.
        name: String,
    },
    /// Incremental tool-call arguments.
    ToolCallDelta {
        /// Provider tool-call ID.
        call_id: String,
        /// Argument delta.
        delta: String,
    },
    /// Provider completed a tool call request.
    ToolCallFinished(ToolCall),
    /// Runtime completed a tool call and produced a model-visible result.
    ToolResult(ToolResult),
    /// Token usage snapshot.
    Usage(TokenUsage),
    /// Provider confirmed complete request-input context usage.
    ExactRequestInputTokens(bcode_model::ExactRequestInputTokens),
    /// Provider reported actual request projection metadata.
    RequestProjection(ProviderRequestProjection),
    /// Provider compacted the active context while serving the turn.
    ContextCompacted,
    /// Provider-specific metadata used for invisible optimization state.
    ProviderMetadata {
        /// Metadata key.
        key: String,
        /// Metadata value.
        value: String,
    },
    /// Provider scheduled a retry.
    RetryScheduled {
        /// Human-readable retry message.
        message: String,
        /// Unix timestamp when retry is scheduled.
        retry_at_unix: u64,
    },
    /// Provider warning.
    Warning(String),
    /// Provider error. This runtime does not emit it; it reports provider errors as a
    /// [`RuntimeError`] instead.
    ProviderError {
        /// Provider-specific error code.
        code: String,
        /// Human-readable provider error message.
        message: String,
    },
    /// Provider finished its turn.
    ///
    /// A provider/tool loop emits this after every provider round, not only at its end.
    Finished {
        /// Provider stop reason.
        stop_reason: StopReason,
        /// Last provider-reported token usage snapshot, when available.
        usage: Option<TokenUsage>,
        /// Latency of this provider turn in milliseconds when the finish event was emitted.
        latency_ms: u64,
    },
    /// The provider reported that its turn was cancelled. Cancellation detected by the runtime
    /// itself is reported only as [`RuntimeError::Cancelled`].
    Cancelled,
}

impl AgentRuntimeEvent {
    /// The tool call this event reports the provider finished requesting, whether flat
    /// ([`Self::ToolCallFinished`]) or positioned ([`Self::Output`]).
    ///
    /// Providers position their output on the `run_turn` stream, so a provider's tool calls
    /// normally arrive positioned; the flat form remains for in-process providers.
    #[must_use]
    pub const fn finished_tool_call(&self) -> Option<&ToolCall> {
        match self {
            Self::ToolCallFinished(call)
            | Self::Output {
                event: bcode_model::ProviderOutputEvent::ToolCallFinished { call },
                ..
            } => Some(call),
            _ => None,
        }
    }
}

impl std::fmt::Debug for AgentRuntimeEvent {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ProviderMetadata { key, value } => formatter
                .debug_struct("ProviderMetadata")
                .field("key", key)
                .field(
                    "value",
                    &if key.starts_with("diagnostic.") {
                        value.as_str()
                    } else {
                        "[REDACTED]"
                    },
                )
                .finish(),
            event => match serde_json::to_value(event) {
                Ok(value) => std::fmt::Debug::fmt(&value, formatter),
                Err(_) => formatter.write_str("AgentRuntimeEvent(<unavailable>)"),
            },
        }
    }
}

/// Item produced by a streaming text-generation turn.
#[derive(Debug)]
pub enum AgentRuntimeStreamItem {
    /// Normalized runtime event.
    Event(AgentRuntimeEvent),
    /// Completed turn response.
    Finished(AgentTurnResponse),
    /// Runtime error that terminated the stream.
    Error(RuntimeError),
}

/// Typed asynchronous stream of agent runtime events.
///
/// Runtime-created streams use a bounded queue. If the consumer fills that queue, the runtime
/// cancels the turn and emits [`RuntimeError::StreamBufferFull`] through the terminal slot.
/// Dropping the stream before its turn completes cancels the request's [`CancellationToken`].
#[derive(Debug)]
pub struct AgentRuntimeStream {
    receiver: mpsc::Receiver<AgentRuntimeStreamItem>,
    terminal: Arc<Mutex<Option<AgentRuntimeStreamItem>>>,
    lifecycle: Arc<StreamLifecycle>,
}

#[derive(Debug)]
struct StreamLifecycle {
    cancellation: CancellationToken,
    completed: AtomicBool,
}

impl StreamLifecycle {
    const fn new(cancellation: CancellationToken) -> Self {
        Self {
            cancellation,
            completed: AtomicBool::new(false),
        }
    }

    fn complete(&self) {
        self.completed.store(true, Ordering::Release);
    }

    fn cancel_if_running(&self) {
        if !self.completed.load(Ordering::Acquire) {
            self.cancellation.cancel();
        }
    }
}

// Retain a sender until the terminal outcome is published, including when the
// selected executor drops an unpolled worker or unwinds a panicking worker.
struct StreamWorker<T> {
    _sender: mpsc::Sender<T>,
    terminal: Arc<Mutex<Option<T>>>,
    lifecycle: Arc<StreamLifecycle>,
    interrupted: Option<T>,
}

impl<T> StreamWorker<T> {
    fn complete(mut self, item: T) {
        store_terminal(&self.terminal, item);
        self.lifecycle.complete();
        self.interrupted = None;
    }
}

impl<T> Drop for StreamWorker<T> {
    fn drop(&mut self) {
        if let Some(item) = self.interrupted.take() {
            self.lifecycle.cancel_if_running();
            store_terminal(&self.terminal, item);
            self.lifecycle.complete();
        }
    }
}

fn interrupted_stream_worker() -> RuntimeError {
    RuntimeError::HostExtension(
        "agent stream worker interrupted; provider cleanup is unverified".into(),
    )
}

impl AgentRuntimeStream {
    /// Request cancellation while retaining the stream to observe its terminal outcome.
    ///
    /// This is idempotent and does not cancel an already completed turn. Returning
    /// does not acknowledge worker termination or provider resource release.
    pub fn cancel(&self) {
        self.lifecycle.cancel_if_running();
    }

    /// Receive the next stream item.
    ///
    /// This convenience method is equivalent to [`StreamExt::next`] and does not require importing
    /// the extension trait.
    pub async fn next(&mut self) -> Option<AgentRuntimeStreamItem> {
        match self.receiver.recv().await {
            Some(item) => Some(item),
            None => take_terminal(&self.terminal),
        }
    }
}

impl Stream for AgentRuntimeStream {
    type Item = AgentRuntimeStreamItem;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.receiver.poll_recv(context) {
            Poll::Ready(None) => Poll::Ready(take_terminal(&self.terminal)),
            other => other,
        }
    }
}

impl Drop for AgentRuntimeStream {
    fn drop(&mut self) {
        self.lifecycle.cancel_if_running();
    }
}

/// Item produced by the canonical provider/tool loop stream.
#[derive(Debug)]
pub enum AgentLoopStreamItem {
    /// Provider, runtime, lifecycle, or contribution event from the active scope.
    Event(ScopedTurnEvent),
    /// Completed provider/tool conversation.
    Finished(AgentTurnResponse),
    /// Runtime error that terminated the conversation.
    Error(RuntimeError),
}

/// Unified stream for one complete canonical provider/tool conversation.
///
/// Provider events retain occurrence order. Concurrent tool lifecycle, contribution, and
/// [`AgentRuntimeEvent::ToolResult`] stream events may interleave or arrive in completion order and
/// must be correlated by invocation/call ID and sequence. After the complete batch settles,
/// tool-result messages supplied to the next provider round and returned batch outputs are restored
/// to provider call order. Exactly one [`AgentLoopStreamItem::Finished`] or
/// [`AgentLoopStreamItem::Error`] is delivered last.
///
/// Runtime-created streams use a bounded queue. If the consumer fills that queue, the runtime
/// cancels the turn and emits [`RuntimeError::StreamBufferFull`] through the terminal slot.
/// Dropping the stream before its turn completes cancels the request's [`CancellationToken`].
#[derive(Debug)]
pub struct AgentLoopStream {
    receiver: mpsc::Receiver<AgentLoopStreamItem>,
    terminal: Arc<Mutex<Option<AgentLoopStreamItem>>>,
    lifecycle: Arc<StreamLifecycle>,
}

impl AgentLoopStream {
    /// Request cancellation while retaining the stream to observe its terminal outcome.
    ///
    /// This is idempotent and does not cancel an already completed turn. Returning
    /// does not acknowledge worker termination or provider resource release.
    pub fn cancel(&self) {
        self.lifecycle.cancel_if_running();
    }

    /// Receive the next scoped stream item.
    ///
    /// This convenience method is equivalent to [`StreamExt::next`] and does not require importing
    /// the extension trait.
    pub async fn next(&mut self) -> Option<AgentLoopStreamItem> {
        match self.receiver.recv().await {
            Some(item) => Some(item),
            None => take_terminal(&self.terminal),
        }
    }
}

impl Stream for AgentLoopStream {
    type Item = AgentLoopStreamItem;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.receiver.poll_recv(context) {
            Poll::Ready(None) => Poll::Ready(take_terminal(&self.terminal)),
            other => other,
        }
    }
}

impl Drop for AgentLoopStream {
    fn drop(&mut self) {
        self.lifecycle.cancel_if_running();
    }
}

fn take_terminal<T>(terminal: &Mutex<Option<T>>) -> Option<T> {
    terminal
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
}

fn store_terminal<T>(terminal: &Mutex<Option<T>>, item: T) {
    let mut terminal = terminal
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if terminal.is_none() {
        *terminal = Some(item);
    }
}

struct LoopStreamEventSink {
    configured: Arc<dyn TurnEventSink>,
    sender: mpsc::Sender<AgentLoopStreamItem>,
    terminal: Arc<Mutex<Option<AgentLoopStreamItem>>>,
    cancellation: CancellationToken,
    capacity: usize,
}

impl TurnEventSink for LoopStreamEventSink {
    fn emit(&self, event: ScopedTurnEvent) -> bool {
        if !self.configured.emit(event.clone()) {
            return false;
        }
        match self.sender.try_send(AgentLoopStreamItem::Event(event)) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                store_terminal(
                    &self.terminal,
                    AgentLoopStreamItem::Error(RuntimeError::StreamBufferFull {
                        capacity: self.capacity,
                    }),
                );
                self.cancellation.cancel();
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.cancellation.cancel();
                false
            }
        }
    }
}

struct SharedToolCatalog(Arc<dyn ToolCatalog>);

impl ToolCatalog for SharedToolCatalog {
    fn tools(&self) -> Vec<RegisteredTool> {
        self.0.tools()
    }

    fn find_tool(&self, name: &str) -> Option<RegisteredTool> {
        self.0.find_tool(name)
    }
}

#[derive(Debug, Clone)]
struct RuntimeStreamEventSink {
    sender: Option<mpsc::Sender<AgentRuntimeStreamItem>>,
    terminal: Option<Arc<Mutex<Option<AgentRuntimeStreamItem>>>>,
    cancellation: Option<CancellationToken>,
    capacity: usize,
}

impl Default for RuntimeStreamEventSink {
    fn default() -> Self {
        Self {
            sender: None,
            terminal: None,
            cancellation: None,
            capacity: DEFAULT_STREAM_BUFFER_CAPACITY,
        }
    }
}

struct StreamOutput {
    sender: mpsc::Sender<AgentRuntimeStreamItem>,
    terminal: Arc<Mutex<Option<AgentRuntimeStreamItem>>>,
    cancellation: CancellationToken,
    capacity: usize,
}

impl TurnEventSink for RuntimeStreamEventSink {
    fn emit(&self, event: ScopedTurnEvent) -> bool {
        let ScopedTurnEvent::Runtime(event) = event else {
            return false;
        };
        let Some(sender) = &self.sender else {
            return true;
        };
        match sender.try_send(AgentRuntimeStreamItem::Event(event)) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                if let Some(terminal) = &self.terminal {
                    store_terminal(
                        terminal,
                        AgentRuntimeStreamItem::Error(RuntimeError::StreamBufferFull {
                            capacity: self.capacity,
                        }),
                    );
                }
                if let Some(cancellation) = &self.cancellation {
                    cancellation.cancel();
                }
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                if let Some(cancellation) = &self.cancellation {
                    cancellation.cancel();
                }
                false
            }
        }
    }
}

/// Ordered sink a [`ModelProviderInvoker`] pushes one turn's [`ProviderTurnEvent`]s into.
///
/// The consumer drains events concurrently with the running turn, so the sink itself is
/// unbounded; providers that buffer output bound it themselves (see
/// [`InProcessModelProviderAdapter::with_event_capacity`]). Cloning yields another handle to the
/// same ordered stream.
#[derive(Debug, Clone)]
pub struct ProviderTurnEventSink {
    sender: mpsc::UnboundedSender<ProviderTurnEvent>,
}

impl ProviderTurnEventSink {
    /// Create a connected sink and receiver for one provider turn.
    #[must_use]
    pub fn channel() -> (Self, ProviderTurnEventReceiver) {
        let (sender, receiver) = mpsc::unbounded_channel();
        (Self { sender }, ProviderTurnEventReceiver { receiver })
    }

    /// Deliver one event in production order.
    ///
    /// Returns `false` when the consumer stopped receiving, meaning the turn was abandoned and the
    /// provider should stop producing output.
    // Providers may deliberately ignore whether the consumer is still listening, since
    // cancellation also arrives through the turn's token; forcing use would add noise.
    #[allow(clippy::must_use_candidate)]
    pub fn emit(&self, event: ProviderTurnEvent) -> bool {
        self.sender.send(event).is_ok()
    }

    /// Return whether the consumer stopped receiving events.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.sender.is_closed()
    }
}

/// Receiving half of a [`ProviderTurnEventSink`].
#[derive(Debug)]
pub struct ProviderTurnEventReceiver {
    receiver: mpsc::UnboundedReceiver<ProviderTurnEvent>,
}

impl ProviderTurnEventReceiver {
    /// Wait for the next event; `None` once every sink handle is dropped and the queue is empty.
    pub async fn recv(&mut self) -> Option<ProviderTurnEvent> {
        self.receiver.recv().await
    }

    /// Take the next already-delivered event without waiting.
    pub fn try_recv(&mut self) -> Option<ProviderTurnEvent> {
        self.receiver.try_recv().ok()
    }
}

/// Invokes normalized provider turn operations.
pub trait ModelProviderInvoker: Send {
    /// Close provider admission and await resource release without selecting a deadline.
    ///
    /// Supporting implementations close admission on call, even if the returned future
    /// is never polled. Hosts may apply their own deadline; abandoning the wait retains
    /// cleanup ownership for retry. Success acknowledges release of admitted work.
    /// This operation does not select or change the provider's execution backend.
    ///
    /// The default rejects unsupported shutdown without claiming admission closure.
    ///
    /// # Errors
    /// Returns an error when shutdown is unsupported or release cannot be acknowledged.
    fn shutdown_wait(&mut self) -> RuntimeFuture<'_, ()> {
        Box::pin(async {
            Err(RuntimeError::ProviderInvocation(
                "provider shutdown wait is unsupported".into(),
            ))
        })
    }

    /// Close provider admission and await release of all admitted work.
    ///
    /// Supporting implementations close admission when called, even if the returned
    /// future is abandoned. Success acknowledges resource release, not just a
    /// cancellation request. Timeout or abandonment retains cleanup ownership for
    /// retry. `budget` uses the implementation's selected execution clock.
    ///
    /// The default rejects unsupported shutdown and does not claim admission closure.
    ///
    /// # Errors
    /// Returns an error when shutdown is unsupported or cleanup is incomplete.
    fn shutdown(&mut self, _budget: Duration) -> RuntimeFuture<'_, ()> {
        Box::pin(async {
            Err(RuntimeError::ProviderInvocation(
                "provider shutdown is unsupported".into(),
            ))
        })
    }

    /// Run one complete model turn, pushing its events as they are produced.
    ///
    /// Implementations deliver every [`ProviderTurnEvent`] for the turn to `events` in order,
    /// normally starting with [`ProviderTurnEvent::TurnStarted`] and ending with a terminal
    /// [`ProviderTurnEvent::TurnFinished`] (preceded by `Error` or `Cancelled` when applicable),
    /// and return [`RunTurnResponse`] once the turn has ended and its resources are released.
    ///
    /// Cancellation is end-to-end: when `cancellation` fires, the implementation must stop the
    /// provider's work promptly and return. Dropping the returned future must also request
    /// cancellation of any externally dispatched work without blocking; dropping is not an
    /// acknowledgment that such work stopped. The runtime treats completion of this future as
    /// the provider's release acknowledgment. After cancellation or
    /// [`ProviderTurnEvent::TurnFinished`], it waits two seconds for that completion, then drops
    /// the future; after `TurnFinished` this fails the turn with
    /// [`RuntimeError::ProviderExecutionUnverified`].
    ///
    /// # Errors
    /// Returns an error when the turn cannot be started or its invocation fails outside the
    /// normalized event stream.
    fn run_turn<'a>(
        &'a mut self,
        provider_plugin_id: Option<&'a str>,
        request: &'a ModelTurnRequest,
        events: ProviderTurnEventSink,
        cancellation: CancellationToken,
    ) -> RuntimeFuture<'a, RunTurnResponse>;
}

impl<T> ModelProviderInvoker for Box<T>
where
    T: ModelProviderInvoker + ?Sized,
{
    fn shutdown_wait(&mut self) -> RuntimeFuture<'_, ()> {
        (**self).shutdown_wait()
    }

    fn shutdown(&mut self, budget: Duration) -> RuntimeFuture<'_, ()> {
        (**self).shutdown(budget)
    }

    fn run_turn<'a>(
        &'a mut self,
        provider_plugin_id: Option<&'a str>,
        request: &'a ModelTurnRequest,
        events: ProviderTurnEventSink,
        cancellation: CancellationToken,
    ) -> RuntimeFuture<'a, RunTurnResponse> {
        (**self).run_turn(provider_plugin_id, request, events, cancellation)
    }
}

/// Source used to route a registered model-callable tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolSource {
    /// Tool is implemented by an SDK caller in-process.
    Inline,
    /// Tool is implemented by a plugin service.
    Plugin {
        /// Plugin ID that owns the tool implementation.
        plugin_id: String,
    },
    /// Tool is implemented by a connected client application, which a daemon routes calls to.
    Client {
        /// Provider id under which the client registered the tool.
        provider_id: String,
        /// Whether the tool was declared read-only when it was offered to the turn. Calls are
        /// authorized with this declaration, not with a registration that replaced it later.
        read_only: bool,
        /// Deadline the tool declared when it was offered to the turn, in milliseconds.
        deadline_ms: u32,
    },
}

/// Model-callable tool with routing metadata attached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredTool {
    /// Model-visible tool definition.
    pub definition: ToolDefinition,
    /// Runtime routing source.
    pub source: ToolSource,
}

impl RegisteredTool {
    /// Create an inline tool registration.
    #[must_use]
    pub const fn inline(definition: ToolDefinition) -> Self {
        Self {
            definition,
            source: ToolSource::Inline,
        }
    }

    /// Create a plugin-owned tool registration.
    #[must_use]
    pub fn plugin(definition: ToolDefinition, plugin_id: impl Into<String>) -> Self {
        Self {
            definition,
            source: ToolSource::Plugin {
                plugin_id: plugin_id.into(),
            },
        }
    }

    /// Create a registration for a tool a connected client application implements, with the
    /// policy class and deadline it declared when it was offered.
    #[must_use]
    pub fn client(
        definition: ToolDefinition,
        provider_id: impl Into<String>,
        read_only: bool,
        deadline_ms: u32,
    ) -> Self {
        Self {
            definition,
            source: ToolSource::Client {
                provider_id: provider_id.into(),
                read_only,
                deadline_ms,
            },
        }
    }
}

/// Policy separating application-owned tool responses from bounded model-visible results.
///
/// The full [`ToolInvocationResponse`] always remains application-visible. Only the derived
/// [`ToolResult`] sent to the model is redacted and bounded by this policy.
#[derive(Clone, PartialEq, Eq)]
pub struct ToolResultPolicy {
    max_text_bytes: NonZeroUsize,
    max_binary_bytes: NonZeroUsize,
    max_content_items: NonZeroUsize,
    redacted_values: Vec<String>,
}

impl std::fmt::Debug for ToolResultPolicy {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ToolResultPolicy")
            .field("max_text_bytes", &self.max_text_bytes)
            .field("max_binary_bytes", &self.max_binary_bytes)
            .field("max_content_items", &self.max_content_items)
            .field("redacted_value_count", &self.redacted_values.len())
            .finish()
    }
}

impl Default for ToolResultPolicy {
    fn default() -> Self {
        Self {
            max_text_bytes: NonZeroUsize::new(64 * 1024).expect("64 KiB is non-zero"),
            max_binary_bytes: NonZeroUsize::new(5 * 1024 * 1024).expect("5 MiB is non-zero"),
            max_content_items: NonZeroUsize::new(64).expect("64 is non-zero"),
            redacted_values: Vec::new(),
        }
    }
}

impl ToolResultPolicy {
    /// Create the default bounded policy: 64 KiB per text field, 5 MiB per inline image, and 64
    /// content items.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Configure the maximum UTF-8 bytes for each model-visible text field.
    #[must_use]
    pub const fn max_text_bytes(mut self, max_text_bytes: NonZeroUsize) -> Self {
        self.max_text_bytes = max_text_bytes;
        self
    }

    /// Configure maximum decoded bytes for inline binary content.
    #[must_use]
    pub const fn max_binary_bytes(mut self, max_binary_bytes: NonZeroUsize) -> Self {
        self.max_binary_bytes = max_binary_bytes;
        self
    }

    /// Configure the maximum number of structured model-visible content items.
    #[must_use]
    pub const fn max_content_items(mut self, max_content_items: NonZeroUsize) -> Self {
        self.max_content_items = max_content_items;
        self
    }

    /// Register an exact sensitive value to keep out of model-visible tool results.
    ///
    /// Matches in result output, text content, and inline image source paths are replaced. Image
    /// content whose data, MIME type, or referenced paths contain the value is omitted. Artifact
    /// IDs and reference keys of image references are not checked.
    ///
    /// Empty values are ignored. Values remain application-owned and are not written into the
    /// model result or transformation report.
    #[must_use]
    pub fn redact_value(mut self, value: impl Into<String>) -> Self {
        let value = value.into();
        if !value.is_empty() && !self.redacted_values.contains(&value) {
            self.redacted_values.push(value);
        }
        self
    }
}

/// Auditable transformations applied only to a model-visible tool result.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolResultTransform {
    /// Number of sensitive-value occurrences replaced, or found in image content that was
    /// therefore omitted.
    pub redaction_count: usize,
    /// Number of text fields truncated at a UTF-8 boundary.
    pub truncated_text_fields: usize,
    /// Number of excess structured content items omitted.
    pub omitted_content_items: usize,
    /// Number of image references omitted from model context because a field was oversized or
    /// contained a sensitive value.
    pub omitted_reference_fields: usize,
    /// Number of inline images omitted from model context because they were oversized or
    /// contained a sensitive value.
    pub omitted_binary_fields: usize,
}

/// Tool execution output normalized for model feedback and host/UI consumers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolExecutionOutput {
    /// Model-visible tool result.
    pub model_result: ToolResult,
    /// Full typed invocation response returned by the executor.
    pub invocation: ToolInvocationResponse,
    /// Auditable model-boundary transformations; the invocation response remains unchanged.
    pub model_transform: ToolResultTransform,
    /// Normalized runtime events for this execution. `ToolCallFinished` is listed here but is not
    /// published to the turn's event sink again.
    pub events: Vec<AgentRuntimeEvent>,
}

/// Per-call proof of execution settlement, independent of its reported result.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ToolCallSettlement {
    /// Invocation was never dispatched; cancellation cannot conceal tool effects.
    NeverDispatched,
    /// The dispatched invocation future returned, including its cleanup, without marking its
    /// settlement unresolved.
    Settled,
    /// Physical effects have not been proven settled. Missing evidence defaults here.
    #[default]
    Unresolved,
}

/// Ordered outputs from one provider tool-call round.
#[derive(Debug)]
pub struct ToolBatchExecutionOutput {
    /// Per-call execution results in the same order as the requested calls.
    pub results: Vec<Result<ToolExecutionOutput>>,
    /// Per-call physical settlement evidence in request order; missing entries are unresolved.
    pub settlement: Vec<ToolCallSettlement>,
}

impl ToolBatchExecutionOutput {
    /// Return settlement proof, failing closed when the producer omitted an entry.
    #[must_use]
    pub fn settlement_at(&self, index: usize) -> ToolCallSettlement {
        self.settlement.get(index).copied().unwrap_or_default()
    }
}

/// Host observer for product behavior around canonical tool rounds.
pub trait ToolRoundObserver: Send + Sync {
    /// Observe one complete provider tool-call batch before preparation begins.
    ///
    /// # Errors
    ///
    /// Returns an error when host-owned pre-invocation behavior rejects the batch.
    fn before_tool_batch(&self, _calls: &[ToolCall]) -> Result<()> {
        Ok(())
    }

    /// Observe the output of one call that returned a response, including a response reporting a
    /// tool error, before it is added to provider continuation context.
    ///
    /// # Errors
    ///
    /// Returns an error when host-owned post-invocation behavior fails.
    fn after_tool_call(&self, _call: &ToolCall, _output: &ToolExecutionOutput) -> Result<()> {
        Ok(())
    }

    /// Whether a call that failed without a response ends the turn with its error.
    ///
    /// By default the model receives the error as an error tool result and the turn goes on. The
    /// turn ends only after all calls of the batch have settled and were observed. If several
    /// calls end it, the turn reports the error of the first one in request order. A cancelled turn
    /// ends as cancelled.
    fn failure_ends_turn(&self, _call: &ToolCall, _error: &RuntimeError) -> bool {
        false
    }
}

/// Tool-round observer that performs no host-specific work.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoopToolRoundObserver;

impl ToolRoundObserver for NoopToolRoundObserver {}

/// Input supplied to a host-owned provider round planner before provider work starts.
pub struct ProviderRoundPlanContext<'a> {
    /// Zero-based provider round within the canonical turn.
    pub round: u32,
    /// Zero-based attempt within `round`.
    pub attempt: u32,
    /// Complete request proposed for this attempt.
    pub proposed_request: &'a AgentTurnRequest,
    /// Failure from the prior attempt, when recovery is being planned.
    pub previous_failure: Option<&'a RuntimeError>,
    /// Canonical turn scope shared by planning, provider work, and tool continuation.
    pub scope: &'a TurnScope,
}

/// Directive returned by a host-owned provider round planner.
///
/// The runtime replaces a returned request's `timeout`, `cancellation`, and
/// `tool_call_policy.parallel` with its own values, and ignores changes to `max_tool_rounds` and
/// `max_repeated_tool_batches`. Later rounds are proposed with the runtime's own message history,
/// so rewritten `messages`, such as compacted ones, apply only to the current round.
#[derive(Debug)]
pub enum ProviderRoundPlan {
    /// Start provider work immediately with a complete request.
    Proceed {
        /// Complete request to execute.
        request: AgentTurnRequest,
    },
    /// Wait through the canonical cancellation boundary, then retry with a complete request.
    RetryAfter {
        /// Complete replacement request to execute after `delay`.
        request: AgentTurnRequest,
        /// Host-policy-resolved retry delay.
        delay: Duration,
    },
    /// Stop planning with an optional host-normalized terminal error.
    ///
    /// When `error` is `None` after a provider attempt, the runtime preserves the prior provider
    /// failure. Before any provider attempt, `error` must be present.
    Fail {
        /// Host-selected terminal error, when it should replace the prior provider failure.
        error: Option<RuntimeError>,
    },
}

/// Host extension for retry, recovery, compaction, and complete provider-request rebuilding.
pub trait ProviderRoundPlanner: Send + Sync {
    /// Plan one provider attempt without moving product policy into the runtime.
    ///
    /// # Errors
    ///
    /// Returns an error when planning fails; the runtime then ends the loop with that error.
    fn plan_round<'a>(
        &'a self,
        context: ProviderRoundPlanContext<'a>,
    ) -> RuntimeFuture<'a, ProviderRoundPlan>;
}

/// Provider planner that runs each round once and preserves the first provider failure.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoopProviderRoundPlanner;

impl ProviderRoundPlanner for NoopProviderRoundPlanner {
    fn plan_round<'a>(
        &'a self,
        context: ProviderRoundPlanContext<'a>,
    ) -> RuntimeFuture<'a, ProviderRoundPlan> {
        Box::pin(async move {
            Ok(if context.previous_failure.is_some() {
                ProviderRoundPlan::Fail { error: None }
            } else {
                ProviderRoundPlan::Proceed {
                    request: context.proposed_request.clone(),
                }
            })
        })
    }
}

#[derive(Debug, Clone)]
struct PreparedRuntimeToolCall {
    index: usize,
    call: ToolCall,
    tool: RegisteredTool,
    invocation: PreparedToolInvocation,
}

/// Mutable state that enforces a maximum number of tool rounds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolRoundState {
    max_tool_rounds: u32,
    completed_rounds: u32,
}

impl ToolRoundState {
    /// Create tool-round state with a maximum number of permitted rounds.
    #[must_use]
    pub const fn new(max_tool_rounds: u32) -> Self {
        Self {
            max_tool_rounds,
            completed_rounds: 0,
        }
    }

    /// Return configured maximum tool rounds.
    #[must_use]
    pub const fn max_tool_rounds(&self) -> u32 {
        self.max_tool_rounds
    }

    /// Return completed tool rounds.
    #[must_use]
    pub const fn completed_rounds(&self) -> u32 {
        self.completed_rounds
    }

    const fn begin_round(&mut self) -> Result<()> {
        if self.completed_rounds >= self.max_tool_rounds {
            return Err(RuntimeError::MaxToolRounds(self.max_tool_rounds));
        }
        self.completed_rounds = self.completed_rounds.saturating_add(1);
        Ok(())
    }
}

/// Neutral adapter that prepares and invokes tools regardless of their transport.
pub trait ToolInvoker: Send + Sync {
    /// Prepare one invocation without performing its side effects.
    ///
    /// Implementations must only inspect the request, opaque host context, and tool-owned state;
    /// they must not mutate external state, start externally visible work, or require cleanup.
    /// The runtime bounds this future by the configured preparation timeout and turn cancellation.
    ///
    /// # Errors
    ///
    /// Returns an error when the call cannot be prepared. It becomes that call's outcome, and the
    /// rest of the batch proceeds.
    fn prepare_tool<'a>(
        &'a self,
        tool: &'a RegisteredTool,
        request: &'a ToolPreparationRequest,
        scope: &'a PreparationScope,
    ) -> RuntimeFuture<'a, ToolPreparationResponse>;

    /// Return an opaque cancellation handle before the invocation becomes externally active.
    ///
    /// Invokers without external work may use the default `None` implementation.
    fn cancellation_handle(
        &self,
        _tool: &RegisteredTool,
        _invocation: &PreparedToolInvocation,
    ) -> Option<Arc<dyn InvocationCancellation>> {
        None
    }

    /// Execute a previously prepared invocation.
    ///
    /// The runtime emits the canonical started and terminal lifecycle stages around this future.
    /// Implementations may emit only progress and waiting lifecycle updates through `scope`.
    ///
    /// # Errors
    ///
    /// Returns an error when execution fails. The runtime reports it as
    /// [`RuntimeError::ToolExecution`], or as [`RuntimeError::Cancelled`] if the turn has closed.
    fn invoke_tool<'a>(
        &'a self,
        tool: &'a RegisteredTool,
        invocation: &'a PreparedToolInvocation,
        scope: &'a InvocationScope,
    ) -> RuntimeFuture<'a, ToolInvocationResponse>;
}

/// One prepared call supplied to a batch authorization coordinator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolAuthorizationRequest {
    /// Input order in the provider batch.
    pub index: usize,
    /// Requested provider tool call.
    pub call: ToolCall,
    /// Resolved tool registration.
    pub tool: RegisteredTool,
    /// Tool-owner-produced authorization facts.
    pub facts: Vec<ToolAuthorizationFact>,
    /// Stable host permission context.
    pub context: RuntimePermissionContext,
}

/// Decision returned by a batch authorization coordinator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolAuthorizationDecision {
    /// Permit invocation.
    Allow,
    /// Require host/user approval that the coordinator did not resolve.
    Ask(String),
    /// Reject invocation with a model-visible reason.
    Deny(String),
}

/// Host-injected authorization coordinator that evaluates a complete prepared batch.
pub trait ToolAuthorizationCoordinator: Send + Sync {
    /// Authorize every request and return decisions in matching order.
    ///
    /// # Errors
    ///
    /// Returns an error when the batch cannot be authorized; no call in it is then invoked. The
    /// runtime rejects a response of the wrong length with
    /// [`RuntimeError::InvalidBatchResponse`].
    fn authorize_batch<'a>(
        &'a self,
        requests: &'a [ToolAuthorizationRequest],
        scope: &'a TurnScope,
    ) -> RuntimeFuture<'a, Vec<ToolAuthorizationDecision>>;
}

/// Permission-policy compatibility adapter for the neutral batch coordinator.
pub struct PermissionPolicyAuthorization<'a, P: ?Sized> {
    policy: &'a P,
}

impl<'a, P: ?Sized> PermissionPolicyAuthorization<'a, P> {
    /// Wrap an existing permission policy as a batch authorization coordinator.
    #[must_use]
    pub const fn new(policy: &'a P) -> Self {
        Self { policy }
    }
}

impl<P> ToolAuthorizationCoordinator for PermissionPolicyAuthorization<'_, P>
where
    P: PermissionPolicy + ?Sized,
{
    fn authorize_batch<'a>(
        &'a self,
        requests: &'a [ToolAuthorizationRequest],
        _scope: &'a TurnScope,
    ) -> RuntimeFuture<'a, Vec<ToolAuthorizationDecision>> {
        Box::pin(authorize_with_permission_policy(self.policy, requests))
    }
}

/// Owned permission-policy adapter for spawned canonical provider/tool loops.
#[derive(Clone)]
pub struct SharedPermissionPolicyAuthorization {
    policy: Arc<dyn PermissionPolicy>,
}

impl std::fmt::Debug for SharedPermissionPolicyAuthorization {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SharedPermissionPolicyAuthorization")
            .finish_non_exhaustive()
    }
}

impl SharedPermissionPolicyAuthorization {
    /// Create an owned complete-batch authorization adapter.
    #[must_use]
    pub fn new(policy: Arc<dyn PermissionPolicy>) -> Self {
        Self { policy }
    }
}

impl ToolAuthorizationCoordinator for SharedPermissionPolicyAuthorization {
    fn authorize_batch<'a>(
        &'a self,
        requests: &'a [ToolAuthorizationRequest],
        _scope: &'a TurnScope,
    ) -> RuntimeFuture<'a, Vec<ToolAuthorizationDecision>> {
        Box::pin(authorize_with_permission_policy(
            self.policy.as_ref(),
            requests,
        ))
    }
}

async fn authorize_with_permission_policy<P>(
    policy: &P,
    requests: &[ToolAuthorizationRequest],
) -> Result<Vec<ToolAuthorizationDecision>>
where
    P: PermissionPolicy + ?Sized,
{
    let mut decisions = Vec::with_capacity(requests.len());
    for request in requests {
        let permission_request = RuntimePermissionRequest {
            context: request.context.clone(),
            call: request.call.clone(),
            tool: request.tool.clone(),
            facts: request.facts.clone(),
        };
        decisions.push(
            match policy.evaluate_tool_call(&permission_request).await? {
                PermissionDecision::Allow => ToolAuthorizationDecision::Allow,
                PermissionDecision::Ask(reason) => ToolAuthorizationDecision::Ask(reason),
                PermissionDecision::Deny(reason) => ToolAuthorizationDecision::Deny(reason),
            },
        );
    }
    Ok(decisions)
}

/// Tool catalog visible to the runtime.
pub trait ToolCatalog: Send + Sync {
    /// Return registered model-callable tools with routing metadata.
    fn tools(&self) -> Vec<RegisteredTool>;

    /// Return model-callable tool definitions.
    fn definitions(&self) -> Vec<ToolDefinition> {
        self.tools()
            .into_iter()
            .map(|tool| tool.definition)
            .collect()
    }

    /// Return the registered tool with the requested name, when present.
    fn find_tool(&self, name: &str) -> Option<RegisteredTool> {
        self.tools()
            .into_iter()
            .find(|tool| tool.definition.name == name)
    }
}

/// Empty tool catalog for stateless turns without tools.
#[derive(Debug, Clone, Copy, Default)]
pub struct EmptyToolCatalog;

impl ToolCatalog for EmptyToolCatalog {
    fn tools(&self) -> Vec<RegisteredTool> {
        Vec::new()
    }
}

/// Tool permission decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionDecision {
    /// Permit tool execution.
    Allow,
    /// Require host/user approval. This crate's authorization adapters do not prompt for it; the
    /// call fails with [`RuntimeError::PermissionRequired`].
    Ask(String),
    /// Deny tool execution with a reason.
    Deny(String),
}

/// Stable context used while evaluating tool permissions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimePermissionContext {
    /// Session that owns the tool call.
    pub session_id: SessionId,
    /// Active agent/profile ID.
    pub agent_id: String,
}

impl Default for RuntimePermissionContext {
    fn default() -> Self {
        Self {
            session_id: SessionId::default(),
            agent_id: "build".to_string(),
        }
    }
}

/// Complete permission evaluation request for one resolved tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimePermissionRequest {
    /// Stable permission context for this execution path.
    pub context: RuntimePermissionContext,
    /// Requested provider tool call, retained for host correlation only, except that policies may
    /// match its name.
    pub call: ToolCall,
    /// Resolved tool registration, retained for host correlation only.
    pub tool: RegisteredTool,
    /// Tool-owner-produced authorization facts consumed by domain policy adapters.
    pub facts: Vec<ToolAuthorizationFact>,
}

/// Tool permission hook used before sensitive execution.
pub trait PermissionPolicy: Send + Sync {
    /// Evaluate one requested tool call.
    ///
    /// # Errors
    ///
    /// Returns an error when the call cannot be evaluated; through this crate's authorization
    /// adapters that fails authorization of the whole batch.
    fn evaluate_tool_call<'a>(
        &'a self,
        request: &'a RuntimePermissionRequest,
    ) -> RuntimeFuture<'a, PermissionDecision>;

    /// Select the paths that an allowed call may read of those it found below what it named,
    /// in the order of `paths`.
    ///
    /// `None`, the default, means that this policy cannot say. The host then refuses the tool's
    /// request, and a tool that has to know reads none of them.
    ///
    /// # Errors
    ///
    /// Returns an error when the paths cannot be judged.
    fn readable_paths<'a>(
        &'a self,
        _request: &'a RuntimePermissionRequest,
        _paths: &'a [String],
    ) -> RuntimeFuture<'a, Option<Vec<bool>>> {
        Box::pin(async { Ok(None) })
    }
}

/// In-memory source-aware tool catalog.
///
/// Registering a tool name again replaces the earlier tool.
#[derive(Debug, Clone, Default)]
pub struct UnifiedToolCatalog {
    tools: BTreeMap<String, RegisteredTool>,
}

impl UnifiedToolCatalog {
    /// Create an empty unified tool catalog.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Register an inline SDK tool definition.
    #[must_use]
    pub fn with_inline_tool(mut self, definition: ToolDefinition) -> Self {
        self.insert(RegisteredTool::inline(definition));
        self
    }

    /// Register a plugin-backed tool definition.
    #[must_use]
    pub fn with_plugin_tool(
        mut self,
        definition: ToolDefinition,
        plugin_id: impl Into<String>,
    ) -> Self {
        self.insert(RegisteredTool::plugin(definition, plugin_id));
        self
    }

    /// Insert a fully specified registered tool.
    pub fn insert(&mut self, tool: RegisteredTool) {
        self.tools.insert(tool.definition.name.clone(), tool);
    }
}

impl ToolCatalog for UnifiedToolCatalog {
    fn tools(&self) -> Vec<RegisteredTool> {
        self.tools.values().cloned().collect()
    }

    fn find_tool(&self, name: &str) -> Option<RegisteredTool> {
        self.tools.get(name).cloned()
    }
}

/// Permission policy that allows every tool call.
#[derive(Debug, Clone, Copy, Default)]
pub struct AllowAllPolicy;

impl PermissionPolicy for AllowAllPolicy {
    fn evaluate_tool_call<'a>(
        &'a self,
        _request: &'a RuntimePermissionRequest,
    ) -> RuntimeFuture<'a, PermissionDecision> {
        Box::pin(async { Ok(PermissionDecision::Allow) })
    }

    fn readable_paths<'a>(
        &'a self,
        _request: &'a RuntimePermissionRequest,
        paths: &'a [String],
    ) -> RuntimeFuture<'a, Option<Vec<bool>>> {
        Box::pin(async { Ok(Some(vec![true; paths.len()])) })
    }
}

/// Identity assigned to one provider request, independent of canonical session storage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderRequestIdentity {
    /// Session correlation ID sent to the provider adapter.
    pub session_id: SessionId,
    /// Turn correlation ID sent to the provider adapter.
    pub turn_id: String,
}

/// Application-owned source of provider request correlation identities.
///
/// Implementations must provide distinct identities for distinct requests. Runtime clones
/// share this source; reproducible callers must also control request ordering.
pub trait ProviderRequestIdentitySource: std::fmt::Debug + Send + Sync {
    /// Allocate the next request identity.
    ///
    /// # Errors
    /// Returns an error when an identity cannot be allocated, before provider startup.
    fn next_identity(&self) -> Result<ProviderRequestIdentity>;
}

/// Reusable runtime for one or more agent turns.
///
/// Clones share turn ownership: only one turn is active at a time, and starting another cancels
/// the previous one.
#[derive(Debug, Clone)]
pub struct AgentRuntime {
    stream_buffer_capacity: NonZeroUsize,
    tool_result_policy: ToolResultPolicy,
    turns: TurnScopeOwner,
    provider_request_identity_source: Option<Arc<dyn ProviderRequestIdentitySource>>,
}

struct ActiveRuntimeTurn {
    owner: TurnScopeOwner,
    scope: TurnScope,
    terminal: bool,
}

impl ActiveRuntimeTurn {
    fn new(
        owner: TurnScopeOwner,
        turn_id: impl Into<Arc<str>>,
        events: Arc<dyn TurnEventSink>,
        capabilities: InvocationCapabilities,
    ) -> Self {
        let scope = owner.begin_turn(turn_id, events, capabilities);
        Self {
            owner,
            scope,
            terminal: false,
        }
    }

    const fn scope(&self) -> &TurnScope {
        &self.scope
    }

    fn complete(&mut self) -> bool {
        let completed = self.owner.complete_turn(&self.scope);
        self.terminal = completed;
        completed
    }
}

impl Drop for ActiveRuntimeTurn {
    fn drop(&mut self) {
        if self.terminal {
            return;
        }
        let _ = self.owner.cancel_turn(&self.scope);
        let _ = self.scope.control().mark_cancelled();
        let _ = self.owner.release_terminal_turn(&self.scope);
    }
}

impl Default for AgentRuntime {
    fn default() -> Self {
        Self {
            stream_buffer_capacity: NonZeroUsize::new(DEFAULT_STREAM_BUFFER_CAPACITY)
                .expect("default stream buffer capacity must be positive"),
            tool_result_policy: ToolResultPolicy::default(),
            turns: TurnScopeOwner::new(),
            provider_request_identity_source: None,
        }
    }
}

impl AgentRuntime {
    /// Create a runtime with default settings.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Configure provider request identity allocation without changing session persistence.
    ///
    /// By default each request receives a fresh random session correlation ID and a turn
    /// ID derived from it. A supplied source replaces that allocation, including its entropy.
    #[must_use]
    pub fn with_provider_request_identity_source(
        mut self,
        source: Arc<dyn ProviderRequestIdentitySource>,
    ) -> Self {
        self.provider_request_identity_source = Some(source);
        self
    }

    /// Configure the maximum number of queued items for each runtime-created stream.
    ///
    /// When a consumer falls behind and this bound is reached, the runtime cancels the turn and
    /// terminates the stream with [`RuntimeError::StreamBufferFull`] rather than growing memory
    /// without bound.
    #[must_use]
    pub const fn with_stream_buffer_capacity(mut self, capacity: NonZeroUsize) -> Self {
        self.stream_buffer_capacity = capacity;
        self
    }

    /// Configure the policy applied to every model-visible tool result.
    #[must_use]
    pub fn with_tool_result_policy(mut self, policy: ToolResultPolicy) -> Self {
        self.tool_result_policy = policy;
        self
    }

    /// Return the configured model-visible tool-result policy.
    #[must_use]
    pub const fn tool_result_policy(&self) -> &ToolResultPolicy {
        &self.tool_result_policy
    }

    /// Return the configured maximum number of queued stream items.
    #[must_use]
    pub const fn stream_buffer_capacity(&self) -> NonZeroUsize {
        self.stream_buffer_capacity
    }

    /// Allocate and activate the runtime's next monotonic turn scope.
    ///
    /// Any prior runtime-owned scope is synchronously closed before this method returns.
    ///
    /// # Panics
    ///
    /// Panics if the runtime's turn generation space is exhausted.
    #[must_use]
    pub fn begin_turn_scope(
        &self,
        turn_id: impl Into<Arc<str>>,
        events: Arc<dyn TurnEventSink>,
        capabilities: InvocationCapabilities,
    ) -> TurnScope {
        self.turns.begin_turn(turn_id, events, capabilities)
    }

    /// Return the generation of the turn the runtime currently holds; `None` before the first turn
    /// and after the latest one is completed or released.
    #[must_use]
    pub fn active_turn_generation(&self) -> Option<TurnGeneration> {
        self.turns.active_generation()
    }

    /// Cancel a runtime-owned turn only if it is still active.
    #[must_use]
    pub fn cancel_turn_scope(&self, scope: &TurnScope) -> bool {
        self.turns.cancel_turn(scope)
    }

    /// Complete and release a runtime-owned turn only if it is still active.
    #[must_use]
    pub fn complete_turn_scope(&self, scope: &TurnScope) -> bool {
        self.turns.complete_turn(scope)
    }

    /// Stream a complete provider/tool conversation through one canonical scoped event surface.
    ///
    /// # Panics
    ///
    /// Panics if called outside the selected async runtime, which is needed to spawn the worker.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn run_streaming_provider_tool_loop<P>(
        &self,
        mut provider: P,
        request: AgentTurnRequest,
        catalog: Arc<dyn ToolCatalog>,
        authorization: Arc<dyn ToolAuthorizationCoordinator>,
        invoker: Arc<dyn ToolInvoker>,
        context: RuntimePermissionContext,
        host_context: Vec<bcode_tool::ToolHostContextEntry>,
        options: ToolExecutionOptions,
        events: Arc<dyn TurnEventSink>,
        capabilities: InvocationCapabilities,
        observer: Arc<dyn ToolRoundObserver>,
        planner: Arc<dyn ProviderRoundPlanner>,
    ) -> AgentLoopStream
    where
        P: ModelProviderInvoker + 'static,
    {
        let capacity = self.stream_buffer_capacity.get();
        let (sender, receiver) = mpsc::channel(capacity);
        let terminal = Arc::new(Mutex::new(None));
        let lifecycle = Arc::new(StreamLifecycle::new(request.cancellation.clone()));
        let worker = StreamWorker {
            _sender: sender.clone(),
            terminal: Arc::clone(&terminal),
            lifecycle: Arc::clone(&lifecycle),
            interrupted: Some(AgentLoopStreamItem::Error(interrupted_stream_worker())),
        };
        let runtime = self.clone();
        let stream_events: Arc<dyn TurnEventSink> = Arc::new(LoopStreamEventSink {
            configured: events,
            sender,
            terminal: Arc::clone(&terminal),
            cancellation: request.cancellation.clone(),
            capacity,
        });
        let parent_span = tracing::Span::current();
        let capture = bcode_xray::CaptureContext::current();
        switchy::unsync::task::spawn(
            in_capture_scope(capture, async move {
                let catalog = SharedToolCatalog(catalog);
                let result = runtime
                    .run_provider_tool_loop(
                        &mut provider,
                        request,
                        &catalog,
                        authorization.as_ref(),
                        invoker.as_ref(),
                        &context,
                        &host_context,
                        options,
                        stream_events,
                        capabilities,
                        observer.as_ref(),
                        planner.as_ref(),
                    )
                    .await;
                let item = match result {
                    Ok(response) => AgentLoopStreamItem::Finished(response),
                    Err(error) => AgentLoopStreamItem::Error(error),
                };
                worker.complete(item);
            })
            .instrument(parent_span),
        );
        AgentLoopStream {
            receiver,
            terminal,
            lifecycle,
        }
    }

    /// Run a complete provider/tool conversation through one canonical turn scope.
    ///
    /// Provider rounds, complete-batch preparation and authorization, ordered tool results, and
    /// continuation all share the same lifecycle and whole-turn timeout.
    ///
    /// The provider is asked for parallel tool calls only if `options.parallel` is set and
    /// `request.tool_call_policy.parallel` is `Some(true)`.
    ///
    /// # Errors
    ///
    /// Returns an error when provider execution, tool orchestration, host observation, scope
    /// completion, cancellation, or the whole-turn timeout fails.
    ///
    /// # Panics
    ///
    /// Panics if the runtime's turn generation space is exhausted.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_provider_tool_loop<P, C, A, I, O, R>(
        &self,
        provider: &mut P,
        request: AgentTurnRequest,
        catalog: &C,
        authorization: &A,
        invoker: &I,
        context: &RuntimePermissionContext,
        host_context: &[bcode_tool::ToolHostContextEntry],
        options: ToolExecutionOptions,
        events: Arc<dyn TurnEventSink>,
        capabilities: InvocationCapabilities,
        observer: &O,
        planner: &R,
    ) -> Result<AgentTurnResponse>
    where
        P: ModelProviderInvoker + ?Sized,
        C: ToolCatalog + Sync,
        A: ToolAuthorizationCoordinator + ?Sized,
        I: ToolInvoker + Sync + ?Sized,
        O: ToolRoundObserver + ?Sized,
        R: ProviderRoundPlanner + ?Sized,
    {
        let mut active_turn = ActiveRuntimeTurn::new(
            self.turns.clone(),
            format!("agent-turn:{}", context.session_id),
            events,
            capabilities,
        );
        let scope = active_turn.scope().clone();
        let turn_span = tracing::info_span!(
            target: "bcode::sdk",
            "bcode.agent_turn",
            session_id = %context.session_id,
            turn_id = %scope.turn_id(),
            provider_id = request.provider_plugin_id.as_deref().unwrap_or(""),
            model_id = %request.model_id,
            streaming = false,
        );
        let result = self
            .run_provider_tool_loop_in_scope(
                provider,
                request,
                catalog,
                authorization,
                invoker,
                context,
                host_context,
                options,
                &scope,
                observer,
                planner,
            )
            .instrument(turn_span)
            .await;
        match result {
            Ok(response) if active_turn.complete() => Ok(response),
            Ok(_) => Err(RuntimeError::Cancelled),
            Err(error) => Err(error),
        }
    }

    /// Run a complete provider/tool conversation inside an existing canonical scope.
    ///
    /// This lower-level entry point is intended for hosts that own scope allocation. It contains
    /// the same provider-round and tool-continuation loop as [`Self::run_provider_tool_loop`].
    ///
    /// Cancellation or timeout during a tool batch closes the scope and signals its cancellation
    /// handles only if this runtime owns it, as with [`Self::begin_turn_scope`]. Otherwise the
    /// host must close the scope itself.
    ///
    /// # Errors
    ///
    /// Returns an error under the same conditions as [`Self::run_provider_tool_loop`], except that
    /// this method does not complete the scope.
    #[allow(clippy::too_many_arguments)]
    #[allow(clippy::too_many_lines)]
    pub async fn run_provider_tool_loop_in_scope<P, C, A, I, O, R>(
        &self,
        provider: &mut P,
        mut request: AgentTurnRequest,
        catalog: &C,
        authorization: &A,
        invoker: &I,
        context: &RuntimePermissionContext,
        host_context: &[bcode_tool::ToolHostContextEntry],
        options: ToolExecutionOptions,
        scope: &TurnScope,
        observer: &O,
        planner: &R,
    ) -> Result<AgentTurnResponse>
    where
        P: ModelProviderInvoker + ?Sized,
        C: ToolCatalog + Sync,
        A: ToolAuthorizationCoordinator + ?Sized,
        I: ToolInvoker + Sync + ?Sized,
        O: ToolRoundObserver + ?Sized,
        R: ProviderRoundPlanner + ?Sized,
    {
        validate_tool_host_context(host_context)?;
        if !options.parallel {
            request.tool_call_policy.parallel = Some(false);
        }
        request.tool_call_policy.parallel.get_or_insert(false);
        let negotiated_parallel_policy = request.tool_call_policy.parallel;
        let structured_output = request.structured_output.clone();
        let requires_tool_free_finalization = structured_output.is_some()
            && request.structured_output_execution
                == bcode_model::CapabilityExecution::ToolFreeProviderRound
            && !request.tools.is_empty();
        let mut structured_output_finalization = false;
        if requires_tool_free_finalization {
            request.structured_output = None;
        }
        let mut rounds = ToolRoundState::new(request.max_tool_rounds);
        let turn_cancellation = request.cancellation.clone();
        let started = instant_now();
        let timeout = request.timeout;
        let mut provider_round = 0_u32;
        let mut repeated_batches = ToolBatchRepeatGuard::new(request.max_repeated_tool_batches);
        let mut all_events = Vec::new();
        let mut messages = initial_loop_messages(&request);

        loop {
            let provider_round_span = provider_round_span(scope, &request, provider_round);
            let planned_round = run_planned_provider_round(
                self,
                provider,
                request,
                planner,
                provider_round,
                &turn_cancellation,
                started,
                timeout,
                negotiated_parallel_policy,
                scope,
            )
            .instrument(provider_round_span)
            .await?;
            let response = planned_round.response;
            request = planned_round.request;
            all_events.extend(response.events.iter().cloned());
            let calls = response
                .events
                .iter()
                .filter_map(AgentRuntimeEvent::finished_tool_call)
                .cloned()
                .collect::<Vec<_>>();

            if (!requires_tool_free_finalization || structured_output_finalization)
                && request.stop_condition.as_ref().is_some_and(|condition| {
                    condition.should_stop(AgentLoopStopContext {
                        provider_round,
                        response: &response,
                        tool_calls: &calls,
                    })
                })
            {
                return Ok(stopped_agent_response(response, started, all_events));
            }
            if response.stop_reason != Some(StopReason::ToolCall) {
                if requires_tool_free_finalization && !structured_output_finalization {
                    structured_output_finalization = true;
                    let transition = AgentRuntimeEvent::StructuredOutputFinalizationStarted;
                    if !scope.emit(ScopedTurnEvent::Runtime(transition.clone())) {
                        return Err(RuntimeError::Cancelled);
                    }
                    all_events.push(transition);
                    if !response.text.is_empty() {
                        messages.push(ModelMessage {
                            role: MessageRole::Assistant,
                            content: vec![ContentBlock::Text {
                                text: response.text.clone(),
                            }],
                        });
                    }
                    messages.push(ModelMessage {
                        role: MessageRole::User,
                        content: vec![ContentBlock::Text {
                            text: bcode_model::STRUCTURED_OUTPUT_FINALIZATION_INSTRUCTION
                                .to_string(),
                        }],
                    });
                    request.messages.clone_from(&messages);
                    request.prompt.clear();
                    request.append_prompt = false;
                    request.tools.clear();
                    request.tool_call_policy = bcode_model::ToolCallRequestPolicy {
                        parallel: Some(false),
                        choice: bcode_model::ToolChoice::None,
                    };
                    request.structured_output.clone_from(&structured_output);
                    provider_round = provider_round.saturating_add(1);
                    continue;
                }
                return Ok(completed_agent_response(response, started, all_events));
            }
            if structured_output_finalization {
                return Err(RuntimeError::HostExtension(
                    "structured-output finalization requested a host tool despite tool-free execution"
                        .to_string(),
                ));
            }
            if calls.is_empty() {
                return Err(RuntimeError::EmptyProviderToolRound);
            }
            validate_provider_tool_calls(&calls)?;
            repeated_batches.observe(&calls)?;

            append_provider_tool_calls(&mut messages, &response, &calls);
            observer.before_tool_batch(&calls)?;
            let cancellation = request.cancellation.clone();
            let remaining = timeout
                .checked_sub(instant_now().saturating_duration_since(started))
                .ok_or(RuntimeError::Timeout { timeout })?;
            let mut batch_execution = Box::pin(self.execute_prepared_tool_batch_with_host_context(
                catalog,
                authorization,
                invoker,
                &calls,
                &mut rounds,
                context,
                host_context,
                options,
                scope,
            ));
            let batch = Box::pin(async {
                switchy::unsync::select! {
                biased;
                () = cancellation.cancelled() => {
                    let _ = self.cancel_turn_scope(scope);
                    switchy::unsync::select! {
                        _ = &mut batch_execution => {},
                        () = sleep(TOOL_SETTLEMENT_GRACE) => {},
                    }
                    Err(RuntimeError::Cancelled)
                }
                () = sleep(remaining) => {
                    let _ = self.cancel_turn_scope(scope);
                    switchy::unsync::select! {
                        _ = &mut batch_execution => {},
                        () = sleep(TOOL_SETTLEMENT_GRACE) => {},
                    }
                    Err(RuntimeError::Timeout { timeout })
                }
                batch = &mut batch_execution => batch,
                }
            })
            .await?;
            drop(batch_execution);

            let failure = append_tool_batch_results(
                &mut messages,
                &mut all_events,
                &calls,
                batch,
                scope,
                observer,
                &self.tool_result_policy,
            )?;
            if let Some(error) = failure {
                // A handler that never waits can fail before the batch notices the cancellation.
                return Err(if cancellation.is_cancelled() {
                    RuntimeError::Cancelled
                } else {
                    error
                });
            }
            request.messages.clone_from(&messages);
            request.prompt.clear();
            request.append_prompt = false;
            provider_round = provider_round.saturating_add(1);
        }
    }

    /// Execute an ordered tool-call batch with no additional host preparation context.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::execute_prepared_tool_batch_with_host_context`].
    #[allow(clippy::too_many_arguments)]
    pub async fn execute_prepared_tool_batch<C, A, I>(
        &self,
        catalog: &C,
        authorization: &A,
        invoker: &I,
        calls: &[ToolCall],
        rounds: &mut ToolRoundState,
        context: &RuntimePermissionContext,
        options: ToolExecutionOptions,
        scope: &TurnScope,
    ) -> Result<ToolBatchExecutionOutput>
    where
        C: ToolCatalog + Sync,
        A: ToolAuthorizationCoordinator + ?Sized,
        I: ToolInvoker + Sync + ?Sized,
    {
        self.execute_prepared_tool_batch_with_host_context(
            catalog,
            authorization,
            invoker,
            calls,
            rounds,
            context,
            &[],
            options,
            scope,
        )
        .await
    }

    /// Execute an ordered tool-call batch through neutral preparation and authorization contracts.
    ///
    /// The complete batch is prepared and authorized before invocation begins. When parallel mode
    /// is enabled, approved calls from this provider batch overlap without a default limit, or up
    /// to an explicitly configured `max_concurrency`; dependencies belong in later provider rounds. Results retain provider order regardless of
    /// completion order. `host_context` remains opaque to the runtime and is forwarded unchanged
    /// to every preparation request.
    ///
    /// `host_context` accepts at most 32 entries with unique `(schema, schema_version)` pairs,
    /// non-empty schema names of at most 128 bytes, and non-zero versions. Each JSON-encoded
    /// payload is limited to 64 KiB and the whole encoded context to 256 KiB.
    ///
    /// # Errors
    ///
    /// Returns an error when the tool-round budget is exhausted, host context is invalid or
    /// oversized, an authorization adapter returns an invalid response, or authorization cannot
    /// complete. Per-call resolution, preparation, denial, cancellation, and invocation failures
    /// are returned in the ordered batch output.
    #[allow(clippy::too_many_arguments)]
    pub async fn execute_prepared_tool_batch_with_host_context<C, A, I>(
        &self,
        catalog: &C,
        authorization: &A,
        invoker: &I,
        calls: &[ToolCall],
        rounds: &mut ToolRoundState,
        context: &RuntimePermissionContext,
        host_context: &[bcode_tool::ToolHostContextEntry],
        options: ToolExecutionOptions,
        scope: &TurnScope,
    ) -> Result<ToolBatchExecutionOutput>
    where
        C: ToolCatalog + Sync,
        A: ToolAuthorizationCoordinator + ?Sized,
        I: ToolInvoker + Sync + ?Sized,
    {
        validate_tool_host_context(host_context)?;
        if calls.is_empty() {
            return Ok(empty_batch_output());
        }
        rounds.begin_round()?;
        let provider_round = rounds.completed_rounds();
        let batch_span = tool_batch_span(scope, provider_round, calls.len(), options.parallel);
        let _batch_enter = batch_span.enter();
        let _batch_duration = RuntimePhaseDuration::start("batch", Some(provider_round));
        if !scope.control().accepts_normal_output() {
            record_scheduler_cancellations(scope, calls.len(), 0);
            return Ok(cancelled_batch_output(calls.len()));
        }

        let mut terminal = BTreeMap::<usize, Result<ToolExecutionOutput>>::new();
        let settlement = (0..calls.len())
            .map(|_| AtomicUsize::new(0))
            .collect::<Vec<_>>();
        let preparation_duration = RuntimePhaseDuration::start("preparation", Some(provider_round));
        let prepared = prepare_runtime_tool_batch(
            catalog,
            invoker,
            calls,
            host_context,
            Duration::from_millis(options.preparation_timeout_ms.get()),
            scope,
            &mut terminal,
        )
        .await;
        drop(preparation_duration);

        if !scope.control().accepts_normal_output() {
            record_scheduler_cancellations(scope, prepared.len(), 0);
            insert_cancelled_calls(&mut terminal, &prepared);
            return Ok(ordered_batch_output(calls.len(), terminal, &settlement));
        }

        let authorization_duration =
            RuntimePhaseDuration::start("authorization", Some(provider_round));
        let approved =
            authorize_runtime_tool_batch(authorization, prepared, context, scope, &mut terminal)
                .await;
        drop(authorization_duration);
        let approved = approved?;

        if !scope.control().accepts_normal_output() {
            record_scheduler_cancellations(scope, approved.len(), 0);
            insert_cancelled_calls(&mut terminal, &approved);
            return Ok(ordered_batch_output(calls.len(), terminal, &settlement));
        }

        let result_policy = &self.tool_result_policy;
        for group in provider_batch_execution_groups(approved, options.parallel) {
            if !scope.control().accepts_normal_output() {
                record_scheduler_cancellations(scope, group.len(), 0);
                for call in group {
                    terminal.insert(call.index, Err(RuntimeError::Cancelled));
                }
                continue;
            }
            let concurrency = batch_concurrency(options, group.len());
            let serialization_reason = if !options.parallel {
                Some("sequential_mode")
            } else if options
                .max_concurrency
                .is_some_and(|limit| limit.get() < group.len())
            {
                Some("concurrency_bound")
            } else {
                None
            };
            tracing::debug!(
                provider_round,
                batch_size = calls.len(),
                group_size = group.len(),
                configured_max_concurrency = ?options.max_concurrency.map(NonZeroUsize::get),
                effective_concurrency = concurrency,
                serialization_reason,
                "canonical tool execution group scheduled"
            );
            let execution = execute_runtime_tool_group(
                invoker,
                &group,
                concurrency,
                scope,
                result_policy,
                &settlement,
            )
            .await;
            let observed_concurrency = execution.record_settlement(scope, &mut terminal);
            tracing::debug!(
                provider_round,
                batch_size = calls.len(),
                group_size = group.len(),
                observed_concurrency,
                "canonical tool execution group completed"
            );
        }

        Ok(ordered_batch_output(calls.len(), terminal, &settlement))
    }

    /// Run a stateless text-generation turn through a provider invoker.
    ///
    /// # Errors
    ///
    /// Returns an error when provider invocation fails, the provider reports an error, the turn is
    /// cancelled, or the timeout expires.
    ///
    /// # Panics
    ///
    /// Panics if the runtime's turn generation space is exhausted.
    pub async fn run_text_turn<P>(
        &self,
        provider: &mut P,
        request: AgentTurnRequest,
    ) -> Result<AgentTurnResponse>
    where
        P: ModelProviderInvoker,
    {
        self.run_text_turn_internal(provider, request, None).await
    }

    /// Run a stateless text-generation turn and stream normalized events as they arrive.
    ///
    /// # Panics
    ///
    /// Panics if called outside the selected async runtime, which is needed to spawn the worker.
    #[must_use]
    pub fn run_streaming_text_turn<P>(
        &self,
        mut provider: P,
        request: AgentTurnRequest,
    ) -> AgentRuntimeStream
    where
        P: ModelProviderInvoker + 'static,
    {
        let capacity = self.stream_buffer_capacity.get();
        let (sender, receiver) = mpsc::channel(capacity);
        let terminal = Arc::new(Mutex::new(None));
        let lifecycle = Arc::new(StreamLifecycle::new(request.cancellation.clone()));
        let task_terminal = Arc::clone(&terminal);
        let worker = StreamWorker {
            _sender: sender.clone(),
            terminal: Arc::clone(&terminal),
            lifecycle: Arc::clone(&lifecycle),
            interrupted: Some(AgentRuntimeStreamItem::Error(interrupted_stream_worker())),
        };
        let runtime = self.clone();
        let parent_span = tracing::Span::current();
        let capture = bcode_xray::CaptureContext::current();
        switchy::unsync::task::spawn(
            in_capture_scope(capture, async move {
                let stream = StreamOutput {
                    sender: sender.clone(),
                    terminal: Arc::clone(&task_terminal),
                    cancellation: request.cancellation.clone(),
                    capacity,
                };
                let result = runtime
                    .run_text_turn_internal(&mut provider, request, Some(stream))
                    .await;
                let item = match result {
                    Ok(response) => AgentRuntimeStreamItem::Finished(response),
                    Err(error) => AgentRuntimeStreamItem::Error(error),
                };
                worker.complete(item);
            })
            .instrument(parent_span),
        );
        AgentRuntimeStream {
            receiver,
            terminal,
            lifecycle,
        }
    }

    /// Run one provider turn inside an existing canonical turn scope.
    ///
    /// The caller owns scope completion and may continue the same scope through tool execution and
    /// subsequent provider rounds.
    ///
    /// # Errors
    ///
    /// Returns an error when provider invocation fails, the provider reports an error, the turn is
    /// cancelled, the scope closes, or the timeout expires.
    pub async fn run_text_turn_in_scope<P>(
        &self,
        provider: &mut P,
        request: &AgentTurnRequest,
        scope: &TurnScope,
    ) -> Result<AgentTurnResponse>
    where
        P: ModelProviderInvoker + ?Sized,
    {
        if request.cancellation.is_cancelled() || !scope.accepts_work() {
            return Err(RuntimeError::Cancelled);
        }
        let start = instant_now();
        let model_request =
            model_turn_request(request, self.provider_request_identity_source.as_deref())?;
        // Identity allocation may synchronously request cancellation. Do not even
        // construct the provider future after admission has closed.
        if request.cancellation.is_cancelled() || !scope.accepts_work() {
            return Err(RuntimeError::Cancelled);
        }
        if remaining_provider_time(request, start).is_zero() {
            return Err(RuntimeError::Timeout {
                timeout: request.timeout,
            });
        }
        let provider_plugin_id = request.provider_plugin_id.as_deref();
        let mut turn = RunningProviderTurn::start(provider, provider_plugin_id, &model_request);
        let mut output = ProviderTurnOutput {
            provider_plugin_id,
            scope,
            start,
            events: Vec::new(),
            text: String::new(),
            usage: None,
            started: false,
        };
        loop {
            if !scope.accepts_work() {
                turn.cancel_and_settle().await;
                return Err(RuntimeError::Cancelled);
            }
            let event = match turn.next_step(request, scope, start).await {
                ProviderTurnStep::Event(event) => *event,
                ProviderTurnStep::Cancelled => {
                    turn.cancel_and_settle().await;
                    return Err(RuntimeError::Cancelled);
                }
                ProviderTurnStep::TimedOut => {
                    turn.cancel_and_settle().await;
                    return Err(RuntimeError::Timeout {
                        timeout: request.timeout,
                    });
                }
                ProviderTurnStep::Ended(result) => {
                    return output.finish_without_terminal_event(*result);
                }
            };
            if let Some(response) = output.apply(&mut turn, event).await? {
                return Ok(response);
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    async fn run_text_turn_internal<P>(
        &self,
        provider: &mut P,
        request: AgentTurnRequest,
        stream: Option<StreamOutput>,
    ) -> Result<AgentTurnResponse>
    where
        P: ModelProviderInvoker,
    {
        let stream_sink = stream.map_or_else(
            || RuntimeStreamEventSink {
                sender: None,
                terminal: None,
                cancellation: None,
                capacity: self.stream_buffer_capacity.get(),
            },
            |stream| RuntimeStreamEventSink {
                sender: Some(stream.sender),
                terminal: Some(stream.terminal),
                cancellation: Some(stream.cancellation),
                capacity: stream.capacity,
            },
        );
        let mut active_turn = ActiveRuntimeTurn::new(
            self.turns.clone(),
            "text-turn",
            Arc::new(stream_sink),
            InvocationCapabilities::default(),
        );
        let response = self
            .run_text_turn_in_scope(provider, &request, active_turn.scope())
            .await?;
        if !active_turn.complete() {
            return Err(RuntimeError::Cancelled);
        }
        Ok(response)
    }
}

enum EventDisposition {
    Continue(AgentRuntimeEvent),
    /// Provider continuation state is adapter/host-private and must not cross public runtime APIs.
    PrivateMetadata,
    Finished {
        stop_reason: StopReason,
    },
    Cancelled(AgentRuntimeEvent),
}

fn remaining_provider_time(request: &AgentTurnRequest, start: Instant) -> Duration {
    request
        .timeout
        .saturating_sub(instant_now().saturating_duration_since(start))
}

/// Next thing observed from a running provider turn.
enum ProviderTurnStep {
    /// The provider pushed an event.
    Event(Box<ProviderTurnEvent>),
    /// The provider's turn future completed and every queued event was delivered.
    Ended(Box<Result<RunTurnResponse>>),
    /// The request or scope was cancelled.
    Cancelled,
    /// The turn deadline expired.
    TimedOut,
}

enum ProviderTurnWake {
    Cancelled,
    TimedOut,
    Event(Option<Box<ProviderTurnEvent>>),
    Settled(Box<Result<RunTurnResponse>>),
}

/// One provider [`ModelProviderInvoker::run_turn`] call driven by the runtime.
///
/// The turn future is polled only while the runtime waits for its next event, so events are
/// consumed in the order they are produced. Dropping this value cancels the provider turn.
struct RunningProviderTurn<'a> {
    future: Option<RuntimeFuture<'a, RunTurnResponse>>,
    settled: Option<Result<RunTurnResponse>>,
    events: ProviderTurnEventReceiver,
    events_closed: bool,
    cancellation: CancellationToken,
    provider_plugin_id: Option<&'a str>,
    turn_id: &'a str,
}

impl<'a> RunningProviderTurn<'a> {
    fn start<P>(
        provider: &'a mut P,
        provider_plugin_id: Option<&'a str>,
        request: &'a ModelTurnRequest,
    ) -> Self
    where
        P: ModelProviderInvoker + ?Sized,
    {
        use futures::FutureExt as _;
        let (sink, events) = ProviderTurnEventSink::channel();
        let cancellation = CancellationToken::new();
        let provider_cancellation = cancellation.clone();
        let provider_span = tracing::info_span!(
            target: "bcode::sdk",
            "bcode.provider_operation",
            turn_id = %request.turn_id,
            provider_id = provider_plugin_id.unwrap_or(""),
            model_id = %request.model_id,
            operation = "run",
        );
        // Custom providers can panic while constructing or polling the turn future. Isolate
        // both without exposing the payload or treating the failure as release.
        let future: RuntimeFuture<'a, RunTurnResponse> = if let Ok(future) =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                provider.run_turn(provider_plugin_id, request, sink, provider_cancellation)
            })) {
            Box::pin(
                std::panic::AssertUnwindSafe(future.instrument(provider_span))
                    .catch_unwind()
                    .map(|result| {
                        result.unwrap_or_else(|_| {
                            Err(RuntimeError::ProviderExecutionUnverified(
                                "provider turn panicked; resource release is unverified".into(),
                            ))
                        })
                    }),
            )
        } else {
            Box::pin(async {
                Err(RuntimeError::ProviderExecutionUnverified(
                    "provider startup panicked; partial acquisition cleanup is unverified".into(),
                ))
            })
        };
        Self {
            future: Some(future),
            settled: None,
            events,
            events_closed: false,
            cancellation,
            provider_plugin_id,
            turn_id: &request.turn_id,
        }
    }

    /// Wait for the next provider event, the end of the turn, cancellation, or the deadline.
    ///
    /// Events queued before the turn future completed are always delivered before
    /// [`ProviderTurnStep::Ended`].
    async fn next_step(
        &mut self,
        request: &AgentTurnRequest,
        scope: &TurnScope,
        start: Instant,
    ) -> ProviderTurnStep {
        loop {
            let Some(future) = self.future.as_mut() else {
                if let Some(event) = self.events.try_recv() {
                    return ProviderTurnStep::Event(Box::new(event));
                }
                return ProviderTurnStep::Ended(Box::new(self.settled.take().unwrap_or_else(
                    || {
                        Err(RuntimeError::ProviderInvocation(
                            "provider turn already ended".into(),
                        ))
                    },
                )));
            };
            let remaining = remaining_provider_time(request, start);
            let scope_cancellation = scope.control().cancellation();
            let events = &mut self.events;
            let events_closed = self.events_closed;
            let next_event = async move {
                if events_closed {
                    std::future::pending().await
                } else {
                    events.recv().await.map(Box::new)
                }
            };
            let wake = switchy::unsync::select! {
                biased;
                () = request.cancellation.cancelled() => ProviderTurnWake::Cancelled,
                () = scope_cancellation.cancelled() => ProviderTurnWake::Cancelled,
                () = sleep(remaining) => ProviderTurnWake::TimedOut,
                event = next_event => ProviderTurnWake::Event(event),
                result = future => ProviderTurnWake::Settled(Box::new(result)),
            };
            match wake {
                ProviderTurnWake::Cancelled => return ProviderTurnStep::Cancelled,
                ProviderTurnWake::TimedOut => return ProviderTurnStep::TimedOut,
                ProviderTurnWake::Event(Some(event)) => return ProviderTurnStep::Event(event),
                // Every sink handle is gone; only the turn's completion remains to observe.
                ProviderTurnWake::Event(None) => self.events_closed = true,
                ProviderTurnWake::Settled(result) => {
                    self.future = None;
                    self.settled = Some(*result);
                }
            }
        }
    }

    /// Wait (bounded) for the provider turn to end without requesting cancellation.
    ///
    /// A provider that does not end within [`PROVIDER_SETTLEMENT_GRACE`] after its terminal event
    /// is cancelled and dropped, and its release is reported as unverified.
    async fn settle(&mut self) -> Result<RunTurnResponse> {
        if let Some(future) = self.future.take() {
            if let Ok(result) = runtime_timeout(PROVIDER_SETTLEMENT_GRACE, future).await {
                self.settled = Some(result);
            } else {
                self.cancellation.cancel();
                return Err(RuntimeError::ProviderExecutionUnverified(
                    "provider turn did not end after its terminal event; resource release is unverified"
                        .into(),
                ));
            }
        }
        self.settled
            .take()
            .unwrap_or_else(|| Ok(RunTurnResponse::default()))
    }

    /// Cancel the provider turn and wait (bounded) for it to end.
    ///
    /// Returns whether the provider's release is verified: the turn future completed without
    /// panicking within [`PROVIDER_SETTLEMENT_GRACE`]. A turn that does not end in time is
    /// dropped, which requests cancellation of any externally dispatched work.
    async fn cancel_and_settle(&mut self) -> bool {
        tracing::info!(
            target: "bcode::sdk",
            event = "bcode.cancellation",
            provider_id = self.provider_plugin_id.unwrap_or(""),
            provider_turn_id = %self.turn_id,
        );
        self.cancellation.cancel();
        let released = match self.future.take() {
            Some(future) => matches!(
                runtime_timeout(PROVIDER_SETTLEMENT_GRACE, future).await,
                Ok(result) if !matches!(result, Err(RuntimeError::ProviderExecutionUnverified(_)))
            ),
            None => !matches!(
                self.settled.take(),
                Some(Err(RuntimeError::ProviderExecutionUnverified(_)))
            ),
        };
        if !released {
            // Custom provider errors may contain secrets; expose only the failed operation.
            tracing::warn!(
                target: "bcode::sdk",
                event = "bcode.provider_cleanup_failed",
                operation = "cancel",
                "provider turn cancellation failed; resource release is not confirmed"
            );
        }
        released
    }
}

impl Drop for RunningProviderTurn<'_> {
    fn drop(&mut self) {
        // Abandonment (including the caller dropping the runtime future) cancels the provider
        // turn; the turn future itself is dropped right after this.
        if self.future.is_some() {
            self.cancellation.cancel();
        }
    }
}

/// Runtime-visible output accumulated from one provider turn.
struct ProviderTurnOutput<'a> {
    provider_plugin_id: Option<&'a str>,
    scope: &'a TurnScope,
    start: Instant,
    events: Vec<AgentRuntimeEvent>,
    text: String,
    usage: Option<TokenUsage>,
    started: bool,
}

impl ProviderTurnOutput<'_> {
    /// Emit the runtime's `TurnStarted` once the provider demonstrably started its turn.
    fn ensure_started(&mut self) -> bool {
        if self.started {
            return true;
        }
        let event = AgentRuntimeEvent::TurnStarted;
        if !self.scope.emit(ScopedTurnEvent::Runtime(event.clone())) {
            return false;
        }
        self.events.push(event);
        self.started = true;
        true
    }

    async fn apply(
        &mut self,
        turn: &mut RunningProviderTurn<'_>,
        event: ProviderTurnEvent,
    ) -> Result<Option<AgentTurnResponse>> {
        if !self.ensure_started() {
            turn.cancel_and_settle().await;
            return Err(RuntimeError::Cancelled);
        }
        let disposition = match normalize_provider_event_logged(
            self.provider_plugin_id,
            event,
            &mut self.text,
            &mut self.usage,
        ) {
            Ok(disposition) => disposition,
            Err(error) => {
                let error = if turn.cancel_and_settle().await {
                    error
                } else {
                    RuntimeError::ProviderExecutionUnverified(
                        "provider event failed and resource release is unverified".into(),
                    )
                };
                return Err(terminal_after_visible_output(error, &self.events));
            }
        };
        match disposition {
            EventDisposition::Continue(event) => {
                if !self.scope.emit(ScopedTurnEvent::Runtime(event.clone())) {
                    turn.cancel_and_settle().await;
                    return Err(RuntimeError::Cancelled);
                }
                self.events.push(event);
                Ok(None)
            }
            EventDisposition::PrivateMetadata => Ok(None),
            EventDisposition::Finished { stop_reason } => {
                turn.settle()
                    .await
                    .map_err(|error| match error {
                        RuntimeError::ProviderExecutionUnverified(_) => error,
                        _ => RuntimeError::ProviderExecutionUnverified(
                            "provider turn failed after finishing; resource release is unverified"
                                .into(),
                        ),
                    })
                    .map_err(|error| terminal_after_visible_output(error, &self.events))?;
                self.finish(stop_reason).map(Some)
            }
            EventDisposition::Cancelled(event) => {
                // Event delivery may be rejected by a closed scope, but the provider turn still
                // has to end before cancellation is reported.
                if self.scope.emit(ScopedTurnEvent::Runtime(event.clone())) {
                    self.events.push(event);
                }
                turn.cancel_and_settle().await;
                Err(RuntimeError::Cancelled)
            }
        }
    }

    /// Complete a turn whose future ended without delivering a terminal event.
    fn finish_without_terminal_event(
        &mut self,
        result: Result<RunTurnResponse>,
    ) -> Result<AgentTurnResponse> {
        let response =
            result.map_err(|error| terminal_after_visible_output(error, &self.events))?;
        if !self.ensure_started() {
            return Err(RuntimeError::Cancelled);
        }
        match response.stop_reason {
            Some(StopReason::Cancelled) => Err(RuntimeError::Cancelled),
            Some(StopReason::Error) | None => Err(terminal_after_visible_output(
                RuntimeError::ProviderInvocation(
                    "provider turn ended without a terminal event".into(),
                ),
                &self.events,
            )),
            Some(stop_reason) => self.finish(stop_reason),
        }
    }

    fn finish(&mut self, stop_reason: StopReason) -> Result<AgentTurnResponse> {
        record_usage(self.scope, self.provider_plugin_id, self.usage.as_ref());
        let finished_event = finished_event(
            self.usage.as_ref(),
            instant_now().saturating_duration_since(self.start),
            stop_reason,
        );
        if !self
            .scope
            .emit(ScopedTurnEvent::Runtime(finished_event.clone()))
        {
            return Err(RuntimeError::Cancelled);
        }
        self.events.push(finished_event);
        Ok(AgentTurnResponse {
            text: std::mem::take(&mut self.text),
            stop_reason: Some(stop_reason),
            usage: self.usage.take(),
            latency_ms: duration_millis(instant_now().saturating_duration_since(self.start)),
            termination_reason: AgentLoopTerminationReason::ProviderStop,
            events: std::mem::take(&mut self.events),
        })
    }
}

fn record_usage(scope: &TurnScope, provider_plugin_id: Option<&str>, usage: Option<&TokenUsage>) {
    let Some(usage) = usage else {
        return;
    };
    tracing::info!(
        target: "bcode::sdk",
        event = "bcode.usage",
        turn_id = %scope.turn_id(),
        provider_id = provider_plugin_id.unwrap_or(""),
        input_tokens = usage.input_tokens.map_or(0, u64::from),
        output_tokens = usage.output_tokens.map_or(0, u64::from),
        total_tokens = usage.metered_total_tokens().map_or(0, u64::from),
        cached_input_tokens = usage.cached_input_tokens.map_or(0, u64::from),
        cache_write_input_tokens = usage.cache_write_input_tokens.map_or(0, u64::from),
        reasoning_tokens = usage.reasoning_tokens.map_or(0, u64::from),
        usage_available = usage.metered_total_tokens().is_some(),
    );
}

fn terminal_after_visible_output(
    error: RuntimeError,
    events: &[AgentRuntimeEvent],
) -> RuntimeError {
    let visible = events.iter().any(|event| {
        matches!(
            event,
            AgentRuntimeEvent::Output { .. }
                | AgentRuntimeEvent::TextDelta(_)
                | AgentRuntimeEvent::ReasoningDelta(_)
                | AgentRuntimeEvent::ReasoningActivity(_)
                | AgentRuntimeEvent::ToolCallStarted { .. }
                | AgentRuntimeEvent::ToolCallDelta { .. }
                | AgentRuntimeEvent::ToolCallFinished(_)
                | AgentRuntimeEvent::ToolResult(_)
        )
    });
    if visible
        && matches!(
            error,
            RuntimeError::ProviderInvocation(_) | RuntimeError::Provider { .. }
        )
    {
        RuntimeError::ProviderAfterOutput(Box::new(error))
    } else {
        error
    }
}

fn normalize_provider_event_logged(
    provider_plugin_id: Option<&str>,
    event: ProviderTurnEvent,
    text: &mut String,
    usage: &mut Option<TokenUsage>,
) -> Result<EventDisposition> {
    if let ProviderTurnEvent::Error { error } = &event {
        tracing::info!(
            target: "bcode::sdk",
            event = "bcode.error",
            error_origin = "provider",
            provider_id = provider_plugin_id.unwrap_or(""),
            provider_error_code = error.code.as_str(),
            provider_error_category = provider_error_category_label(error.category),
            retryable = error.retryable,
            request_id = error.request_id.as_deref().unwrap_or(""),
        );
    }
    normalize_provider_event(event, text, usage)
}

fn finished_event(
    usage: Option<&TokenUsage>,
    latency: Duration,
    stop_reason: StopReason,
) -> AgentRuntimeEvent {
    AgentRuntimeEvent::Finished {
        stop_reason,
        usage: usage.cloned(),
        latency_ms: duration_millis(latency),
    }
}

fn provider_round_span(
    scope: &TurnScope,
    request: &AgentTurnRequest,
    provider_round: u32,
) -> tracing::Span {
    tracing::info_span!(
        target: "bcode::sdk",
        "bcode.provider_round",
        turn_id = %scope.turn_id(),
        provider_id = request.provider_plugin_id.as_deref().unwrap_or(""),
        model_id = %request.model_id,
        round = provider_round,
    )
}

fn tool_batch_span(
    scope: &TurnScope,
    provider_round: u32,
    batch_size: usize,
    parallel: bool,
) -> tracing::Span {
    tracing::info_span!(
        target: "bcode::sdk",
        "bcode.tool_batch",
        turn_id = %scope.turn_id(),
        provider_round,
        batch_size,
        parallel,
    )
}

/// Run a future under the explicitly captured originating observation context.
async fn in_capture_scope<F: std::future::Future>(
    capture: Option<bcode_xray::CaptureContext>,
    future: F,
) -> F::Output {
    if let Some(capture) = capture {
        capture.scope(future).await
    } else {
        future.await
    }
}

fn tool_capture(scope: &TurnScope, tool_call_id: &str) -> Option<bcode_xray::CaptureContext> {
    scope.capture_context().map(|capture| {
        let mut correlation = capture.correlation().clone();
        correlation.tool_call_id = Some(tool_call_id.to_owned());
        capture.with_correlation(correlation)
    })
}

struct ToolQueueObservation {
    observation: RuntimeObservation,
    cancellation: CancellationToken,
}

impl Drop for ToolQueueObservation {
    fn drop(&mut self) {
        if self.cancellation.is_cancelled() {
            self.observation.finish("cancelled_before_start");
        }
    }
}

struct RuntimeObservation {
    capture: Option<bcode_xray::CaptureContext>,
    operation: &'static str,
    started: Instant,
    finished: bool,
}

impl RuntimeObservation {
    fn start(capture: Option<bcode_xray::CaptureContext>, operation: &'static str) -> Self {
        if let Some(capture) = &capture {
            capture.emit(
                "runtime",
                "operation_started",
                serde_json::json!({"operation": operation}),
                false,
            );
        }
        Self {
            capture,
            operation,
            started: instant_now(),
            finished: false,
        }
    }

    fn finish(&mut self, outcome: &'static str) {
        if self.finished {
            return;
        }
        self.finished = true;
        if let Some(capture) = &self.capture {
            capture.emit("runtime", "operation_finished", serde_json::json!({
                "operation": self.operation,
                "outcome": outcome,
                "duration_ms": duration_millis(instant_now().saturating_duration_since(self.started)),
            }), false);
        }
    }
}

impl Drop for RuntimeObservation {
    fn drop(&mut self) {
        self.finish("unfinished");
    }
}

struct RuntimePhaseDuration {
    phase: &'static str,
    provider_round: Option<u32>,
    started: Instant,
}

impl RuntimePhaseDuration {
    fn start(phase: &'static str, provider_round: Option<u32>) -> Self {
        Self {
            phase,
            provider_round,
            started: instant_now(),
        }
    }
}

impl Drop for RuntimePhaseDuration {
    fn drop(&mut self) {
        tracing::debug!(
            provider_round = ?self.provider_round,
            phase = self.phase,
            duration_ms = duration_millis(instant_now().saturating_duration_since(self.started)),
            "canonical runtime phase completed"
        );
    }
}

fn record_scheduler_cancellations(scope: &TurnScope, queued: usize, running: usize) {
    scope.control().record_queued_cancellations(queued);
    scope.control().record_running_cancellations(running);
    tracing::info!(
        target: "bcode::sdk",
        event = "bcode.cancellation",
        turn_id = %scope.turn_id(),
        queued_cancellations = queued,
        running_cancellations = running,
        discarded_late_events = scope.control().discarded_normal_event_count(),
    );
    tracing::debug!(
        running_cancellations = running,
        discarded_late_events = scope.control().discarded_normal_event_count(),
        "canonical tool scheduler observed cancellation"
    );
}

fn insert_cancelled_calls(
    terminal: &mut BTreeMap<usize, Result<ToolExecutionOutput>>,
    calls: &[PreparedRuntimeToolCall],
) {
    terminal.extend(
        calls
            .iter()
            .map(|call| (call.index, Err(RuntimeError::Cancelled))),
    );
}

async fn authorize_runtime_tool_batch<A>(
    authorization: &A,
    prepared: Vec<PreparedRuntimeToolCall>,
    context: &RuntimePermissionContext,
    scope: &TurnScope,
    terminal: &mut BTreeMap<usize, Result<ToolExecutionOutput>>,
) -> Result<Vec<PreparedRuntimeToolCall>>
where
    A: ToolAuthorizationCoordinator + ?Sized,
{
    let mut observation = RuntimeObservation::start(scope.capture_context(), "tool_authorization");
    let mut call_observations = prepared
        .iter()
        .map(|call| {
            RuntimeObservation::start(
                tool_capture(scope, &call.call.id),
                "tool_authorization_wait",
            )
        })
        .collect::<Vec<_>>();
    let requests = prepared
        .iter()
        .map(|prepared| ToolAuthorizationRequest {
            index: prepared.index,
            call: prepared.call.clone(),
            tool: prepared.tool.clone(),
            facts: prepared.invocation.preparation.authorization.clone(),
            context: context.clone(),
        })
        .collect::<Vec<_>>();
    let authorization_future = authorization.authorize_batch(&requests, scope);
    let cancellation = scope.control().cancellation();
    let decisions = switchy::unsync::select! {
        biased;
        () = cancellation.cancelled() => {
            observation.finish("cancelled");
            for observation in &mut call_observations {
                observation.finish("cancelled");
            }
            record_scheduler_cancellations(scope, prepared.len(), 0);
            insert_cancelled_calls(terminal, &prepared);
            return Ok(Vec::new());
        }
        decisions = authorization_future => match decisions {
            Ok(decisions) => decisions,
            Err(error) => {
                observation.finish("failed");
                for observation in &mut call_observations {
                    observation.finish("failed");
                }
                return Err(error);
            }
        },
    };
    if decisions.len() != prepared.len() {
        observation.finish("invalid_response");
        for observation in &mut call_observations {
            observation.finish("invalid_response");
        }
        return Err(RuntimeError::InvalidBatchResponse {
            component: "authorization",
            expected: prepared.len(),
            actual: decisions.len(),
        });
    }

    observation.finish("completed");
    Ok(apply_tool_authorization_decisions(
        prepared,
        decisions,
        call_observations,
        scope,
        terminal,
    ))
}

fn apply_tool_authorization_decisions(
    prepared: Vec<PreparedRuntimeToolCall>,
    decisions: Vec<ToolAuthorizationDecision>,
    call_observations: Vec<RuntimeObservation>,
    scope: &TurnScope,
    terminal: &mut BTreeMap<usize, Result<ToolExecutionOutput>>,
) -> Vec<PreparedRuntimeToolCall> {
    let mut approved = Vec::with_capacity(prepared.len());
    for ((prepared, decision), mut wait) in
        prepared.into_iter().zip(decisions).zip(call_observations)
    {
        wait.finish(match &decision {
            ToolAuthorizationDecision::Allow => "allow",
            ToolAuthorizationDecision::Ask(_) => "ask",
            ToolAuthorizationDecision::Deny(_) => "deny",
        });
        if let Some(capture) = scope.capture_context() {
            let mut correlation = capture.correlation().clone();
            correlation.tool_call_id = Some(prepared.call.id.clone());
            capture.with_correlation(correlation).emit(
                "runtime",
                "tool_authorization_decided",
                serde_json::json!({
                    "decision": match &decision {
                        ToolAuthorizationDecision::Allow => "allow",
                        ToolAuthorizationDecision::Ask(_) => "ask",
                        ToolAuthorizationDecision::Deny(_) => "deny",
                    },
                }),
                false,
            );
        }
        match decision {
            ToolAuthorizationDecision::Allow => approved.push(prepared),
            ToolAuthorizationDecision::Ask(reason) => {
                terminal.insert(
                    prepared.index,
                    Err(RuntimeError::PermissionRequired(reason)),
                );
            }
            ToolAuthorizationDecision::Deny(reason) => {
                terminal.insert(prepared.index, Err(RuntimeError::PermissionDenied(reason)));
            }
        }
    }
    approved
}

async fn prepare_runtime_tool_batch<C, I>(
    catalog: &C,
    invoker: &I,
    calls: &[ToolCall],
    host_context: &[bcode_tool::ToolHostContextEntry],
    preparation_timeout: Duration,
    scope: &TurnScope,
    terminal: &mut BTreeMap<usize, Result<ToolExecutionOutput>>,
) -> Vec<PreparedRuntimeToolCall>
where
    C: ToolCatalog + ?Sized,
    I: ToolInvoker + ?Sized,
{
    let mut prepared = Vec::with_capacity(calls.len());
    for (index, call) in calls.iter().enumerate() {
        if !scope.control().accepts_normal_output() {
            scope.control().record_queued_cancellations(1);
            terminal.insert(index, Err(RuntimeError::Cancelled));
            continue;
        }
        let Some(tool) = catalog.find_tool(&call.name) else {
            terminal.insert(index, Err(RuntimeError::ToolNotFound(call.name.clone())));
            continue;
        };
        let call = &canonical_tool_call(call, &tool.definition);
        let invocation = tool_invocation_descriptor(call);
        let preparation_request = ToolPreparationRequest {
            invocation: invocation.clone(),
            host_context: host_context.to_vec(),
        };
        let preparation_scope = PreparationScope::new(scope.clone(), host_context.to_vec());
        let mut preparation_observation =
            RuntimeObservation::start(tool_capture(scope, &call.id), "tool_preparation");
        let preparation = invoker.prepare_tool(&tool, &preparation_request, &preparation_scope);
        let cancellation = scope.control().cancellation();
        let prepared_result = switchy::unsync::select! {
            biased;
            () = cancellation.cancelled() => Err(RuntimeError::Cancelled),
            result = runtime_timeout(preparation_timeout, preparation) => result.unwrap_or_else(
                |_| Err(RuntimeError::ToolPreparationTimeout {
                    tool_name: call.name.clone(),
                    timeout: preparation_timeout,
                }),
            ),
        };
        preparation_observation.finish(match &prepared_result {
            Ok(_) => "prepared",
            Err(RuntimeError::Cancelled) => "cancelled",
            Err(RuntimeError::ToolPreparationTimeout { .. }) => "timed_out",
            Err(_) => "failed",
        });
        match prepared_result {
            Ok(preparation) => prepared.push(PreparedRuntimeToolCall {
                index,
                call: call.clone(),
                tool,
                invocation: PreparedToolInvocation {
                    invocation,
                    preparation,
                },
            }),
            Err(error) => {
                terminal.insert(index, Err(error));
            }
        }
    }
    prepared
}

struct PlannedProviderRound {
    request: AgentTurnRequest,
    response: AgentTurnResponse,
}

#[allow(clippy::too_many_arguments)]
async fn run_planned_provider_round<P, R>(
    runtime: &AgentRuntime,
    provider: &mut P,
    mut proposed_request: AgentTurnRequest,
    planner: &R,
    round: u32,
    turn_cancellation: &CancellationToken,
    started: Instant,
    timeout: Duration,
    negotiated_parallel_policy: Option<bool>,
    scope: &TurnScope,
) -> Result<PlannedProviderRound>
where
    P: ModelProviderInvoker + ?Sized,
    R: ProviderRoundPlanner + ?Sized,
{
    let mut attempt = 0_u32;
    let mut previous_failure = None;
    loop {
        proposed_request.timeout = remaining_turn_duration(started, timeout)?;
        proposed_request.cancellation = turn_cancellation.clone();
        let plan = plan_provider_round(
            planner,
            ProviderRoundPlanContext {
                round,
                attempt,
                proposed_request: &proposed_request,
                previous_failure: previous_failure.as_ref(),
                scope,
            },
            turn_cancellation,
            started,
            timeout,
            scope,
        )
        .await?;
        let (request, delay) = match plan {
            ProviderRoundPlan::Proceed { request } => (request, None),
            ProviderRoundPlan::RetryAfter { request, delay } => {
                tracing::info!(
                    target: "bcode::sdk",
                    event = "bcode.retry_scheduled",
                    turn_id = %scope.turn_id(),
                    provider_id = request.provider_plugin_id.as_deref().unwrap_or(""),
                    model_id = %request.model_id,
                    round,
                    attempt,
                    delay_ms = duration_millis(delay),
                );
                (request, Some(delay))
            }
            ProviderRoundPlan::Fail { error } => {
                return Err(error.or(previous_failure).unwrap_or_else(|| {
                    RuntimeError::HostExtension(
                        "provider planner returned fail before a provider attempt without an error"
                            .to_string(),
                    )
                }));
            }
        };
        if let Some(delay) = delay {
            wait_for_provider_retry_delay(delay, turn_cancellation, started, timeout, scope)
                .await?;
        }
        proposed_request = request;
        proposed_request.tool_call_policy.parallel = negotiated_parallel_policy;
        proposed_request.timeout = remaining_turn_duration(started, timeout)?;
        proposed_request.cancellation = turn_cancellation.clone();
        match runtime
            .run_text_turn_in_scope(provider, &proposed_request, scope)
            .await
        {
            Ok(response) => {
                return Ok(PlannedProviderRound {
                    request: proposed_request,
                    response,
                });
            }
            Err(RuntimeError::Cancelled) => return Err(RuntimeError::Cancelled),
            Err(RuntimeError::Timeout { .. }) => {
                return Err(RuntimeError::Timeout { timeout });
            }
            Err(error) => {
                record_runtime_error(&error, &proposed_request);
                previous_failure = Some(error);
                attempt = attempt.saturating_add(1);
            }
        }
    }
}

fn record_runtime_error(error: &RuntimeError, request: &AgentTurnRequest) {
    let (origin, code, category, retryable, request_id) = match error {
        RuntimeError::Provider {
            code,
            error: provider_error,
            ..
        } => (
            "provider",
            code.as_str(),
            provider_error_category_label(provider_error.category),
            provider_error.retryable,
            provider_error.request_id.as_deref().unwrap_or(""),
        ),
        RuntimeError::ProviderAfterOutput(error) => {
            record_runtime_error(error, request);
            return;
        }
        RuntimeError::ProviderInvocation(_) => ("provider", "invocation", "", false, ""),
        RuntimeError::ToolExecution { .. } => ("tool", "tool_execution", "", false, ""),
        RuntimeError::Cancelled => ("runtime", "cancelled", "", false, ""),
        RuntimeError::Timeout { .. } => ("runtime", "timeout", "", false, ""),
        _ => ("runtime", "runtime_error", "", false, ""),
    };
    tracing::info!(
        target: "bcode::sdk",
        event = "bcode.error",
        error_origin = origin,
        provider_id = request.provider_plugin_id.as_deref().unwrap_or(""),
        model_id = %request.model_id,
        provider_error_code = code,
        provider_error_category = category,
        retryable,
        request_id,
    );
}

const fn provider_error_category_label(
    category: bcode_model::ProviderErrorCategory,
) -> &'static str {
    match category {
        bcode_model::ProviderErrorCategory::Config => "config",
        bcode_model::ProviderErrorCategory::Auth => "auth",
        bcode_model::ProviderErrorCategory::RateLimit => "rate_limit",
        bcode_model::ProviderErrorCategory::Network => "network",
        bcode_model::ProviderErrorCategory::Timeout => "timeout",
        bcode_model::ProviderErrorCategory::ModelNotFound => "model_not_found",
        bcode_model::ProviderErrorCategory::ContextLength => "context_length",
        bcode_model::ProviderErrorCategory::InvalidRequest => "invalid_request",
        bcode_model::ProviderErrorCategory::UnsupportedFeature => "unsupported_feature",
        bcode_model::ProviderErrorCategory::ProviderInternal => "provider_internal",
        bcode_model::ProviderErrorCategory::Overloaded => "overloaded",
        bcode_model::ProviderErrorCategory::Cancelled => "cancelled",
    }
}

async fn plan_provider_round<R>(
    planner: &R,
    context: ProviderRoundPlanContext<'_>,
    turn_cancellation: &CancellationToken,
    started: Instant,
    timeout: Duration,
    scope: &TurnScope,
) -> Result<ProviderRoundPlan>
where
    R: ProviderRoundPlanner + ?Sized,
{
    let remaining = remaining_turn_duration(started, timeout)?;
    let scope_cancellation = scope.control().cancellation();
    switchy::unsync::select! {
        biased;
        () = turn_cancellation.cancelled() => Err(RuntimeError::Cancelled),
        () = scope_cancellation.cancelled() => Err(RuntimeError::Cancelled),
        () = sleep(remaining) => Err(RuntimeError::Timeout { timeout }),
        plan = planner.plan_round(context) => plan,
    }
}

async fn wait_for_provider_retry_delay(
    delay: Duration,
    turn_cancellation: &CancellationToken,
    started: Instant,
    timeout: Duration,
    scope: &TurnScope,
) -> Result<()> {
    let remaining = remaining_turn_duration(started, timeout)?;
    let scope_cancellation = scope.control().cancellation();
    switchy::unsync::select! {
        biased;
        () = turn_cancellation.cancelled() => Err(RuntimeError::Cancelled),
        () = scope_cancellation.cancelled() => Err(RuntimeError::Cancelled),
        () = sleep(remaining) => Err(RuntimeError::Timeout { timeout }),
        () = sleep(delay) => Ok(()),
    }
}

fn duration_millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn remaining_turn_duration(started: Instant, timeout: Duration) -> Result<Duration> {
    timeout
        .checked_sub(instant_now().saturating_duration_since(started))
        .ok_or(RuntimeError::Timeout { timeout })
}

fn completed_agent_response(
    response: AgentTurnResponse,
    started: Instant,
    events: Vec<AgentRuntimeEvent>,
) -> AgentTurnResponse {
    let usage = aggregate_finished_usage(&events).or(response.usage);
    AgentTurnResponse {
        text: response.text,
        stop_reason: response.stop_reason,
        usage,
        latency_ms: duration_millis(instant_now().saturating_duration_since(started)),
        termination_reason: AgentLoopTerminationReason::ProviderStop,
        events,
    }
}

fn stopped_agent_response(
    response: AgentTurnResponse,
    started: Instant,
    events: Vec<AgentRuntimeEvent>,
) -> AgentTurnResponse {
    let usage = aggregate_finished_usage(&events).or(response.usage);
    AgentTurnResponse {
        text: response.text,
        stop_reason: response.stop_reason,
        usage,
        latency_ms: duration_millis(instant_now().saturating_duration_since(started)),
        termination_reason: AgentLoopTerminationReason::StopCondition,
        events,
    }
}

fn aggregate_finished_usage(events: &[AgentRuntimeEvent]) -> Option<TokenUsage> {
    let usages = events
        .iter()
        .filter_map(|event| match event {
            AgentRuntimeEvent::Finished { usage, .. } => usage.as_ref(),
            _ => None,
        })
        .collect::<Vec<_>>();
    (!usages.is_empty()).then(|| TokenUsage {
        input_tokens: aggregate_complete_bucket(&usages, |usage| usage.input_tokens),
        output_tokens: aggregate_complete_bucket(&usages, |usage| usage.output_tokens),
        total_tokens: aggregate_complete_bucket(&usages, |usage| usage.total_tokens),
        cached_input_tokens: aggregate_complete_bucket(&usages, |usage| usage.cached_input_tokens),
        cache_write_input_tokens: aggregate_complete_bucket(&usages, |usage| {
            usage.cache_write_input_tokens
        }),
        details: usages
            .iter()
            .flat_map(|usage| usage.details.iter().cloned())
            .collect(),
        pricing_context: bcode_model::ModelPricingContext::default(),
        reasoning_tokens: aggregate_complete_bucket(&usages, |usage| usage.reasoning_tokens),
    })
}

fn aggregate_complete_bucket(
    usages: &[&TokenUsage],
    bucket: impl Fn(&TokenUsage) -> Option<u32>,
) -> Option<u32> {
    usages.iter().try_fold(0_u32, |total, usage| {
        Some(total.saturating_add(bucket(usage)?))
    })
}

fn initial_loop_messages(request: &AgentTurnRequest) -> Vec<ModelMessage> {
    let mut messages = request.messages.clone();
    if request.append_prompt {
        messages.push(ModelMessage {
            role: MessageRole::User,
            content: vec![ContentBlock::Text {
                text: request.prompt.clone(),
            }],
        });
    }
    messages
}

#[derive(Debug)]
struct ToolBatchRepeatGuard {
    limit: u32,
    repeats: u32,
    previous: Option<Vec<(String, serde_json::Value)>>,
}

impl ToolBatchRepeatGuard {
    const fn new(limit: u32) -> Self {
        Self {
            limit,
            repeats: 0,
            previous: None,
        }
    }

    fn observe(&mut self, calls: &[ToolCall]) -> Result<()> {
        let semantic_batch = calls
            .iter()
            .map(|call| (call.name.clone(), call.arguments.clone()))
            .collect::<Vec<_>>();
        if self.previous.as_ref() == Some(&semantic_batch) {
            self.repeats = self.repeats.saturating_add(1);
        } else {
            self.repeats = 1;
            self.previous = Some(semantic_batch);
        }
        if self.repeats > self.limit {
            return Err(RuntimeError::RepeatedToolCallBatch {
                repeats: self.repeats,
                limit: self.limit,
            });
        }
        Ok(())
    }
}

fn validate_provider_tool_calls(calls: &[ToolCall]) -> Result<()> {
    let mut ids = BTreeSet::new();
    for (index, call) in calls.iter().enumerate() {
        if call.id.trim().is_empty() {
            return Err(RuntimeError::MalformedProviderToolCall {
                index,
                message: "tool-call id is empty".to_string(),
            });
        }
        if call.name.trim().is_empty() {
            return Err(RuntimeError::MalformedProviderToolCall {
                index,
                message: "tool name is empty".to_string(),
            });
        }
        if !ids.insert(call.id.as_str()) {
            return Err(RuntimeError::MalformedProviderToolCall {
                index,
                message: format!("duplicate tool-call id {}", call.id),
            });
        }
    }
    Ok(())
}

fn append_provider_tool_calls(
    messages: &mut Vec<ModelMessage>,
    response: &AgentTurnResponse,
    calls: &[ToolCall],
) {
    let mut content = Vec::with_capacity(calls.len() + usize::from(!response.text.is_empty()));
    if !response.text.is_empty() {
        content.push(ContentBlock::Text {
            text: response.text.clone(),
        });
    }
    content.extend(
        calls
            .iter()
            .cloned()
            .map(|call| ContentBlock::ToolCall { call }),
    );
    messages.push(ModelMessage {
        role: MessageRole::Assistant,
        content,
    });
}

/// Append what the model sees of a batch, and return the failure that ends the turn, if any.
fn append_tool_batch_results<O>(
    messages: &mut Vec<ModelMessage>,
    all_events: &mut Vec<AgentRuntimeEvent>,
    calls: &[ToolCall],
    batch: ToolBatchExecutionOutput,
    scope: &TurnScope,
    observer: &O,
    result_policy: &ToolResultPolicy,
) -> Result<Option<RuntimeError>>
where
    O: ToolRoundObserver + ?Sized,
{
    if batch.results.len() != calls.len()
        || (0..calls.len())
            .any(|index| batch.settlement_at(index) == ToolCallSettlement::Unresolved)
    {
        return Err(RuntimeError::ToolEffectsUnresolved);
    }
    let mut ends_turn = None;
    for (call, result) in calls.iter().zip(batch.results) {
        let model_result = match result {
            Ok(output) => {
                observer.after_tool_call(call, &output)?;
                if let Some(event) = output
                    .events
                    .iter()
                    .find(|event| matches!(event, AgentRuntimeEvent::ToolResult(_)))
                    .cloned()
                {
                    all_events.push(event);
                }
                output.model_result
            }
            Err(error) => {
                let mut result = ToolResult {
                    call_id: call.id.clone(),
                    output: error.to_string(),
                    is_error: true,
                    content: Vec::new(),
                };
                let mut transform = ToolResultTransform::default();
                transform_model_text(&mut result.output, result_policy, &mut transform);
                let event = AgentRuntimeEvent::ToolResult(result.clone());
                if !scope.emit(ScopedTurnEvent::Runtime(event.clone())) {
                    return Err(RuntimeError::Cancelled);
                }
                all_events.push(event);
                if ends_turn.is_none() && observer.failure_ends_turn(call, &error) {
                    ends_turn = Some(error);
                }
                result
            }
        };
        messages.push(ModelMessage {
            role: MessageRole::Tool,
            content: vec![ContentBlock::ToolResult {
                result: model_result,
            }],
        });
    }
    Ok(ends_turn)
}

const TOOL_HOST_CONTEXT_MAX_ENTRIES: usize = 32;
const TOOL_HOST_CONTEXT_SCHEMA_MAX_BYTES: usize = 128;
const TOOL_HOST_CONTEXT_PAYLOAD_MAX_BYTES: usize = 64 * 1024;
const TOOL_HOST_CONTEXT_TOTAL_MAX_BYTES: usize = 256 * 1024;

fn validate_tool_host_context(host_context: &[bcode_tool::ToolHostContextEntry]) -> Result<()> {
    if host_context.len() > TOOL_HOST_CONTEXT_MAX_ENTRIES {
        return Err(RuntimeError::InvalidToolHostContext(format!(
            "received {} entries; maximum is {TOOL_HOST_CONTEXT_MAX_ENTRIES}",
            host_context.len()
        )));
    }

    let mut identities = BTreeSet::new();
    for entry in host_context {
        if entry.schema.is_empty() {
            return Err(RuntimeError::InvalidToolHostContext(
                "schema identifier must not be empty".to_string(),
            ));
        }
        if entry.schema.len() > TOOL_HOST_CONTEXT_SCHEMA_MAX_BYTES {
            return Err(RuntimeError::InvalidToolHostContext(format!(
                "schema identifier is {} bytes; maximum is {TOOL_HOST_CONTEXT_SCHEMA_MAX_BYTES}",
                entry.schema.len()
            )));
        }
        if entry.schema_version == 0 {
            return Err(RuntimeError::InvalidToolHostContext(format!(
                "schema {} has version zero",
                entry.schema
            )));
        }
        if !identities.insert((entry.schema.as_str(), entry.schema_version)) {
            return Err(RuntimeError::InvalidToolHostContext(format!(
                "duplicate schema {} version {}",
                entry.schema, entry.schema_version
            )));
        }
        let payload_bytes = serde_json::to_vec(&entry.payload)
            .expect("serializing a serde_json::Value cannot fail")
            .len();
        if payload_bytes > TOOL_HOST_CONTEXT_PAYLOAD_MAX_BYTES {
            return Err(RuntimeError::InvalidToolHostContext(format!(
                "schema {} payload is {payload_bytes} bytes; maximum is {TOOL_HOST_CONTEXT_PAYLOAD_MAX_BYTES}",
                entry.schema
            )));
        }
    }

    let total_bytes = serde_json::to_vec(host_context)
        .expect("serializing tool host context cannot fail")
        .len();
    if total_bytes > TOOL_HOST_CONTEXT_TOTAL_MAX_BYTES {
        return Err(RuntimeError::InvalidToolHostContext(format!(
            "serialized context is {total_bytes} bytes; maximum is {TOOL_HOST_CONTEXT_TOTAL_MAX_BYTES}"
        )));
    }
    Ok(())
}

/// The provider tool call with its arguments in the tool's canonical representation.
///
/// Strict provider dialects require every declared property, so an optional argument the model
/// leaves out arrives as `null`. Those `null`s are removed before preparation, permission
/// checks and invocation see the arguments; other values are unchanged. A `null` that the tool
/// schema accepts can be removed too, for example where an optional property has only a
/// `description`; see [`bcode_model_schema::omit_null_optional_properties`].
#[must_use]
pub fn canonical_tool_call(call: &ToolCall, definition: &ToolDefinition) -> ToolCall {
    ToolCall {
        arguments: bcode_model_schema::omit_null_optional_properties(
            &definition.input_schema,
            call.arguments.clone(),
        ),
        ..call.clone()
    }
}

fn tool_invocation_descriptor(call: &ToolCall) -> ToolInvocationDescriptor {
    ToolInvocationDescriptor {
        invocation_id: call.id.clone(),
        tool_name: call.name.clone(),
        arguments: call.arguments.clone(),
    }
}

struct RuntimeToolGroupExecution {
    completions: Vec<(usize, Result<ToolExecutionOutput>)>,
    observed_concurrency: usize,
    queued_cancellations: usize,
    running_cancellations: usize,
}

impl RuntimeToolGroupExecution {
    fn record_settlement(
        self,
        scope: &TurnScope,
        terminal: &mut BTreeMap<usize, Result<ToolExecutionOutput>>,
    ) -> usize {
        if self.queued_cancellations != 0 || self.running_cancellations != 0 {
            record_scheduler_cancellations(
                scope,
                self.queued_cancellations,
                self.running_cancellations,
            );
        }
        terminal.extend(self.completions);
        self.observed_concurrency
    }
}

/// Bounds how long a provider turn may take to end after cancellation or its terminal event.
const PROVIDER_SETTLEMENT_GRACE: Duration = Duration::from_secs(2);

// Bounds cooperative cleanup of active calls; queued calls still fail the scope gate.
const TOOL_SETTLEMENT_GRACE: Duration = Duration::from_secs(3);

fn queued_tool_observations(
    group: &[PreparedRuntimeToolCall],
    scope: &TurnScope,
) -> Vec<(PreparedRuntimeToolCall, Option<ToolQueueObservation>)> {
    // Construct every queued observation before polling any invocation, including
    // work which buffer_unordered may never admit before cancellation.
    let mut observations = group
        .iter()
        .map(|call| {
            (
                call.index,
                ToolQueueObservation {
                    observation: RuntimeObservation::start(
                        tool_capture(scope, &call.call.id),
                        "tool_queue",
                    ),
                    cancellation: scope.control().cancellation(),
                },
            )
        })
        .collect::<BTreeMap<_, _>>();
    group
        .iter()
        .cloned()
        .map(|prepared| {
            let wait = observations.remove(&prepared.index);
            (prepared, wait)
        })
        .collect()
}

async fn execute_runtime_tool_group<I>(
    invoker: &I,
    group: &[PreparedRuntimeToolCall],
    concurrency: usize,
    scope: &TurnScope,
    result_policy: &ToolResultPolicy,
    settlement: &[AtomicUsize],
) -> RuntimeToolGroupExecution
where
    I: ToolInvoker + ?Sized,
{
    let observation = Arc::new(BatchConcurrencyObservation::default());
    let mut remaining = group.iter().map(|call| call.index).collect::<BTreeSet<_>>();
    let mut completions = Vec::with_capacity(group.len());
    let queued = queued_tool_observations(group, scope);
    let mut executions = Box::pin(
        stream::iter(queued.into_iter().map(|(prepared, mut wait)| {
            let observation = Arc::clone(&observation);
            async move {
                if let Some(wait) = &mut wait {
                    wait.observation.finish(if scope.accepts_work() {
                        "admitted"
                    } else {
                        "cancelled_before_start"
                    });
                }
                let tool_span = tracing::info_span!(
                    target: "bcode::sdk",
                    "bcode.tool_call",
                    turn_id = %scope.turn_id(),
                    tool_call_id = %prepared.call.id,
                    tool_name = %prepared.call.name,
                );
                async move {
                    let _active = observation.enter();
                    let index = prepared.index;
                    let result = invoke_prepared_tool(
                        invoker,
                        prepared,
                        scope,
                        result_policy,
                        &settlement[index],
                    )
                    .await;
                    (index, result)
                }
                .instrument(tool_span)
                .await
            }
        }))
        .buffer_unordered(concurrency),
    );
    let cancellation = scope.control().cancellation();
    let (queued_cancellations, running_cancellations) = loop {
        switchy::unsync::select! {
            biased;
            () = cancellation.cancelled() => {
                for call in group.iter().filter(|call| remaining.contains(&call.index)) {
                    if let Some(capture) = tool_capture(scope, &call.call.id) {
                        capture.emit("runtime", "tool_cancellation_observed", serde_json::json!({
                            "settlement": settlement[call.index].load(Ordering::Acquire),
                            "outcome": "unknown_until_settled",
                        }), false);
                    }
                }
                let running = observation.active();
                let queued = remaining.len().saturating_sub(running);
                let drain = async {
                    while let Some((index, result)) = executions.next().await {
                        remaining.remove(&index);
                        completions.push((index, result));
                    }
                };
                switchy::unsync::select! {
                    () = drain => {},
                    () = sleep(TOOL_SETTLEMENT_GRACE) => {},
                }
                completions.extend(
                    remaining
                        .iter()
                        .copied()
                        .map(|index| (index, Err(RuntimeError::Cancelled))),
                );
                break (queued, running);
            }
            completion = executions.next() => {
                let Some((index, result)) = completion else {
                    break (0, 0);
                };
                remaining.remove(&index);
                completions.push((index, result));
                if remaining.is_empty() {
                    break (0, 0);
                }
            }
        }
    };
    drop(executions);
    RuntimeToolGroupExecution {
        completions,
        observed_concurrency: observation.peak(),
        queued_cancellations,
        running_cancellations,
    }
}

#[derive(Default)]
struct BatchConcurrencyObservation {
    active: AtomicUsize,
    peak: AtomicUsize,
}

impl BatchConcurrencyObservation {
    fn enter(&self) -> BatchConcurrencyGuard<'_> {
        let active = self.active.fetch_add(1, Ordering::AcqRel).saturating_add(1);
        self.peak.fetch_max(active, Ordering::AcqRel);
        BatchConcurrencyGuard { observation: self }
    }

    fn peak(&self) -> usize {
        self.peak.load(Ordering::Acquire)
    }

    fn active(&self) -> usize {
        self.active.load(Ordering::Acquire)
    }
}

struct BatchConcurrencyGuard<'a> {
    observation: &'a BatchConcurrencyObservation,
}

impl Drop for BatchConcurrencyGuard<'_> {
    fn drop(&mut self) {
        self.observation.active.fetch_sub(1, Ordering::AcqRel);
    }
}

fn batch_concurrency(options: ToolExecutionOptions, batch_len: usize) -> usize {
    options
        .max_concurrency
        .map_or_else(|| batch_len.max(1), NonZeroUsize::get)
}

fn provider_batch_execution_groups(
    prepared: Vec<PreparedRuntimeToolCall>,
    parallel: bool,
) -> Vec<Vec<PreparedRuntimeToolCall>> {
    if parallel && !prepared.is_empty() {
        vec![prepared]
    } else {
        prepared.into_iter().map(|call| vec![call]).collect()
    }
}

struct InvocationLifecycleGuard {
    observation: RuntimeObservation,
    scope: InvocationScope,
    terminal: bool,
}

impl InvocationLifecycleGuard {
    fn start(scope: InvocationScope) -> Self {
        let capture = scope.turn().capture_context().map(|capture| {
            let mut correlation = capture.correlation().clone();
            correlation.tool_call_id = Some(scope.invocation_id().to_owned());
            capture.with_correlation(correlation)
        });
        let observation = RuntimeObservation::start(capture, "tool_invocation");
        let event = ToolInvocationLifecycleEvent {
            invocation_id: scope.invocation_id().to_string(),
            sequence: 0,
            stage: bcode_tool::ToolInvocationLifecycleStage::Started,
            message: None,
            metadata: serde_json::Value::Null,
        };
        let _ = scope
            .turn()
            .emit(ScopedTurnEvent::InvocationLifecycle(event));
        Self {
            observation,
            scope,
            terminal: false,
        }
    }

    fn finish(&mut self, stage: bcode_tool::ToolInvocationLifecycleStage) -> bool {
        debug_assert!(matches!(
            stage,
            bcode_tool::ToolInvocationLifecycleStage::Completed
                | bcode_tool::ToolInvocationLifecycleStage::Failed
        ));
        self.observation.finish(match stage {
            bcode_tool::ToolInvocationLifecycleStage::Completed => "completed",
            _ => "failed",
        });
        self.terminal = true;
        self.scope
            .emit_invocation_terminal(ToolInvocationLifecycleEvent {
                invocation_id: self.scope.invocation_id().to_string(),
                sequence: u64::MAX,
                stage,
                message: None,
                metadata: serde_json::Value::Null,
            })
    }

    fn cancel(&mut self) -> bool {
        self.cancel_with_message(
            "Tool cancelled; execution outcome is unknown. Side effects may have occurred."
                .to_owned(),
        )
    }

    fn cancel_with_message(&mut self, message: String) -> bool {
        self.observation.finish("cancelled_outcome_unknown");
        self.terminal = true;
        self.scope
            .emit_cancellation_lifecycle(ToolInvocationLifecycleEvent {
                invocation_id: self.scope.invocation_id().to_string(),
                sequence: u64::MAX,
                stage: bcode_tool::ToolInvocationLifecycleStage::Cancelled,
                message: Some(message),
                metadata: serde_json::Value::Null,
            })
    }
}

impl Drop for InvocationLifecycleGuard {
    fn drop(&mut self) {
        if self.terminal {
            return;
        }
        // Dropping a future is not evidence that the invocation failed or was cancelled.
        self.observation.finish("unfinished");
        if self.scope.accepts_work() {
            let _ = self.finish(bcode_tool::ToolInvocationLifecycleStage::Failed);
        } else {
            let _ = self.cancel();
        }
    }
}

async fn invoke_prepared_tool<I>(
    invoker: &I,
    prepared: PreparedRuntimeToolCall,
    scope: &TurnScope,
    result_policy: &ToolResultPolicy,
    settlement: &AtomicUsize,
) -> Result<ToolExecutionOutput>
where
    I: ToolInvoker + ?Sized,
{
    let _invocation_duration = RuntimePhaseDuration::start("invocation", None);
    if !scope.control().accepts_normal_output() {
        return Err(RuntimeError::Cancelled);
    }
    let invocation_scope = InvocationScope::new(scope.clone(), prepared.call.id.clone());
    if let Some(handle) = invoker.cancellation_handle(&prepared.tool, &prepared.invocation)
        && !invocation_scope.register_cancellation(handle)
    {
        return Err(RuntimeError::Cancelled);
    }
    if !invocation_scope.accepts_work() {
        let _ = invocation_scope.unregister_cancellation();
        return Err(RuntimeError::Cancelled);
    }
    let mut lifecycle = InvocationLifecycleGuard::start(invocation_scope.clone());
    settlement.store(1, Ordering::Release);
    let invocation = in_capture_scope(
        lifecycle.observation.capture.clone(),
        invoker.invoke_tool(&prepared.tool, &prepared.invocation, &invocation_scope),
    )
    .await
    .map_err(|error| RuntimeError::ToolExecution {
        tool_name: prepared.call.name.clone(),
        message: error.to_string(),
    });
    if !invocation_scope.settlement_unresolved() {
        settlement.store(2, Ordering::Release);
    }
    let _ = invocation_scope.unregister_cancellation();
    let invocation = match invocation {
        Ok(invocation) => invocation,
        Err(error) => {
            if !invocation_scope.accepts_work() {
                let _ = lifecycle.cancel();
                return Err(RuntimeError::Cancelled);
            }
            tracing::info!(
                target: "bcode::sdk",
                event = "bcode.error",
                error_origin = "tool",
                tool_name = %prepared.call.name,
                tool_error = true,
            );
            if invocation_scope.accepts_work() {
                let _ = lifecycle.finish(bcode_tool::ToolInvocationLifecycleStage::Failed);
            } else {
                let _ = lifecycle.cancel();
            }
            return Err(error);
        }
    };
    let mut output = tool_execution_output(&prepared.call, invocation);
    apply_tool_result_policy(&mut output, result_policy);
    observe_tool_result(&lifecycle, &invocation_scope, &output);
    if !scope.control().accepts_normal_output() {
        let _ = lifecycle.cancel_with_message(format!(
            "Tool cancelled; final invocation report: {}",
            output.model_result.output
        ));
        return Err(RuntimeError::Cancelled);
    }
    for event in &output.events {
        if matches!(event, AgentRuntimeEvent::ToolCallFinished(_)) {
            continue;
        }
        if !scope.emit(ScopedTurnEvent::Runtime(event.clone())) {
            if invocation_scope.accepts_work() {
                let _ = lifecycle.finish(bcode_tool::ToolInvocationLifecycleStage::Failed);
            } else {
                let _ = lifecycle.cancel_with_message(format!(
                    "Tool cancelled; final invocation report: {}",
                    output.model_result.output
                ));
            }
            return Err(RuntimeError::Cancelled);
        }
    }
    let stage = if output.invocation.is_error {
        tracing::info!(
            target: "bcode::sdk",
            event = "bcode.error",
            error_origin = "tool",
            tool_name = %prepared.call.name,
            tool_error = true,
        );
        bcode_tool::ToolInvocationLifecycleStage::Failed
    } else {
        bcode_tool::ToolInvocationLifecycleStage::Completed
    };
    let _ = lifecycle.finish(stage);
    Ok(output)
}

fn observe_tool_result(
    lifecycle: &InvocationLifecycleGuard,
    invocation_scope: &InvocationScope,
    output: &ToolExecutionOutput,
) {
    if let Some(capture) = &lifecycle.observation.capture {
        capture.emit(
            "runtime",
            "tool_result",
            serde_json::json!({
                "is_error": output.invocation.is_error,
                "output_bytes": output.model_result.output.len(),
                "content_items": output.model_result.content.len(),
                "settlement_unresolved": invocation_scope.settlement_unresolved(),
            }),
            false,
        );
        capture_tool_result_text(capture, &output.model_result.output);
    }
}

// This is the sole owner of policy-transformed result-text capture. Provider
// observations capture request construction, not another copy of this tool body.
fn capture_tool_result_text(capture: &bcode_xray::CaptureContext, text: &str) {
    if !capture.deep_capture_active() {
        return;
    }
    match capture.capture_payload("text/plain; charset=utf-8", text.as_bytes()) {
        Ok(Some(payload)) => capture.emit(
            "runtime",
            "tool_result_text",
            serde_json::json!({
                "payload": payload, "stage": "after_result_policy",
                "scope": "model_result_text_only",
            }),
            true,
        ),
        result => {
            let reason = match result {
                Ok(None) | Err(bcode_xray::XrayError::CaptureInactive) => "capture_inactive",
                Err(bcode_xray::XrayError::PayloadTooLarge) => "payload_limit",
                Err(bcode_xray::XrayError::Busy) => "producer_busy",
                Err(bcode_xray::XrayError::PayloadCaptureUnsupported) => {
                    "payload_capture_unsupported"
                }
                Err(_) => "capture_unavailable",
                Ok(Some(_)) => unreachable!(),
            };
            capture.emit(
                "runtime",
                "payload_omitted",
                serde_json::json!({
                    "kind": "tool_result_text", "reason": reason,
                    "byte_len": text.len(), "stage": "after_result_policy",
                }),
                false,
            );
        }
    }
}

fn apply_tool_result_policy(output: &mut ToolExecutionOutput, policy: &ToolResultPolicy) {
    let mut transform = ToolResultTransform::default();
    transform_model_text(&mut output.model_result.output, policy, &mut transform);
    if output.model_result.content.len() > policy.max_content_items.get() {
        transform.omitted_content_items = output
            .model_result
            .content
            .len()
            .saturating_sub(policy.max_content_items.get());
        output
            .model_result
            .content
            .truncate(policy.max_content_items.get());
    }
    output
        .model_result
        .content
        .retain_mut(|content| match content {
            bcode_model::ToolResultContent::Text { text } => {
                transform_model_text(text, policy, &mut transform);
                true
            }
            bcode_model::ToolResultContent::Image { image } => {
                let mime_redactions = redact_model_text(&mut image.mime_type, policy);
                let binary_redactions = policy
                    .redacted_values
                    .iter()
                    .map(|sensitive| image.data_base64.matches(sensitive).count())
                    .sum::<usize>();
                transform.redaction_count = transform
                    .redaction_count
                    .saturating_add(mime_redactions)
                    .saturating_add(binary_redactions);
                transform_optional_model_text(
                    &mut image.metadata.source_path,
                    policy,
                    &mut transform,
                );
                let decoded_bytes = estimated_base64_decoded_bytes(&image.data_base64).max(
                    image
                        .metadata
                        .byte_len
                        .and_then(|bytes| usize::try_from(bytes).ok())
                        .unwrap_or_default(),
                );
                if decoded_bytes > policy.max_binary_bytes.get()
                    || binary_redactions != 0
                    || mime_redactions != 0
                    || image.mime_type.len() > policy.max_text_bytes.get()
                {
                    transform.omitted_binary_fields =
                        transform.omitted_binary_fields.saturating_add(1);
                    false
                } else {
                    true
                }
            }
            bcode_model::ToolResultContent::ImageRef { image } => {
                let path_redactions = redact_model_text(&mut image.path, policy);
                let mime_redactions = redact_model_text(&mut image.mime_type, policy);
                let source_redactions = image
                    .metadata
                    .source_path
                    .as_mut()
                    .map_or(0, |path| redact_model_text(path, policy));
                transform.redaction_count = transform
                    .redaction_count
                    .saturating_add(path_redactions)
                    .saturating_add(mime_redactions)
                    .saturating_add(source_redactions);
                let invalid_reference = path_redactions != 0
                    || mime_redactions != 0
                    || source_redactions != 0
                    || image.path.len() > policy.max_text_bytes.get()
                    || image.mime_type.len() > policy.max_text_bytes.get()
                    || image
                        .metadata
                        .source_path
                        .as_ref()
                        .is_some_and(|path| path.len() > policy.max_text_bytes.get());
                if invalid_reference {
                    transform.omitted_reference_fields =
                        transform.omitted_reference_fields.saturating_add(1);
                    false
                } else {
                    true
                }
            }
        });
    output.model_transform = transform;
    for event in &mut output.events {
        if let AgentRuntimeEvent::ToolResult(result) = event {
            result.clone_from(&output.model_result);
        }
    }
}

fn transform_optional_model_text(
    text: &mut Option<String>,
    policy: &ToolResultPolicy,
    transform: &mut ToolResultTransform,
) {
    if let Some(text) = text {
        transform_model_text(text, policy, transform);
    }
}

fn redact_model_text(text: &mut String, policy: &ToolResultPolicy) -> usize {
    let mut redaction_count = 0_usize;
    for sensitive in &policy.redacted_values {
        let count = text.matches(sensitive).count();
        if count != 0 {
            *text = text.replace(sensitive, "[REDACTED]");
            redaction_count = redaction_count.saturating_add(count);
        }
    }
    redaction_count
}

fn transform_model_text(
    text: &mut String,
    policy: &ToolResultPolicy,
    transform: &mut ToolResultTransform,
) {
    transform.redaction_count = transform
        .redaction_count
        .saturating_add(redact_model_text(text, policy));
    let max_bytes = policy.max_text_bytes.get();
    if text.len() > max_bytes {
        let mut boundary = max_bytes;
        while !text.is_char_boundary(boundary) {
            boundary -= 1;
        }
        text.truncate(boundary);
        transform.truncated_text_fields = transform.truncated_text_fields.saturating_add(1);
    }
}

fn estimated_base64_decoded_bytes(encoded: &str) -> usize {
    let padding = encoded
        .as_bytes()
        .iter()
        .rev()
        .take_while(|byte| **byte == b'=')
        .count()
        .min(2);
    (encoded.len().saturating_mul(3) / 4).saturating_sub(padding)
}

fn tool_execution_output(
    call: &ToolCall,
    invocation: ToolInvocationResponse,
) -> ToolExecutionOutput {
    let model_result = ToolResult {
        call_id: call.id.clone(),
        output: invocation.output.clone(),
        is_error: invocation.is_error,
        content: invocation
            .content
            .iter()
            .cloned()
            .map(model_tool_result_content)
            .collect(),
    };
    ToolExecutionOutput {
        model_result: model_result.clone(),
        invocation,
        model_transform: ToolResultTransform::default(),
        events: vec![
            AgentRuntimeEvent::ToolCallFinished(call.clone()),
            AgentRuntimeEvent::ToolResult(model_result),
        ],
    }
}

fn ordered_batch_output(
    len: usize,
    mut results: BTreeMap<usize, Result<ToolExecutionOutput>>,
    settlement: &[AtomicUsize],
) -> ToolBatchExecutionOutput {
    let proof = (0..len)
        .map(|index| {
            if !results.contains_key(&index) {
                return ToolCallSettlement::Unresolved;
            }
            match settlement
                .get(index)
                .map(|state| state.load(Ordering::Acquire))
            {
                Some(0) => ToolCallSettlement::NeverDispatched,
                Some(2) => ToolCallSettlement::Settled,
                _ => ToolCallSettlement::Unresolved,
            }
        })
        .collect();
    ToolBatchExecutionOutput {
        results: (0..len)
            .map(|index| {
                results
                    .remove(&index)
                    .unwrap_or(Err(RuntimeError::Cancelled))
            })
            .collect(),
        settlement: proof,
    }
}

const fn empty_batch_output() -> ToolBatchExecutionOutput {
    ToolBatchExecutionOutput {
        results: Vec::new(),
        settlement: Vec::new(),
    }
}

fn cancelled_batch_output(len: usize) -> ToolBatchExecutionOutput {
    ToolBatchExecutionOutput {
        results: (0..len).map(|_| Err(RuntimeError::Cancelled)).collect(),
        settlement: vec![ToolCallSettlement::NeverDispatched; len],
    }
}

fn model_tool_result_content(
    content: InvocationToolResultContent,
) -> bcode_model::ToolResultContent {
    match content {
        InvocationToolResultContent::Text { text } => bcode_model::ToolResultContent::Text { text },
        InvocationToolResultContent::Image { image } => bcode_model::ToolResultContent::Image {
            image: bcode_model::ImageContent {
                mime_type: image.mime_type,
                data_base64: image.data_base64,
                metadata: model_image_metadata(image.metadata),
            },
        },
        InvocationToolResultContent::ImageRef { image } => {
            bcode_model::ToolResultContent::ImageRef {
                image: bcode_model::ImageRefContent {
                    path: image.path,
                    mime_type: image.mime_type,
                    artifact_id: image.artifact_id,
                    reference_key: image.reference_key,
                    metadata: model_image_metadata(image.metadata),
                },
            }
        }
    }
}

fn model_image_metadata(metadata: bcode_tool::ImageMetadata) -> bcode_model::ImageMetadata {
    bcode_model::ImageMetadata {
        width: metadata.width,
        height: metadata.height,
        byte_len: metadata.byte_len,
        source_path: metadata.source_path,
    }
}

fn model_turn_request(
    request: &AgentTurnRequest,
    identity_source: Option<&dyn ProviderRequestIdentitySource>,
) -> Result<ModelTurnRequest> {
    let identity = if let Some(source) = identity_source {
        source.next_identity()?
    } else {
        let session_id = SessionId::new();
        ProviderRequestIdentity {
            session_id,
            turn_id: format!("sdk-turn-{session_id}"),
        }
    };
    let mut messages = request.messages.clone();
    if request.append_prompt {
        messages.push(ModelMessage {
            role: MessageRole::User,
            content: vec![ContentBlock::Text {
                text: request.prompt.clone(),
            }],
        });
    }
    Ok(ModelTurnRequest {
        context_lineage: None,
        session_id: identity.session_id.into(),
        turn_id: identity.turn_id,
        model_id: request.model_id.clone(),
        provider_context: request.provider_context.clone(),
        system_prompt: request.system_prompt.clone(),
        messages,
        tools: request
            .tools
            .iter()
            .cloned()
            .map(model_tool_definition)
            .collect(),
        tool_call_policy: request.tool_call_policy.clone(),
        tool_schema_mode: None,
        parameters: request.parameters.clone(),
        structured_output: request.structured_output.clone(),
        context_management: bcode_model::ContextManagementRequest::default(),
        prompt_cache: bcode_model::PromptCacheHints::default(),
        conversation_reuse: bcode_model::ConversationReuseHints::default(),
        metadata: request.metadata.clone(),
    })
}

fn model_tool_definition(definition: ToolDefinition) -> bcode_model::ToolDefinition {
    bcode_model::ToolDefinition {
        name: definition.name,
        description: definition.description,
        input_schema: definition.input_schema,
    }
}

fn normalize_provider_event(
    event: ProviderTurnEvent,
    text_buffer: &mut String,
    usage_buffer: &mut Option<TokenUsage>,
) -> Result<EventDisposition> {
    match event {
        ProviderTurnEvent::ModelAvailability { .. } => Ok(EventDisposition::PrivateMetadata),
        ProviderTurnEvent::TurnStarted => {
            Ok(EventDisposition::Continue(AgentRuntimeEvent::TurnStarted))
        }
        ProviderTurnEvent::Output { position, event } => {
            if let bcode_model::ProviderOutputEvent::TextDelta { text } = &event {
                text_buffer.push_str(text);
            }
            Ok(EventDisposition::Continue(AgentRuntimeEvent::Output {
                position: bcode_session_models::TurnOutputPosition::new(position),
                event,
            }))
        }
        ProviderTurnEvent::TextDelta { text } => {
            text_buffer.push_str(&text);
            Ok(EventDisposition::Continue(AgentRuntimeEvent::TextDelta(
                text,
            )))
        }
        ProviderTurnEvent::ReasoningDelta { text } => Ok(EventDisposition::Continue(
            AgentRuntimeEvent::ReasoningDelta(text),
        )),
        ProviderTurnEvent::ReasoningActivity { event } => Ok(EventDisposition::Continue(
            AgentRuntimeEvent::ReasoningActivity(event),
        )),
        ProviderTurnEvent::ToolCallStarted { call_id, name } => Ok(EventDisposition::Continue(
            AgentRuntimeEvent::ToolCallStarted { call_id, name },
        )),
        ProviderTurnEvent::ToolCallDelta { call_id, delta } => Ok(EventDisposition::Continue(
            AgentRuntimeEvent::ToolCallDelta { call_id, delta },
        )),
        ProviderTurnEvent::ToolCallFinished { call } => Ok(EventDisposition::Continue(
            AgentRuntimeEvent::ToolCallFinished(call),
        )),
        ProviderTurnEvent::AttemptTiming { .. } | ProviderTurnEvent::OriginalUsage { .. } => {
            Ok(EventDisposition::PrivateMetadata)
        }
        ProviderTurnEvent::Usage { usage } => {
            *usage_buffer = Some(usage.clone());
            Ok(EventDisposition::Continue(AgentRuntimeEvent::Usage(usage)))
        }
        ProviderTurnEvent::ExactRequestInputTokens { tokens } => Ok(EventDisposition::Continue(
            AgentRuntimeEvent::ExactRequestInputTokens(tokens),
        )),
        ProviderTurnEvent::RequestProjection { projection } => Ok(EventDisposition::Continue(
            AgentRuntimeEvent::RequestProjection(projection),
        )),
        ProviderTurnEvent::ContextCompacted { .. } => Ok(EventDisposition::Continue(
            AgentRuntimeEvent::ContextCompacted,
        )),
        ProviderTurnEvent::ProviderMetadata {
            metadata: bcode_model::ProviderMetadata { key, value },
        } => {
            if key == "provider_state" {
                Ok(EventDisposition::PrivateMetadata)
            } else {
                Ok(EventDisposition::Continue(
                    AgentRuntimeEvent::ProviderMetadata { key, value },
                ))
            }
        }
        ProviderTurnEvent::RetryScheduled {
            message,
            retry_at_unix,
        } => Ok(EventDisposition::Continue(
            AgentRuntimeEvent::RetryScheduled {
                message,
                retry_at_unix,
            },
        )),
        ProviderTurnEvent::Warning { message } => Ok(EventDisposition::Continue(
            AgentRuntimeEvent::Warning(message),
        )),
        ProviderTurnEvent::Error { error } => Err(RuntimeError::Provider {
            code: error.code.clone(),
            message: error.message.clone(),
            error: Box::new(error),
        }),
        ProviderTurnEvent::TurnFinished { stop_reason } => {
            Ok(EventDisposition::Finished { stop_reason })
        }
        ProviderTurnEvent::Cancelled => {
            Ok(EventDisposition::Cancelled(AgentRuntimeEvent::Cancelled))
        }
    }
}

#[cfg(test)]
mod xray_observation_tests {
    use super::*;
    use bcode_xray::{XRAY_SCHEMA_VERSION, XrayCorrelation, XrayHub, XrayObserveRequest};

    #[tokio::test]
    async fn queued_tool_cancellation_keeps_call_identity_and_explicit_outcome() {
        let hub = XrayHub::default();
        let mut observation = hub
            .observe(XrayObserveRequest {
                schema_version: XRAY_SCHEMA_VERSION,
                session_id: "origin".into(),
                deep_capture: false,
            })
            .expect("observe");
        let context = hub.context(XrayCorrelation {
            session_id: "origin".into(),
            ..Default::default()
        });
        let scope = context
            .scope(async { TurnScope::without_events("turn", TurnGeneration::new(1)) })
            .await;
        let cancellation = scope.control().cancellation();
        let queued = ToolQueueObservation {
            observation: RuntimeObservation::start(
                tool_capture(&scope, "queued-call"),
                "tool_queue",
            ),
            cancellation: cancellation.clone(),
        };
        cancellation.cancel();
        drop(queued);
        let _ = observation.recv().await.expect("ready");
        let _ = observation.recv().await.expect("queued");
        let terminal = observation.recv().await.expect("cancelled");
        assert_eq!(
            terminal.event.correlation.tool_call_id.as_deref(),
            Some("queued-call")
        );
        assert_eq!(terminal.event.correlation.turn_id.as_deref(), Some("turn"));
        assert_eq!(terminal.event.data["outcome"], "cancelled_before_start");
    }

    #[tokio::test]
    async fn large_tool_text_is_referenced_once_and_shallow_observers_get_no_body() {
        let hub = XrayHub::default();
        let mut deep = hub
            .observe(XrayObserveRequest {
                schema_version: XRAY_SCHEMA_VERSION,
                session_id: "origin".into(),
                deep_capture: true,
            })
            .expect("deep");
        let mut shallow = hub
            .observe(XrayObserveRequest {
                schema_version: XRAY_SCHEMA_VERSION,
                session_id: "origin".into(),
                deep_capture: false,
            })
            .expect("shallow");
        let capture = hub.context(XrayCorrelation {
            session_id: "origin".into(),
            tool_call_id: Some("call".into()),
            ..Default::default()
        });
        let text = "large-result".repeat(4096);
        capture_tool_result_text(&capture, &text);
        let _ = deep.recv().await.expect("ready");
        let envelope = deep.recv().await.expect("reference");
        assert_eq!(envelope.event.name, "tool_result_text");
        assert_eq!(
            envelope.event.correlation.tool_call_id.as_deref(),
            Some("call")
        );
        assert!(envelope.event.sensitive);
        assert!(envelope.event.data.get("text").is_none());
        let payload: bcode_xray::XrayPayloadRef =
            serde_json::from_value(envelope.event.data["payload"].clone()).expect("payload ref");
        let bytes = hub
            .read_payload(&bcode_xray::XrayReadPayloadRequest {
                schema_version: XRAY_SCHEMA_VERSION,
                observation_id: deep.id().to_owned(),
                session_id: "origin".into(),
                payload_id: payload.payload_id,
                offset: 0,
                length: u32::try_from(text.len()).expect("length"),
            })
            .expect("retained bytes");
        assert_eq!(bytes.bytes, text.as_bytes());
        shallow.finalize().expect("cutoff");
        while let Some(event) = shallow.recv().await {
            assert_ne!(event.event.name, "tool_result_text");
        }
    }

    #[tokio::test]
    async fn payload_limit_reports_omission_without_inline_fallback() {
        let hub = XrayHub::new(bcode_xray::XrayConfig {
            max_payload_bytes: 16,
            ..Default::default()
        });
        let mut observation = hub
            .observe(XrayObserveRequest {
                schema_version: XRAY_SCHEMA_VERSION,
                session_id: "origin".into(),
                deep_capture: true,
            })
            .expect("observe");
        let capture = hub.context(XrayCorrelation {
            session_id: "origin".into(),
            ..Default::default()
        });
        capture_tool_result_text(&capture, "sensitive-result-too-large");
        let _ = observation.recv().await.expect("ready");
        let omission = observation.recv().await.expect("omission");
        assert_eq!(omission.event.name, "payload_omitted");
        assert!(omission.event.data.get("text").is_none());
    }

    #[tokio::test]
    async fn explicit_origin_survives_spawn_and_cleanup_without_inheriting_another_turn() {
        let hub = XrayHub::default();
        let mut observation = hub
            .observe(XrayObserveRequest {
                schema_version: XRAY_SCHEMA_VERSION,
                session_id: "origin".into(),
                deep_capture: false,
            })
            .expect("observe");
        let capture = hub.context(XrayCorrelation {
            session_id: "origin".into(),
            turn_id: Some("turn-a".into()),
            ..Default::default()
        });
        let operation = RuntimeObservation::start(Some(capture.clone()), "test_wait");
        let foreign = hub.context(XrayCorrelation {
            session_id: "foreign".into(),
            ..Default::default()
        });
        foreign
            .scope(async move {
                tokio::spawn(in_capture_scope(Some(capture), async move {
                    assert_eq!(
                        bcode_xray::CaptureContext::current()
                            .expect("explicit scope")
                            .correlation()
                            .turn_id
                            .as_deref(),
                        Some("turn-a")
                    );
                    drop(operation);
                }))
                .await
                .expect("join");
            })
            .await;
        assert_eq!(observation.recv().await.expect("ready").event.name, "ready");
        let start = observation.recv().await.expect("start");
        let finish = observation.recv().await.expect("unfinished");
        assert_eq!(start.event.correlation, finish.event.correlation);
        assert_eq!(finish.event.correlation.session_id, "origin");
        assert_eq!(finish.event.data["outcome"], "unfinished");
    }

    #[tokio::test]
    async fn explicit_completion_is_not_overwritten_by_guard_drop() {
        let hub = XrayHub::default();
        let mut observation = hub
            .observe(XrayObserveRequest {
                schema_version: XRAY_SCHEMA_VERSION,
                session_id: "origin".into(),
                deep_capture: false,
            })
            .expect("observe");
        let capture = hub.context(XrayCorrelation {
            session_id: "origin".into(),
            ..Default::default()
        });
        let mut operation = RuntimeObservation::start(Some(capture), "tool_invocation");
        operation.finish("cancelled_outcome_unknown");
        operation.finish("completed");
        drop(operation);
        observation.finalize().expect("cutoff");
        let mut outcomes = Vec::new();
        while let Some(envelope) = observation.recv().await {
            if envelope.event.name == "operation_finished" {
                outcomes.push(envelope.event.data["outcome"].clone());
            }
        }
        assert_eq!(
            outcomes,
            vec![serde_json::json!("cancelled_outcome_unknown")]
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_model::{ProviderTurnEvent, StopReason};
    use bcode_tool::{
        ToolArtifactWriteRequest, ToolArtifactWriteResolution, ToolContributionEvent,
        ToolContributionOperation, ToolContributionPersistence, ToolExchangeRequest,
        ToolExchangeResolution, ToolExchangeResponsePolicy, ToolInvocationInput,
        ToolInvocationInputResolution, ToolInvocationLifecycleEvent, ToolInvocationLifecycleStage,
        ToolInvocationServiceRequest, ToolInvocationServiceResolution,
    };
    use std::collections::VecDeque;
    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::AtomicUsize;

    #[derive(Debug)]
    struct AcceptingEventSink;

    impl TurnEventSink for AcceptingEventSink {
        fn emit(&self, _event: ScopedTurnEvent) -> bool {
            true
        }
    }

    #[test]
    fn aggregate_finished_usage_sums_every_reported_round_without_fabricating_buckets() {
        let events = vec![
            AgentRuntimeEvent::Finished {
                stop_reason: StopReason::ToolCall,
                usage: Some(TokenUsage {
                    input_tokens: Some(10),
                    output_tokens: Some(2),
                    total_tokens: Some(12),
                    cached_input_tokens: Some(3),
                    ..TokenUsage::default()
                }),
                latency_ms: 1,
            },
            AgentRuntimeEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: Some(TokenUsage {
                    input_tokens: Some(20),
                    output_tokens: Some(4),
                    total_tokens: Some(24),
                    reasoning_tokens: Some(1),
                    ..TokenUsage::default()
                }),
                latency_ms: 1,
            },
        ];

        let usage = aggregate_finished_usage(&events).expect("aggregated usage");
        assert_eq!(usage.input_tokens, Some(30));
        assert_eq!(usage.output_tokens, Some(6));
        assert_eq!(usage.total_tokens, Some(36));
        assert_eq!(usage.cached_input_tokens, None);
        assert_eq!(usage.cache_write_input_tokens, None);
        assert_eq!(usage.reasoning_tokens, None);
    }

    #[test]
    fn aggregate_finished_usage_is_none_when_providers_report_no_usage() {
        let events = vec![AgentRuntimeEvent::Finished {
            stop_reason: StopReason::EndTurn,
            usage: None,
            latency_ms: 1,
        }];
        assert_eq!(aggregate_finished_usage(&events), None);
    }

    #[test]
    fn provider_tool_stream_sink_reports_bounded_overflow() {
        let capacity = 1;
        let (sender, _receiver) = mpsc::channel(capacity);
        let terminal = Arc::new(Mutex::new(None));
        let cancellation = CancellationToken::new();
        let sink = LoopStreamEventSink {
            configured: Arc::new(AcceptingEventSink),
            sender,
            terminal: Arc::clone(&terminal),
            cancellation: cancellation.clone(),
            capacity,
        };
        let event = ScopedTurnEvent::Runtime(AgentRuntimeEvent::TurnStarted);

        assert!(sink.emit(event.clone()));
        assert!(!sink.emit(event));
        assert!(cancellation.is_cancelled());
        assert!(matches!(
            take_terminal(&terminal),
            Some(AgentLoopStreamItem::Error(RuntimeError::StreamBufferFull {
                capacity: 1
            }))
        ));
    }

    #[test]
    fn batch_concurrency_observation_tracks_peak_and_releases_active_work() {
        let observation = BatchConcurrencyObservation::default();
        let first = observation.enter();
        let second = observation.enter();
        assert_eq!(observation.active.load(Ordering::Acquire), 2);
        assert_eq!(observation.peak(), 2);
        drop(first);
        assert_eq!(observation.active.load(Ordering::Acquire), 1);
        drop(second);
        assert_eq!(observation.active.load(Ordering::Acquire), 0);
        assert_eq!(observation.peak(), 2);
    }

    struct FakeProvider {
        events: VecDeque<ProviderTurnEvent>,
        finished: bool,
        cancelled: bool,
    }

    impl FakeProvider {
        fn new(events: impl IntoIterator<Item = ProviderTurnEvent>) -> Self {
            Self {
                events: events.into_iter().collect(),
                finished: false,
                cancelled: false,
            }
        }
    }

    #[derive(Debug)]
    struct CancellingIdentitySource {
        cancellation: CancellationToken,
        calls: AtomicUsize,
    }

    impl ProviderRequestIdentitySource for CancellingIdentitySource {
        fn next_identity(&self) -> Result<ProviderRequestIdentity> {
            self.calls.fetch_add(1, Ordering::AcqRel);
            self.cancellation.cancel();
            Ok(ProviderRequestIdentity {
                session_id: "00000000-0000-0000-0000-000000000001".parse().unwrap(),
                turn_id: "cancel-during-admission".into(),
            })
        }
    }

    #[tokio::test]
    async fn cancelled_admission_skips_identity_and_provider_start_callbacks() {
        for precancelled in [false, true] {
            let request = AgentTurnRequest::new("model", "cancel");
            let identities = Arc::new(CancellingIdentitySource {
                cancellation: request.cancellation.clone(),
                calls: AtomicUsize::new(0),
            });
            if precancelled {
                request.cancellation.cancel();
            }
            let runtime =
                AgentRuntime::new().with_provider_request_identity_source(identities.clone());
            let lifecycle = Arc::new(ProviderLifecycle::default());
            let mut provider = LifecycleProvider {
                lifecycle: Arc::clone(&lifecycle),
                outcome: LifecycleOutcome::Pending,
            };
            assert!(matches!(
                runtime.run_text_turn(&mut provider, request).await,
                Err(RuntimeError::Cancelled)
            ));
            assert_eq!(
                identities.calls.load(Ordering::Acquire),
                usize::from(!precancelled)
            );
            assert!(!lifecycle.started.load(Ordering::Acquire));
            assert_eq!(runtime.active_turn_generation(), None);
        }
    }

    #[tokio::test]
    async fn expired_start_budget_does_not_construct_provider_future() {
        let runtime = AgentRuntime::new();
        let scope = runtime.begin_turn_scope(
            "expired",
            Arc::new(RuntimeStreamEventSink::default()),
            InvocationCapabilities::default(),
        );
        let mut request = AgentTurnRequest::new("model", "expired");
        request.timeout = Duration::ZERO;
        let lifecycle = Arc::new(ProviderLifecycle::default());
        let mut provider = LifecycleProvider {
            lifecycle: Arc::clone(&lifecycle),
            outcome: LifecycleOutcome::Pending,
        };
        let result = runtime
            .run_text_turn_in_scope(&mut provider, &request, &scope)
            .await;
        assert!(
            matches!(result, Err(RuntimeError::Timeout { timeout }) if timeout == request.timeout)
        );
        assert!(!lifecycle.started.load(Ordering::Acquire));
        assert!(runtime.complete_turn_scope(&scope));
    }

    #[tokio::test]
    async fn expired_turn_budget_cancels_running_provider() {
        let runtime = AgentRuntime::new();
        let mut request = AgentTurnRequest::new("model", "expires");
        request.timeout = Duration::from_millis(20);
        let lifecycle = Arc::new(ProviderLifecycle::default());
        let mut provider = LifecycleProvider {
            lifecycle: Arc::clone(&lifecycle),
            outcome: LifecycleOutcome::Pending,
        };
        let result = runtime.run_text_turn(&mut provider, request).await;
        assert!(matches!(result, Err(RuntimeError::Timeout { .. })));
        assert_eq!(lifecycle.turn_count.load(Ordering::Acquire), 1);
        assert_eq!(lifecycle.cancel_count.load(Ordering::Acquire), 1);
        assert_eq!(lifecycle.finish_count.load(Ordering::Acquire), 1);
        assert_eq!(runtime.active_turn_generation(), None);
    }

    #[tokio::test]
    async fn provider_start_panics_report_unverified_partial_acquisition() {
        for (panic, expected) in [
            (
                1,
                "provider startup panicked; partial acquisition cleanup is unverified",
            ),
            (2, "provider turn panicked; resource release is unverified"),
        ] {
            let runtime = AgentRuntime::new();
            let lifecycle = Arc::new(ProviderLifecycle::default());
            lifecycle.panic_start.store(panic, Ordering::Release);
            let mut provider = LifecycleProvider {
                lifecycle: Arc::clone(&lifecycle),
                outcome: LifecycleOutcome::Pending,
            };
            let result = runtime
                .run_text_turn(&mut provider, AgentTurnRequest::new("model", "start"))
                .await;
            assert!(
                matches!(result, Err(RuntimeError::ProviderExecutionUnverified(message))
                if message == expected)
            );
            assert_eq!(lifecycle.turn_count.load(Ordering::Acquire), 0);
            assert_eq!(lifecycle.cancel_count.load(Ordering::Acquire), 0);
            assert_eq!(lifecycle.finish_count.load(Ordering::Acquire), 0);
            assert_eq!(runtime.active_turn_generation(), None);
        }
    }

    #[tokio::test]
    async fn provider_finish_panics_do_not_publish_success_or_retry_cleanup() {
        let runtime = AgentRuntime::new();
        let lifecycle = Arc::new(ProviderLifecycle::default());
        lifecycle.panic_finish.store(true, Ordering::Release);
        lifecycle.release_turn.notify_one();
        let mut provider = LifecycleProvider {
            lifecycle: Arc::clone(&lifecycle),
            outcome: LifecycleOutcome::Finish,
        };
        let result = runtime
            .run_text_turn(&mut provider, AgentTurnRequest::new("model", "finish"))
            .await;
        assert!(
            matches!(result, Err(RuntimeError::ProviderExecutionUnverified(message))
            if message == "provider turn panicked; resource release is unverified")
        );
        assert_eq!(lifecycle.finish_count.load(Ordering::Acquire), 1);
        assert_eq!(lifecycle.cancel_count.load(Ordering::Acquire), 0);
        assert_eq!(runtime.active_turn_generation(), None);
    }

    #[tokio::test]
    async fn finalization_error_without_output_reports_unverified_release() {
        let runtime = AgentRuntime::new();
        let lifecycle = Arc::new(ProviderLifecycle::default());
        lifecycle.fail_finish.store(true, Ordering::Release);
        lifecycle.release_turn.notify_one();
        let mut provider = LifecycleProvider {
            lifecycle: Arc::clone(&lifecycle),
            outcome: LifecycleOutcome::Finish,
        };
        let result = runtime
            .run_text_turn(&mut provider, AgentTurnRequest::new("model", "finish"))
            .await;
        assert!(
            matches!(result, Err(RuntimeError::ProviderExecutionUnverified(message))
            if message == "provider turn failed after finishing; resource release is unverified")
        );
        assert_eq!(lifecycle.finish_count.load(Ordering::Acquire), 1);
        assert_eq!(runtime.active_turn_generation(), None);
    }

    #[tokio::test]
    async fn finalization_failure_after_visible_output_is_not_retryable() {
        for panic in [false, true] {
            let runtime = AgentRuntime::new();
            let lifecycle = Arc::new(ProviderLifecycle::default());
            lifecycle.fail_finish.store(!panic, Ordering::Release);
            lifecycle.panic_finish.store(panic, Ordering::Release);
            lifecycle.release_turn.notify_one();
            let mut provider = LifecycleProvider {
                lifecycle: Arc::clone(&lifecycle),
                outcome: LifecycleOutcome::ToolCall,
            };
            let result = runtime
                .run_text_turn(&mut provider, AgentTurnRequest::new("model", "finish"))
                .await;
            assert!(matches!(
                result,
                Err(RuntimeError::ProviderExecutionUnverified(_))
            ));
            assert_eq!(lifecycle.finish_count.load(Ordering::Acquire), 1);
            assert_eq!(runtime.active_turn_generation(), None);
        }
    }

    #[tokio::test]
    async fn unsupported_provider_shutdown_does_not_claim_cleanup() {
        let mut provider = Box::new(FakeProvider::new([]));
        {
            let invoker: &mut dyn ModelProviderInvoker = &mut provider;
            assert!(matches!(
                invoker.shutdown_wait().await,
                Err(RuntimeError::ProviderInvocation(message))
                    if message == "provider shutdown wait is unsupported"
            ));
            assert!(matches!(
                invoker.shutdown(Duration::ZERO).await,
                Err(RuntimeError::ProviderInvocation(message))
                    if message == "provider shutdown is unsupported"
            ));
        }
        assert!(!provider.cancelled);
        assert!(!provider.finished);
    }

    /// Push scripted events one at a time until a terminal event, then stay pending until
    /// cancellation, mirroring a provider whose stream has gone quiet.
    async fn push_scripted_events(
        queue: &mut VecDeque<ProviderTurnEvent>,
        events: &ProviderTurnEventSink,
        cancellation: &CancellationToken,
    ) -> Option<RunTurnResponse> {
        while let Some(event) = queue.pop_front() {
            if cancellation.is_cancelled() {
                return None;
            }
            let stop_reason = match &event {
                ProviderTurnEvent::TurnFinished { stop_reason } => Some(*stop_reason),
                _ => None,
            };
            events.emit(event);
            if stop_reason.is_some() {
                return Some(RunTurnResponse {
                    stop_reason,
                    ..RunTurnResponse::default()
                });
            }
            tokio::task::yield_now().await;
        }
        cancellation.cancelled().await;
        None
    }

    impl ModelProviderInvoker for FakeProvider {
        fn run_turn<'a>(
            &'a mut self,
            _provider_plugin_id: Option<&'a str>,
            _request: &'a ModelTurnRequest,
            events: ProviderTurnEventSink,
            cancellation: CancellationToken,
        ) -> RuntimeFuture<'a, RunTurnResponse> {
            Box::pin(async move {
                let response = push_scripted_events(&mut self.events, &events, &cancellation).await;
                self.finished = true;
                Ok(response.unwrap_or_else(|| {
                    self.cancelled = true;
                    RunTurnResponse::stopped(StopReason::Cancelled)
                }))
            })
        }
    }

    struct FakeToolInvoker;

    impl ToolInvoker for FakeToolInvoker {
        fn prepare_tool<'a>(
            &'a self,
            tool: &'a RegisteredTool,
            request: &'a ToolPreparationRequest,
            _scope: &'a PreparationScope,
        ) -> RuntimeFuture<'a, ToolPreparationResponse> {
            let result = bcode_agent_profile::prepare_tool_policy(
                request,
                &tool.definition,
                bcode_agent_profile::ToolPolicyPreparation::read_only(),
            )
            .map_err(|message| RuntimeError::ToolPreparation {
                tool_name: request.invocation.tool_name.clone(),
                message,
            });
            Box::pin(async move { result })
        }

        fn invoke_tool<'a>(
            &'a self,
            _tool: &'a RegisteredTool,
            invocation: &'a PreparedToolInvocation,
            _scope: &'a InvocationScope,
        ) -> RuntimeFuture<'a, ToolInvocationResponse> {
            Box::pin(async move {
                Ok(ToolInvocationResponse {
                    output: format!("called {}", invocation.invocation.tool_name),
                    is_error: false,
                    content: vec![InvocationToolResultContent::Text {
                        text: "structured".to_string(),
                    }],
                    full_output: None,
                    result: None,
                })
            })
        }
    }

    async fn execute_fake_batch<P: PermissionPolicy + ?Sized>(
        runtime: &AgentRuntime,
        catalog: &UnifiedToolCatalog,
        policy: &P,
        calls: &[ToolCall],
        rounds: &mut ToolRoundState,
        options: ToolExecutionOptions,
    ) -> Result<ToolBatchExecutionOutput> {
        let authorization = PermissionPolicyAuthorization::new(policy);
        let scope = TurnScope::without_events("test-tool-batch", TurnGeneration::new(0));
        runtime
            .execute_prepared_tool_batch(
                catalog,
                &authorization,
                &FakeToolInvoker,
                calls,
                rounds,
                &RuntimePermissionContext::default(),
                options,
                &scope,
            )
            .await
    }

    fn tool_definition(name: &str) -> ToolDefinition {
        ToolDefinition {
            name: name.to_string(),
            description: "test tool".to_string(),
            input_schema: serde_json::json!({ "type": "object" }),
        }
    }

    #[derive(Debug)]
    struct TestCancelHandle(Arc<AtomicUsize>);

    impl InvocationCancellation for TestCancelHandle {
        fn request_cancel(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[derive(Debug)]
    struct CancellationHandleInvoker {
        started: AtomicUsize,
        cancellations: BTreeMap<String, Arc<AtomicUsize>>,
    }

    impl ToolInvoker for CancellationHandleInvoker {
        fn prepare_tool<'a>(
            &'a self,
            _tool: &'a RegisteredTool,
            _request: &'a ToolPreparationRequest,
            _scope: &'a PreparationScope,
        ) -> RuntimeFuture<'a, ToolPreparationResponse> {
            Box::pin(async move {
                Ok(ToolPreparationResponse {
                    authorization: Vec::new(),
                    descriptor: serde_json::Value::Null,
                })
            })
        }

        fn cancellation_handle(
            &self,
            _tool: &RegisteredTool,
            invocation: &PreparedToolInvocation,
        ) -> Option<Arc<dyn InvocationCancellation>> {
            self.cancellations
                .get(&invocation.invocation.tool_name)
                .map(|count| {
                    Arc::new(TestCancelHandle(Arc::clone(count))) as Arc<dyn InvocationCancellation>
                })
        }

        fn invoke_tool<'a>(
            &'a self,
            _tool: &'a RegisteredTool,
            _invocation: &'a PreparedToolInvocation,
            _scope: &'a InvocationScope,
        ) -> RuntimeFuture<'a, ToolInvocationResponse> {
            self.started.fetch_add(1, Ordering::SeqCst);
            Box::pin(std::future::pending())
        }
    }

    #[derive(Debug)]
    struct BatchOverlapInvoker {
        prepared: AtomicUsize,
        active: AtomicUsize,
        max_active: AtomicUsize,
    }

    impl ToolInvoker for BatchOverlapInvoker {
        fn prepare_tool<'a>(
            &'a self,
            _tool: &'a RegisteredTool,
            _request: &'a ToolPreparationRequest,
            _scope: &'a PreparationScope,
        ) -> RuntimeFuture<'a, ToolPreparationResponse> {
            self.prepared.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { Ok(ToolPreparationResponse::default()) })
        }

        fn invoke_tool<'a>(
            &'a self,
            _tool: &'a RegisteredTool,
            invocation: &'a PreparedToolInvocation,
            _scope: &'a InvocationScope,
        ) -> RuntimeFuture<'a, ToolInvocationResponse> {
            Box::pin(async move {
                let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_active.fetch_max(active, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(10)).await;
                self.active.fetch_sub(1, Ordering::SeqCst);
                Ok(ToolInvocationResponse {
                    output: invocation.invocation.tool_name.clone(),
                    is_error: false,
                    content: Vec::new(),
                    full_output: None,
                    result: None,
                })
            })
        }
    }

    #[derive(Debug)]
    struct SelectivePreparationInvoker {
        fail_name: String,
        started: AtomicUsize,
    }

    impl ToolInvoker for SelectivePreparationInvoker {
        fn prepare_tool<'a>(
            &'a self,
            _tool: &'a RegisteredTool,
            request: &'a ToolPreparationRequest,
            _scope: &'a PreparationScope,
        ) -> RuntimeFuture<'a, ToolPreparationResponse> {
            Box::pin(async move {
                if request.invocation.tool_name == self.fail_name {
                    Err(RuntimeError::ToolPreparation {
                        tool_name: request.invocation.tool_name.clone(),
                        message: "synthetic preparation failure".to_string(),
                    })
                } else {
                    Ok(ToolPreparationResponse::default())
                }
            })
        }

        fn invoke_tool<'a>(
            &'a self,
            _tool: &'a RegisteredTool,
            invocation: &'a PreparedToolInvocation,
            _scope: &'a InvocationScope,
        ) -> RuntimeFuture<'a, ToolInvocationResponse> {
            self.started.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                Ok(ToolInvocationResponse {
                    output: format!("called {}", invocation.invocation.tool_name),
                    is_error: false,
                    content: Vec::new(),
                    full_output: None,
                    result: None,
                })
            })
        }
    }

    #[derive(Debug, Default)]
    struct BlockingAuthorization {
        release: Notify,
        observed: AtomicUsize,
    }

    impl ToolAuthorizationCoordinator for BlockingAuthorization {
        fn authorize_batch<'a>(
            &'a self,
            requests: &'a [ToolAuthorizationRequest],
            _scope: &'a TurnScope,
        ) -> RuntimeFuture<'a, Vec<ToolAuthorizationDecision>> {
            self.observed.store(requests.len(), Ordering::SeqCst);
            Box::pin(async move {
                self.release.notified().await;
                Ok(requests
                    .iter()
                    .map(|_| ToolAuthorizationDecision::Allow)
                    .collect())
            })
        }
    }

    #[derive(Debug, Default)]
    struct AllowBatchAuthorization {
        observed: AtomicUsize,
    }

    impl ToolAuthorizationCoordinator for AllowBatchAuthorization {
        fn authorize_batch<'a>(
            &'a self,
            requests: &'a [ToolAuthorizationRequest],
            _scope: &'a TurnScope,
        ) -> RuntimeFuture<'a, Vec<ToolAuthorizationDecision>> {
            self.observed.store(requests.len(), Ordering::SeqCst);
            Box::pin(async move {
                Ok(requests
                    .iter()
                    .map(|_| ToolAuthorizationDecision::Allow)
                    .collect())
            })
        }
    }

    #[derive(Debug)]
    struct ContractTestInvoker {
        prepared: AtomicUsize,
        started: AtomicUsize,
        active: AtomicUsize,
        max_active: AtomicUsize,
        expected_prepared_before_start: usize,
    }

    impl ContractTestInvoker {
        fn new(expected_prepared_before_start: usize) -> Self {
            Self {
                prepared: AtomicUsize::new(0),
                started: AtomicUsize::new(0),
                active: AtomicUsize::new(0),
                max_active: AtomicUsize::new(0),
                expected_prepared_before_start,
            }
        }
    }

    impl ToolInvoker for ContractTestInvoker {
        fn prepare_tool<'a>(
            &'a self,
            _tool: &'a RegisteredTool,
            _request: &'a ToolPreparationRequest,
            _scope: &'a PreparationScope,
        ) -> RuntimeFuture<'a, ToolPreparationResponse> {
            self.prepared.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                Ok(ToolPreparationResponse {
                    authorization: Vec::new(),
                    descriptor: serde_json::Value::Null,
                })
            })
        }

        fn invoke_tool<'a>(
            &'a self,
            _tool: &'a RegisteredTool,
            invocation: &'a PreparedToolInvocation,
            scope: &'a InvocationScope,
        ) -> RuntimeFuture<'a, ToolInvocationResponse> {
            Box::pin(async move {
                assert_eq!(
                    self.prepared.load(Ordering::SeqCst),
                    self.expected_prepared_before_start,
                    "every call must be prepared before invocation"
                );
                if !scope.accepts_work() {
                    return Err(RuntimeError::Cancelled);
                }
                self.started.fetch_add(1, Ordering::SeqCst);
                let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_active.fetch_max(active, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(20)).await;
                self.active.fetch_sub(1, Ordering::SeqCst);
                Ok(ToolInvocationResponse {
                    output: format!("called {}", invocation.invocation.tool_name),
                    is_error: false,
                    content: Vec::new(),
                    full_output: None,
                    result: None,
                })
            })
        }
    }

    #[derive(Debug, Default)]
    struct BlockingPreparationInvoker;

    impl ToolInvoker for BlockingPreparationInvoker {
        fn prepare_tool<'a>(
            &'a self,
            _tool: &'a RegisteredTool,
            _request: &'a ToolPreparationRequest,
            _scope: &'a PreparationScope,
        ) -> RuntimeFuture<'a, ToolPreparationResponse> {
            Box::pin(std::future::pending())
        }

        fn invoke_tool<'a>(
            &'a self,
            _tool: &'a RegisteredTool,
            _invocation: &'a PreparedToolInvocation,
            _scope: &'a InvocationScope,
        ) -> RuntimeFuture<'a, ToolInvocationResponse> {
            unreachable!("timed-out preparation must not invoke the tool")
        }
    }

    #[tokio::test]
    async fn provider_error_event_cancels_and_finishes_active_provider_turn() {
        let mut provider = FakeProvider::new([ProviderTurnEvent::Error {
            error: ProviderError {
                code: "failed".to_string(),
                category: bcode_model::ProviderErrorCategory::ProviderInternal,
                message: "synthetic failure".to_string(),
                retryable: false,
                provider_message: None,
                failure: None,
                request_id: None,
                diagnostic_context: BTreeMap::new(),
                sources: Vec::new(),
                retry: None,
            },
        }]);

        let error = AgentRuntime::new()
            .run_text_turn(&mut provider, AgentTurnRequest::new("model", "prompt"))
            .await
            .expect_err("provider error should fail the turn");

        assert!(matches!(
            error,
            RuntimeError::Provider { code, .. } if code == "failed"
        ));
        assert!(provider.cancelled);
        assert!(provider.finished);
    }

    #[derive(Debug, Default)]
    struct CountingRoundObserver {
        batches: AtomicUsize,
        results: AtomicUsize,
    }

    impl ToolRoundObserver for CountingRoundObserver {
        fn before_tool_batch(&self, calls: &[ToolCall]) -> Result<()> {
            self.batches.fetch_add(1, Ordering::SeqCst);
            assert_eq!(calls.len(), 2);
            Ok(())
        }

        fn after_tool_call(&self, _call: &ToolCall, _output: &ToolExecutionOutput) -> Result<()> {
            self.results.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    struct MultiRoundProvider {
        rounds: VecDeque<VecDeque<ProviderTurnEvent>>,
        active: VecDeque<ProviderTurnEvent>,
        requests: Arc<StdMutex<Vec<ModelTurnRequest>>>,
        next_turn: usize,
    }

    impl MultiRoundProvider {
        fn new(
            rounds: impl IntoIterator<Item = Vec<ProviderTurnEvent>>,
            requests: Arc<StdMutex<Vec<ModelTurnRequest>>>,
        ) -> Self {
            Self {
                rounds: rounds
                    .into_iter()
                    .map(VecDeque::from)
                    .collect::<VecDeque<_>>(),
                active: VecDeque::new(),
                requests,
                next_turn: 0,
            }
        }
    }

    impl ModelProviderInvoker for MultiRoundProvider {
        fn run_turn<'a>(
            &'a mut self,
            _provider_plugin_id: Option<&'a str>,
            request: &'a ModelTurnRequest,
            events: ProviderTurnEventSink,
            cancellation: CancellationToken,
        ) -> RuntimeFuture<'a, RunTurnResponse> {
            self.requests
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(request.clone());
            self.active = self.rounds.pop_front().expect("configured provider round");
            self.next_turn += 1;
            Box::pin(async move {
                Ok(
                    push_scripted_events(&mut self.active, &events, &cancellation)
                        .await
                        .unwrap_or_else(|| RunTurnResponse::stopped(StopReason::Cancelled)),
                )
            })
        }
    }

    #[tokio::test]
    async fn canonical_loop_defaults_unknown_provider_parallel_policy_to_sequential() {
        let requests = Arc::new(StdMutex::new(Vec::new()));
        let mut provider = MultiRoundProvider::new(
            [vec![ProviderTurnEvent::TurnFinished {
                stop_reason: StopReason::EndTurn,
            }]],
            Arc::clone(&requests),
        );
        let request = AgentTurnRequest::new("model", "no tools");

        AgentRuntime::new()
            .run_provider_tool_loop(
                &mut provider,
                request,
                &EmptyToolCatalog,
                &AllowBatchAuthorization::default(),
                &ContractTestInvoker::new(0),
                &RuntimePermissionContext::default(),
                &[],
                ToolExecutionOptions::default(),
                Arc::new(RuntimeStreamEventSink::default()),
                InvocationCapabilities::default(),
                &NoopToolRoundObserver,
                &NoopProviderRoundPlanner,
            )
            .await
            .expect("unsupported parallel policy fallback should complete");

        let requests = requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].tool_call_policy.parallel,
            Some(false),
            "unknown provider/model capability must use the runtime's sequential fallback"
        );
        drop(requests);
    }

    #[tokio::test]
    async fn canonical_loop_preserves_negotiated_parallel_policy() {
        let requests = Arc::new(StdMutex::new(Vec::new()));
        let mut provider = MultiRoundProvider::new(
            [vec![ProviderTurnEvent::TurnFinished {
                stop_reason: StopReason::EndTurn,
            }]],
            Arc::clone(&requests),
        );
        let mut request = AgentTurnRequest::new("model", "no tools");
        request.tool_call_policy.parallel = Some(true);

        AgentRuntime::new()
            .run_provider_tool_loop(
                &mut provider,
                request,
                &EmptyToolCatalog,
                &AllowBatchAuthorization::default(),
                &ContractTestInvoker::new(0),
                &RuntimePermissionContext::default(),
                &[],
                ToolExecutionOptions::default(),
                Arc::new(RuntimeStreamEventSink::default()),
                InvocationCapabilities::default(),
                &NoopToolRoundObserver,
                &NoopProviderRoundPlanner,
            )
            .await
            .expect("negotiated parallel policy should complete");

        let requests = requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].tool_call_policy.parallel, Some(true));
        drop(requests);
    }

    #[tokio::test]
    async fn canonical_loop_derives_sequential_provider_policy_from_scheduler_options() {
        let requests = Arc::new(StdMutex::new(Vec::new()));
        let mut provider = MultiRoundProvider::new(
            [vec![ProviderTurnEvent::TurnFinished {
                stop_reason: StopReason::EndTurn,
            }]],
            Arc::clone(&requests),
        );
        let mut request = AgentTurnRequest::new("model", "no tools");
        request.tool_call_policy.parallel = Some(true);

        AgentRuntime::new()
            .run_provider_tool_loop(
                &mut provider,
                request,
                &EmptyToolCatalog,
                &AllowBatchAuthorization::default(),
                &ContractTestInvoker::new(0),
                &RuntimePermissionContext::default(),
                &[],
                ToolExecutionOptions {
                    parallel: false,
                    ..ToolExecutionOptions::default()
                },
                Arc::new(RuntimeStreamEventSink::default()),
                InvocationCapabilities::default(),
                &NoopToolRoundObserver,
                &NoopProviderRoundPlanner,
            )
            .await
            .expect("sequential canonical loop should complete");

        let requests = requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].tool_call_policy.parallel, Some(false));
        drop(requests);
    }

    #[tokio::test]
    async fn canonical_loop_stops_before_next_provider_round_on_unresolved_effects() {
        let call = ToolCall {
            id: "unknown-call".into(),
            name: "nested-unresolved".into(),
            arguments: serde_json::Value::Null,
        };
        let requests = Arc::new(StdMutex::new(Vec::new()));
        let mut provider = MultiRoundProvider::new(
            [
                vec![
                    ProviderTurnEvent::ToolCallFinished { call },
                    ProviderTurnEvent::TurnFinished {
                        stop_reason: StopReason::ToolCall,
                    },
                ],
                vec![ProviderTurnEvent::TurnFinished {
                    stop_reason: StopReason::EndTurn,
                }],
            ],
            Arc::clone(&requests),
        );
        let catalog =
            UnifiedToolCatalog::new().with_inline_tool(tool_definition("nested-unresolved"));
        let outcome = AgentRuntime::new()
            .run_provider_tool_loop(
                &mut provider,
                AgentTurnRequest::new("model", "perform tool operation"),
                &catalog,
                &AllowBatchAuthorization::default(),
                &LifecycleOutcomeInvoker,
                &RuntimePermissionContext::default(),
                &[],
                ToolExecutionOptions::default(),
                Arc::new(RuntimeStreamEventSink::default()),
                InvocationCapabilities::default(),
                &NoopToolRoundObserver,
                &NoopProviderRoundPlanner,
            )
            .await;
        assert!(matches!(outcome, Err(RuntimeError::ToolEffectsUnresolved)));
        assert_eq!(
            requests
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn canonical_loop_runs_provider_batch_and_ordered_continuation() {
        let first = ToolCall {
            id: "call-1".to_string(),
            name: "first".to_string(),
            arguments: serde_json::Value::Null,
        };
        let second = ToolCall {
            id: "call-2".to_string(),
            name: "second".to_string(),
            arguments: serde_json::Value::Null,
        };
        let requests = Arc::new(StdMutex::new(Vec::new()));
        let mut provider = MultiRoundProvider::new(
            [
                vec![
                    ProviderTurnEvent::ToolCallFinished {
                        call: first.clone(),
                    },
                    ProviderTurnEvent::ToolCallFinished {
                        call: second.clone(),
                    },
                    ProviderTurnEvent::TurnFinished {
                        stop_reason: StopReason::ToolCall,
                    },
                ],
                vec![
                    ProviderTurnEvent::TextDelta {
                        text: "done".to_string(),
                    },
                    ProviderTurnEvent::TurnFinished {
                        stop_reason: StopReason::EndTurn,
                    },
                ],
            ],
            Arc::clone(&requests),
        );
        let catalog = UnifiedToolCatalog::new()
            .with_inline_tool(tool_definition("first"))
            .with_inline_tool(tool_definition("second"));
        let invoker = ContractTestInvoker::new(2);
        let observer = CountingRoundObserver::default();
        let mut request = AgentTurnRequest::new("model", "run tools");
        request.max_tool_rounds = 1;

        let response = AgentRuntime::new()
            .run_provider_tool_loop(
                &mut provider,
                request,
                &catalog,
                &AllowBatchAuthorization::default(),
                &invoker,
                &RuntimePermissionContext::default(),
                &[],
                ToolExecutionOptions::default(),
                Arc::new(RuntimeStreamEventSink::default()),
                InvocationCapabilities::default(),
                &observer,
                &NoopProviderRoundPlanner,
            )
            .await
            .expect("canonical provider/tool loop should complete");

        assert_eq!(response.text, "done");
        assert_eq!(invoker.max_active.load(Ordering::SeqCst), 2);
        assert_eq!(observer.batches.load(Ordering::SeqCst), 1);
        assert_eq!(observer.results.load(Ordering::SeqCst), 2);
        let requests = requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(requests.len(), 2);
        assert!(matches!(requests[1].messages[0].role, MessageRole::User));
        assert!(matches!(
            requests[1].messages[1].role,
            MessageRole::Assistant
        ));
        let result_ids = requests[1].messages[2..]
            .iter()
            .map(|message| match &message.content[0] {
                ContentBlock::ToolResult { result } => result.call_id.as_str(),
                other => panic!("expected tool result, got {other:?}"),
            })
            .collect::<Vec<_>>();
        assert_eq!(result_ids, ["call-1", "call-2"]);
        drop(requests);
    }

    /// Providers position their output on the `run_turn` stream; a positioned tool call is
    /// as much a request for the tool as a flat one.
    #[tokio::test]
    async fn canonical_loop_runs_positioned_provider_tool_calls() {
        let call = |id: &str, name: &str| ToolCall {
            id: id.to_string(),
            name: name.to_string(),
            arguments: serde_json::Value::Null,
        };
        let requests = Arc::new(StdMutex::new(Vec::new()));
        let mut provider = MultiRoundProvider::new(
            [
                vec![
                    ProviderTurnEvent::output(
                        bcode_session_models::TurnOutputPosition::new(0),
                        bcode_model::ProviderOutputEvent::ToolCallFinished {
                            call: call("call-1", "first"),
                        },
                    ),
                    ProviderTurnEvent::output(
                        bcode_session_models::TurnOutputPosition::new(1),
                        bcode_model::ProviderOutputEvent::ToolCallFinished {
                            call: call("call-2", "second"),
                        },
                    ),
                    ProviderTurnEvent::TurnFinished {
                        stop_reason: StopReason::ToolCall,
                    },
                ],
                vec![ProviderTurnEvent::TurnFinished {
                    stop_reason: StopReason::EndTurn,
                }],
            ],
            Arc::clone(&requests),
        );
        let catalog = UnifiedToolCatalog::new()
            .with_inline_tool(tool_definition("first"))
            .with_inline_tool(tool_definition("second"));
        let observer = CountingRoundObserver::default();
        let response = AgentRuntime::new()
            .run_provider_tool_loop(
                &mut provider,
                AgentTurnRequest::new("model", "run tools"),
                &catalog,
                &AllowBatchAuthorization::default(),
                &ContractTestInvoker::new(2),
                &RuntimePermissionContext::default(),
                &[],
                ToolExecutionOptions::default(),
                Arc::new(RuntimeStreamEventSink::default()),
                InvocationCapabilities::default(),
                &observer,
                &NoopProviderRoundPlanner,
            )
            .await
            .expect("positioned tool calls run like flat ones");

        assert_eq!(response.stop_reason, Some(StopReason::EndTurn));
        assert_eq!(observer.results.load(Ordering::SeqCst), 2);
        let finished = response
            .events
            .iter()
            .filter_map(AgentRuntimeEvent::finished_tool_call)
            .map(|call| call.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(finished, ["call-1", "call-2"]);
    }

    #[tokio::test]
    async fn tool_free_structured_output_without_tools_executes_directly() {
        let requests = Arc::new(StdMutex::new(Vec::new()));
        let mut provider = MultiRoundProvider::new(
            [vec![
                ProviderTurnEvent::TextDelta {
                    text: r#"{"done":true}"#.to_string(),
                },
                ProviderTurnEvent::TurnFinished {
                    stop_reason: StopReason::EndTurn,
                },
            ]],
            Arc::clone(&requests),
        );
        let mut request = AgentTurnRequest::new("model", "finish directly");
        request.structured_output = Some(bcode_model::StructuredOutputRequest {
            name: "result".to_string(),
            schema: serde_json::json!({ "type": "object" }),
            strict: true,
        });
        request.structured_output_execution =
            bcode_model::CapabilityExecution::ToolFreeProviderRound;

        let response = AgentRuntime::new()
            .run_provider_tool_loop(
                &mut provider,
                request,
                &UnifiedToolCatalog::new(),
                &AllowBatchAuthorization::default(),
                &ContractTestInvoker::new(0),
                &RuntimePermissionContext::default(),
                &[],
                ToolExecutionOptions::default(),
                Arc::new(RuntimeStreamEventSink::default()),
                InvocationCapabilities::default(),
                &NoopToolRoundObserver,
                &NoopProviderRoundPlanner,
            )
            .await
            .expect("tool-free structured request should execute directly");

        assert_eq!(response.text, r#"{"done":true}"#);
        assert!(!response.events.iter().any(|event| matches!(
            event,
            AgentRuntimeEvent::StructuredOutputFinalizationStarted
        )));
        let requests = requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].tools, [] as [bcode_model::ToolDefinition; 0]);
        assert!(requests[0].structured_output.is_some());
        drop(requests);
    }

    #[tokio::test]
    async fn canonical_loop_finalizes_structured_output_after_tool_work() {
        let call = ToolCall {
            id: "call-1".to_string(),
            name: "first".to_string(),
            arguments: serde_json::Value::Null,
        };
        let requests = Arc::new(StdMutex::new(Vec::new()));
        let mut provider = MultiRoundProvider::new(
            [
                vec![
                    ProviderTurnEvent::ToolCallFinished { call },
                    ProviderTurnEvent::TurnFinished {
                        stop_reason: StopReason::ToolCall,
                    },
                ],
                vec![
                    ProviderTurnEvent::TextDelta {
                        text: "work complete".to_string(),
                    },
                    ProviderTurnEvent::TurnFinished {
                        stop_reason: StopReason::EndTurn,
                    },
                ],
                vec![
                    ProviderTurnEvent::TextDelta {
                        text: r#"{"done":true}"#.to_string(),
                    },
                    ProviderTurnEvent::TurnFinished {
                        stop_reason: StopReason::EndTurn,
                    },
                ],
            ],
            Arc::clone(&requests),
        );
        let catalog = UnifiedToolCatalog::new().with_inline_tool(tool_definition("first"));
        let mut request = AgentTurnRequest::new("model", "run tool");
        request.tools = vec![tool_definition("first")];
        request.structured_output = Some(bcode_model::StructuredOutputRequest {
            name: "result".to_string(),
            schema: serde_json::json!({
                "type": "object",
                "properties": { "done": { "type": "boolean" } },
                "required": ["done"]
            }),
            strict: true,
        });
        request.structured_output_execution =
            bcode_model::CapabilityExecution::ToolFreeProviderRound;

        let response = AgentRuntime::new()
            .run_provider_tool_loop(
                &mut provider,
                request,
                &catalog,
                &AllowBatchAuthorization::default(),
                &ContractTestInvoker::new(1),
                &RuntimePermissionContext::default(),
                &[],
                ToolExecutionOptions::default(),
                Arc::new(RuntimeStreamEventSink::default()),
                InvocationCapabilities::default(),
                &NoopToolRoundObserver,
                &NoopProviderRoundPlanner,
            )
            .await
            .expect("structured finalization should complete");

        assert_eq!(response.text, r#"{"done":true}"#);
        let requests = requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(requests.len(), 3);
        assert!(requests[0].structured_output.is_none());
        assert_eq!(requests[0].tools.len(), 1);
        assert!(requests[1].structured_output.is_none());
        assert_eq!(requests[1].tools.len(), 1);
        assert!(requests[2].structured_output.is_some());
        assert_eq!(requests[2].tools, [] as [bcode_model::ToolDefinition; 0]);
        assert!(response.events.iter().any(|event| matches!(
            event,
            AgentRuntimeEvent::StructuredOutputFinalizationStarted
        )));
        assert_eq!(
            requests[2].tool_call_policy.choice,
            bcode_model::ToolChoice::None
        );
        assert!(requests[2].messages.iter().any(|message| {
            message.content.iter().any(
                |content| matches!(content, ContentBlock::Text { text } if text == "work complete"),
            )
        }));
        drop(requests);
    }

    #[tokio::test]
    async fn structured_finalization_precedes_application_stop_conditions() {
        let requests = Arc::new(StdMutex::new(Vec::new()));
        let mut provider = MultiRoundProvider::new(
            [
                vec![
                    ProviderTurnEvent::TextDelta {
                        text: "intermediate".to_string(),
                    },
                    ProviderTurnEvent::TurnFinished {
                        stop_reason: StopReason::EndTurn,
                    },
                ],
                vec![
                    ProviderTurnEvent::TextDelta {
                        text: r#"{"done":true}"#.to_string(),
                    },
                    ProviderTurnEvent::TurnFinished {
                        stop_reason: StopReason::EndTurn,
                    },
                ],
            ],
            Arc::clone(&requests),
        );
        let mut request = AgentTurnRequest::new("model", "finish");
        request.tools = vec![tool_definition("first")];
        request.structured_output = Some(bcode_model::StructuredOutputRequest {
            name: "result".to_string(),
            schema: serde_json::json!({ "type": "object" }),
            strict: true,
        });
        request.structured_output_execution =
            bcode_model::CapabilityExecution::ToolFreeProviderRound;
        request.stop_condition = Some(AgentLoopStopPredicate::new(
            |_context: AgentLoopStopContext<'_>| true,
        ));

        let response = AgentRuntime::new()
            .run_provider_tool_loop(
                &mut provider,
                request,
                &UnifiedToolCatalog::new().with_inline_tool(tool_definition("first")),
                &AllowBatchAuthorization::default(),
                &ContractTestInvoker::new(0),
                &RuntimePermissionContext::default(),
                &[],
                ToolExecutionOptions::default(),
                Arc::new(RuntimeStreamEventSink::default()),
                InvocationCapabilities::default(),
                &NoopToolRoundObserver,
                &NoopProviderRoundPlanner,
            )
            .await
            .expect("finalization should run before the stop condition");

        assert_eq!(response.text, r#"{"done":true}"#);
        assert_eq!(
            response.termination_reason,
            AgentLoopTerminationReason::StopCondition
        );
        let requests = requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].tools, [] as [bcode_model::ToolDefinition; 0]);
        assert!(requests[1].structured_output.is_some());
        drop(requests);
    }

    #[tokio::test]
    async fn structured_finalization_does_not_consume_tool_round_budget() {
        let call = ToolCall {
            id: "call-1".to_string(),
            name: "first".to_string(),
            arguments: serde_json::Value::Null,
        };
        let requests = Arc::new(StdMutex::new(Vec::new()));
        let mut provider = MultiRoundProvider::new(
            [
                vec![
                    ProviderTurnEvent::ToolCallFinished { call },
                    ProviderTurnEvent::TurnFinished {
                        stop_reason: StopReason::ToolCall,
                    },
                ],
                vec![ProviderTurnEvent::TurnFinished {
                    stop_reason: StopReason::EndTurn,
                }],
                vec![
                    ProviderTurnEvent::TextDelta {
                        text: r#"{"done":true}"#.to_string(),
                    },
                    ProviderTurnEvent::TurnFinished {
                        stop_reason: StopReason::EndTurn,
                    },
                ],
            ],
            Arc::clone(&requests),
        );
        let mut request = AgentTurnRequest::new("model", "run tool");
        request.tools = vec![tool_definition("first")];
        request.max_tool_rounds = 1;
        request.structured_output = Some(bcode_model::StructuredOutputRequest {
            name: "result".to_string(),
            schema: serde_json::json!({ "type": "object" }),
            strict: true,
        });
        request.structured_output_execution =
            bcode_model::CapabilityExecution::ToolFreeProviderRound;

        let response = AgentRuntime::new()
            .run_provider_tool_loop(
                &mut provider,
                request,
                &UnifiedToolCatalog::new().with_inline_tool(tool_definition("first")),
                &AllowBatchAuthorization::default(),
                &ContractTestInvoker::new(1),
                &RuntimePermissionContext::default(),
                &[],
                ToolExecutionOptions::default(),
                Arc::new(RuntimeStreamEventSink::default()),
                InvocationCapabilities::default(),
                &NoopToolRoundObserver,
                &NoopProviderRoundPlanner,
            )
            .await
            .expect("finalization should not consume the one permitted tool round");

        assert_eq!(response.text, r#"{"done":true}"#);
        assert_eq!(
            requests
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            3
        );
    }

    #[tokio::test]
    async fn structured_finalization_rejects_host_tool_calls() {
        let requests = Arc::new(StdMutex::new(Vec::new()));
        let mut provider = MultiRoundProvider::new(
            [
                vec![ProviderTurnEvent::TurnFinished {
                    stop_reason: StopReason::EndTurn,
                }],
                vec![
                    ProviderTurnEvent::ToolCallFinished {
                        call: ToolCall {
                            id: "call-1".to_string(),
                            name: "first".to_string(),
                            arguments: serde_json::Value::Null,
                        },
                    },
                    ProviderTurnEvent::TurnFinished {
                        stop_reason: StopReason::ToolCall,
                    },
                ],
            ],
            requests,
        );
        let mut request = AgentTurnRequest::new("model", "finish");
        request.tools = vec![tool_definition("first")];
        request.structured_output = Some(bcode_model::StructuredOutputRequest {
            name: "result".to_string(),
            schema: serde_json::json!({ "type": "object" }),
            strict: true,
        });
        request.structured_output_execution =
            bcode_model::CapabilityExecution::ToolFreeProviderRound;

        let error = AgentRuntime::new()
            .run_provider_tool_loop(
                &mut provider,
                request,
                &UnifiedToolCatalog::new().with_inline_tool(tool_definition("first")),
                &AllowBatchAuthorization::default(),
                &ContractTestInvoker::new(0),
                &RuntimePermissionContext::default(),
                &[],
                ToolExecutionOptions::default(),
                Arc::new(RuntimeStreamEventSink::default()),
                InvocationCapabilities::default(),
                &NoopToolRoundObserver,
                &NoopProviderRoundPlanner,
            )
            .await
            .expect_err("a finalization round must never dispatch a host tool");

        assert!(
            matches!(error, RuntimeError::HostExtension(message) if message.contains("finalization requested a host tool"))
        );
    }

    #[derive(Debug, Default)]
    struct RetryOncePlanner {
        plans: AtomicUsize,
    }

    impl ProviderRoundPlanner for RetryOncePlanner {
        fn plan_round<'a>(
            &'a self,
            context: ProviderRoundPlanContext<'a>,
        ) -> RuntimeFuture<'a, ProviderRoundPlan> {
            self.plans.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                if context.previous_failure.is_some() {
                    assert_eq!(context.round, 0);
                    assert_eq!(context.attempt, 1);
                    let mut request = context.proposed_request.clone();
                    request
                        .metadata
                        .insert("recovered".to_string(), "true".to_string());
                    Ok(ProviderRoundPlan::RetryAfter {
                        request,
                        delay: Duration::from_millis(1),
                    })
                } else {
                    assert_eq!(context.attempt, 0);
                    Ok(ProviderRoundPlan::Proceed {
                        request: context.proposed_request.clone(),
                    })
                }
            })
        }
    }

    #[tokio::test]
    async fn canonical_planner_recovers_provider_failure_in_same_scope() {
        let requests = Arc::new(StdMutex::new(Vec::new()));
        let mut provider = MultiRoundProvider::new(
            [
                vec![ProviderTurnEvent::Error {
                    error: ProviderError {
                        code: "retry-me".to_string(),
                        category: bcode_model::ProviderErrorCategory::Network,
                        message: "temporary".to_string(),
                        retryable: true,
                        provider_message: None,
                        failure: None,
                        request_id: None,
                        diagnostic_context: BTreeMap::new(),
                        sources: Vec::new(),
                        retry: None,
                    },
                }],
                vec![
                    ProviderTurnEvent::TextDelta {
                        text: "recovered".to_string(),
                    },
                    ProviderTurnEvent::TurnFinished {
                        stop_reason: StopReason::EndTurn,
                    },
                ],
            ],
            Arc::clone(&requests),
        );
        let planner = RetryOncePlanner::default();

        let response = AgentRuntime::new()
            .run_provider_tool_loop(
                &mut provider,
                AgentTurnRequest::new("model", "recover"),
                &UnifiedToolCatalog::new(),
                &AllowBatchAuthorization::default(),
                &ContractTestInvoker::new(0),
                &RuntimePermissionContext::default(),
                &[],
                ToolExecutionOptions::default(),
                Arc::new(RuntimeStreamEventSink::default()),
                InvocationCapabilities::default(),
                &NoopToolRoundObserver,
                &planner,
            )
            .await
            .expect("planner should recover provider failure");

        assert_eq!(response.text, "recovered");
        assert_eq!(planner.plans.load(Ordering::SeqCst), 2);
        let requests = requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[1].metadata.get("recovered").map(String::as_str),
            Some("true")
        );
        drop(requests);
    }

    #[derive(Debug, Default)]
    struct RecordingEventSink(StdMutex<Vec<ScopedTurnEvent>>);

    impl TurnEventSink for RecordingEventSink {
        fn emit(&self, event: ScopedTurnEvent) -> bool {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(event);
            true
        }
    }

    #[derive(Debug, Default)]
    struct RetryFinalizationPlanner {
        finalization_attempts: AtomicUsize,
    }

    impl ProviderRoundPlanner for RetryFinalizationPlanner {
        fn plan_round<'a>(
            &'a self,
            context: ProviderRoundPlanContext<'a>,
        ) -> RuntimeFuture<'a, ProviderRoundPlan> {
            let is_finalization = context.proposed_request.structured_output.is_some()
                && context.proposed_request.tools.is_empty();
            if is_finalization {
                self.finalization_attempts.fetch_add(1, Ordering::SeqCst);
            }
            Box::pin(async move {
                if is_finalization && context.previous_failure.is_some() {
                    assert_eq!(context.round, 1);
                    assert_eq!(context.attempt, 1);
                    Ok(ProviderRoundPlan::RetryAfter {
                        request: context.proposed_request.clone(),
                        delay: Duration::from_millis(1),
                    })
                } else if context.previous_failure.is_some() {
                    Ok(ProviderRoundPlan::Fail { error: None })
                } else {
                    Ok(ProviderRoundPlan::Proceed {
                        request: context.proposed_request.clone(),
                    })
                }
            })
        }
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn structured_finalization_retry_preserves_phase_request_and_aggregates_usage() {
        let requests = Arc::new(StdMutex::new(Vec::new()));
        let mut provider = MultiRoundProvider::new(
            [
                vec![
                    ProviderTurnEvent::Usage {
                        usage: TokenUsage {
                            input_tokens: Some(10),
                            output_tokens: Some(2),
                            total_tokens: Some(12),
                            ..TokenUsage::default()
                        },
                    },
                    ProviderTurnEvent::TurnFinished {
                        stop_reason: StopReason::EndTurn,
                    },
                ],
                vec![ProviderTurnEvent::Error {
                    error: ProviderError {
                        code: "retry-finalization".to_string(),
                        category: bcode_model::ProviderErrorCategory::Network,
                        message: "temporary finalization failure".to_string(),
                        retryable: true,
                        provider_message: None,
                        failure: None,
                        request_id: None,
                        diagnostic_context: BTreeMap::new(),
                        sources: Vec::new(),
                        retry: None,
                    },
                }],
                vec![
                    ProviderTurnEvent::TextDelta {
                        text: r#"{"done":true}"#.to_string(),
                    },
                    ProviderTurnEvent::Usage {
                        usage: TokenUsage {
                            input_tokens: Some(12),
                            output_tokens: Some(4),
                            total_tokens: Some(16),
                            ..TokenUsage::default()
                        },
                    },
                    ProviderTurnEvent::TurnFinished {
                        stop_reason: StopReason::EndTurn,
                    },
                ],
            ],
            Arc::clone(&requests),
        );
        let mut request = AgentTurnRequest::new("model", "finish");
        request.tools = vec![tool_definition("available")];
        request.structured_output = Some(bcode_model::StructuredOutputRequest {
            name: "result".to_string(),
            schema: serde_json::json!({ "type": "object" }),
            strict: true,
        });
        request.structured_output_execution =
            bcode_model::CapabilityExecution::ToolFreeProviderRound;
        let planner = RetryFinalizationPlanner::default();
        let events = Arc::new(RecordingEventSink::default());

        let response = AgentRuntime::new()
            .run_provider_tool_loop(
                &mut provider,
                request,
                &UnifiedToolCatalog::new().with_inline_tool(tool_definition("available")),
                &AllowBatchAuthorization::default(),
                &ContractTestInvoker::new(0),
                &RuntimePermissionContext::default(),
                &[],
                ToolExecutionOptions::default(),
                events.clone(),
                InvocationCapabilities::default(),
                &NoopToolRoundObserver,
                &planner,
            )
            .await
            .expect("finalization retry should recover");

        assert_eq!(response.text, r#"{"done":true}"#);
        assert_eq!(
            response.usage.as_ref().and_then(|usage| usage.total_tokens),
            Some(28)
        );
        assert_eq!(planner.finalization_attempts.load(Ordering::SeqCst), 2);
        let requests = requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(requests.len(), 3);
        for request in &requests[1..] {
            assert_eq!(request.tools, [] as [bcode_model::ToolDefinition; 0]);
            assert!(request.structured_output.is_some());
            assert_eq!(
                request.tool_call_policy.choice,
                bcode_model::ToolChoice::None
            );
        }
        assert_eq!(requests[1].messages, requests[2].messages);
        drop(requests);
        let events = events
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(
                    event,
                    ScopedTurnEvent::Runtime(
                        AgentRuntimeEvent::StructuredOutputFinalizationStarted
                    )
                ))
                .count(),
            1
        );
        drop(events);
    }

    #[derive(Debug, Default)]
    struct BlockingProviderPlanner;

    impl ProviderRoundPlanner for BlockingProviderPlanner {
        fn plan_round<'a>(
            &'a self,
            _context: ProviderRoundPlanContext<'a>,
        ) -> RuntimeFuture<'a, ProviderRoundPlan> {
            Box::pin(std::future::pending())
        }
    }

    #[tokio::test]
    async fn cancellation_interrupts_blocked_provider_planning_before_start() {
        let requests = Arc::new(StdMutex::new(Vec::new()));
        let mut provider = MultiRoundProvider::new(Vec::<Vec<ProviderTurnEvent>>::new(), requests);
        let cancellation = CancellationToken::new();
        let mut request = AgentTurnRequest::new("model", "blocked planning");
        request.cancellation = cancellation.clone();
        let runtime = AgentRuntime::new();
        let catalog = UnifiedToolCatalog::new();
        let authorization = AllowBatchAuthorization::default();
        let invoker = ContractTestInvoker::new(0);
        let context = RuntimePermissionContext::default();
        let execution = runtime.run_provider_tool_loop(
            &mut provider,
            request,
            &catalog,
            &authorization,
            &invoker,
            &context,
            &[],
            ToolExecutionOptions::default(),
            Arc::new(RuntimeStreamEventSink::default()),
            InvocationCapabilities::default(),
            &NoopToolRoundObserver,
            &BlockingProviderPlanner,
        );
        let cancel = async {
            tokio::task::yield_now().await;
            cancellation.cancel();
        };
        let (result, ()) = tokio::join!(execution, cancel);

        assert!(matches!(result, Err(RuntimeError::Cancelled)));
        assert_eq!(provider.next_turn, 0);
    }

    #[derive(Debug, Default)]
    struct DelayedProviderPlanner;

    impl ProviderRoundPlanner for DelayedProviderPlanner {
        fn plan_round<'a>(
            &'a self,
            context: ProviderRoundPlanContext<'a>,
        ) -> RuntimeFuture<'a, ProviderRoundPlan> {
            Box::pin(async move {
                Ok(ProviderRoundPlan::RetryAfter {
                    request: context.proposed_request.clone(),
                    delay: Duration::from_mins(1),
                })
            })
        }
    }

    #[tokio::test]
    async fn cancellation_interrupts_provider_retry_delay_before_start() {
        let requests = Arc::new(StdMutex::new(Vec::new()));
        let mut provider = MultiRoundProvider::new(Vec::<Vec<ProviderTurnEvent>>::new(), requests);
        let cancellation = CancellationToken::new();
        let mut request = AgentTurnRequest::new("model", "delayed planning");
        request.cancellation = cancellation.clone();
        let runtime = AgentRuntime::new();
        let catalog = UnifiedToolCatalog::new();
        let authorization = AllowBatchAuthorization::default();
        let invoker = ContractTestInvoker::new(0);
        let context = RuntimePermissionContext::default();
        let execution = runtime.run_provider_tool_loop(
            &mut provider,
            request,
            &catalog,
            &authorization,
            &invoker,
            &context,
            &[],
            ToolExecutionOptions::default(),
            Arc::new(RuntimeStreamEventSink::default()),
            InvocationCapabilities::default(),
            &NoopToolRoundObserver,
            &DelayedProviderPlanner,
        );
        let cancel = async {
            tokio::task::yield_now().await;
            cancellation.cancel();
        };
        let (result, ()) = tokio::join!(execution, cancel);

        assert!(matches!(result, Err(RuntimeError::Cancelled)));
        assert_eq!(provider.next_turn, 0);
    }

    #[tokio::test]
    async fn canonical_loop_stops_at_tool_round_limit() {
        let first = ToolCall {
            id: "call-1".to_string(),
            name: "first".to_string(),
            arguments: serde_json::Value::Null,
        };
        let requests = Arc::new(StdMutex::new(Vec::new()));
        let mut provider = MultiRoundProvider::new(
            [
                vec![
                    ProviderTurnEvent::ToolCallFinished {
                        call: first.clone(),
                    },
                    ProviderTurnEvent::TurnFinished {
                        stop_reason: StopReason::ToolCall,
                    },
                ],
                vec![
                    ProviderTurnEvent::ToolCallFinished {
                        call: first.clone(),
                    },
                    ProviderTurnEvent::TurnFinished {
                        stop_reason: StopReason::ToolCall,
                    },
                ],
            ],
            Arc::clone(&requests),
        );
        let catalog = UnifiedToolCatalog::new().with_inline_tool(tool_definition("first"));
        let invoker = ContractTestInvoker::new(1);
        let mut request = AgentTurnRequest::new("model", "run tools");
        request.max_tool_rounds = 1;

        let error = AgentRuntime::new()
            .run_provider_tool_loop(
                &mut provider,
                request,
                &catalog,
                &AllowBatchAuthorization::default(),
                &invoker,
                &RuntimePermissionContext::default(),
                &[],
                ToolExecutionOptions::default(),
                Arc::new(RuntimeStreamEventSink::default()),
                InvocationCapabilities::default(),
                &NoopToolRoundObserver,
                &NoopProviderRoundPlanner,
            )
            .await
            .expect_err("second tool round must exceed the configured limit");

        assert!(matches!(error, RuntimeError::MaxToolRounds(1)));
        assert_eq!(invoker.started.load(Ordering::SeqCst), 1);
        assert_eq!(
            requests
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn preparation_timeout_is_a_per_call_terminal_outcome() {
        let catalog = UnifiedToolCatalog::new().with_inline_tool(tool_definition("blocked"));
        let calls = [ToolCall {
            id: "call".to_string(),
            name: "blocked".to_string(),
            arguments: serde_json::json!({}),
        }];
        let mut rounds = ToolRoundState::new(1);
        let timeout = std::num::NonZeroU64::new(1).expect("one is non-zero");

        let output = AgentRuntime::new()
            .execute_prepared_tool_batch(
                &catalog,
                &AllowBatchAuthorization::default(),
                &BlockingPreparationInvoker,
                &calls,
                &mut rounds,
                &RuntimePermissionContext::default(),
                ToolExecutionOptions {
                    preparation_timeout_ms: timeout,
                    ..ToolExecutionOptions::default()
                },
                &TurnScope::without_events("turn", TurnGeneration::new(1)),
            )
            .await
            .expect("batch orchestration should complete");

        assert!(matches!(
            &output.results[0],
            Err(RuntimeError::ToolPreparationTimeout { tool_name, timeout: actual })
                if tool_name == "blocked" && *actual == Duration::from_millis(timeout.get())
        ));
    }

    #[derive(Debug, Default)]
    struct DirectInvocationHost {
        events: StdMutex<Vec<ScopedTurnEvent>>,
        exchanges: AtomicUsize,
        inputs: AtomicUsize,
        services: AtomicUsize,
        artifacts: AtomicUsize,
    }

    impl TurnEventSink for DirectInvocationHost {
        fn emit(&self, event: ScopedTurnEvent) -> bool {
            self.events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(event);
            true
        }
    }

    impl InvocationExchangeBroker for DirectInvocationHost {
        fn request(
            &self,
            request: ToolExchangeRequest,
        ) -> InvocationCapabilityFuture<'_, ToolExchangeResolution> {
            self.exchanges.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                ToolExchangeResolution::Responded {
                    payload: serde_json::json!({"exchange_id": request.exchange_id}),
                }
            })
        }
    }

    impl InvocationInputRouter for DirectInvocationHost {
        fn receive(
            &self,
            invocation_id: &str,
        ) -> InvocationCapabilityFuture<'_, ToolInvocationInputResolution> {
            self.inputs.fetch_add(1, Ordering::SeqCst);
            let invocation_id = invocation_id.to_string();
            Box::pin(async move {
                ToolInvocationInputResolution::Received {
                    input: ToolInvocationInput {
                        invocation_id,
                        input_id: "input".to_string(),
                        producer_id: "test-host".to_string(),
                        schema: "test.input".to_string(),
                        schema_version: 1,
                        payload: serde_json::json!({"action": "continue"}),
                    },
                }
            })
        }
    }

    impl InvocationServiceRouter for DirectInvocationHost {
        fn invoke(
            &self,
            request: ToolInvocationServiceRequest,
        ) -> InvocationCapabilityFuture<'_, ToolInvocationServiceResolution> {
            self.services.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                ToolInvocationServiceResolution::Responded {
                    payload: serde_json::json!({"operation": request.operation}),
                }
            })
        }
    }

    impl InvocationArtifactSink for DirectInvocationHost {
        fn write(
            &self,
            request: ToolArtifactWriteRequest,
            commit: ArtifactCommitGuard,
        ) -> InvocationCapabilityFuture<'_, ToolArtifactWriteResolution> {
            self.artifacts.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                commit
                    .commit(|| ToolArtifactWriteResolution::Written {
                        artifact_id: request.artifact_id,
                        byte_len: u64::try_from(request.bytes.len()).unwrap_or(u64::MAX),
                        reference: serde_json::json!({"stored": true}),
                    })
                    .unwrap_or(ToolArtifactWriteResolution::Cancelled)
            })
        }
    }

    #[derive(Debug, Default)]
    struct DirectCapabilityInvoker;

    impl ToolInvoker for DirectCapabilityInvoker {
        fn prepare_tool<'a>(
            &'a self,
            _tool: &'a RegisteredTool,
            _request: &'a ToolPreparationRequest,
            scope: &'a PreparationScope,
        ) -> RuntimeFuture<'a, ToolPreparationResponse> {
            Box::pin(async move {
                assert!(scope.accepts_work());
                Ok(ToolPreparationResponse {
                    authorization: Vec::new(),
                    descriptor: serde_json::json!({"prepared": true}),
                })
            })
        }

        fn invoke_tool<'a>(
            &'a self,
            _tool: &'a RegisteredTool,
            invocation: &'a PreparedToolInvocation,
            scope: &'a InvocationScope,
        ) -> RuntimeFuture<'a, ToolInvocationResponse> {
            Box::pin(async move {
                let invocation_id = invocation.invocation.invocation_id.clone();
                assert!(scope.emit_lifecycle(ToolInvocationLifecycleEvent {
                    invocation_id: invocation_id.clone(),
                    sequence: 1,
                    stage: ToolInvocationLifecycleStage::Progress,
                    message: None,
                    metadata: serde_json::Value::Null,
                }));
                assert!(scope.emit_contribution(ToolContributionEvent {
                    invocation_id: invocation_id.clone(),
                    contribution_id: "contribution".to_string(),
                    sequence: 1,
                    producer_id: "direct-tool".to_string(),
                    schema: "test.contribution".to_string(),
                    schema_version: 1,
                    operation: ToolContributionOperation::Upsert,
                    persistence: ToolContributionPersistence::Transient,
                    artifact: None,
                    payload: serde_json::json!({"text": "working"}),
                }));
                assert!(matches!(
                    scope
                        .request_exchange(ToolExchangeRequest {
                            invocation_id: invocation_id.clone(),
                            exchange_id: "exchange".to_string(),
                            producer_id: "direct-tool".to_string(),
                            schema: "test.exchange".to_string(),
                            schema_version: 1,
                            payload: serde_json::json!({"prompt": "continue?"}),
                            response_policy: ToolExchangeResponsePolicy::Required,
                        })
                        .await,
                    ToolExchangeResolution::Responded { .. }
                ));
                assert!(matches!(
                    scope.receive_input().await,
                    ToolInvocationInputResolution::Received { .. }
                ));
                assert!(matches!(
                    scope
                        .invoke_service(ToolInvocationServiceRequest {
                            invocation_id: invocation_id.clone(),
                            request_id: "service".to_string(),
                            route_id: None,
                            interface_id: "test.service/v1".to_string(),
                            operation: "execute".to_string(),
                            payload: serde_json::Value::Null,
                        })
                        .await,
                    ToolInvocationServiceResolution::Responded { .. }
                ));
                assert!(matches!(
                    scope
                        .write_artifact(ToolArtifactWriteRequest {
                            invocation_id: invocation_id.clone(),
                            artifact_id: "artifact".to_string(),
                            content_type: "application/octet-stream".to_string(),
                            bytes: vec![1, 2, 3],
                            metadata: serde_json::Value::Null,
                        })
                        .await,
                    ToolArtifactWriteResolution::Written { .. }
                ));
                assert!(scope.emit_lifecycle(ToolInvocationLifecycleEvent {
                    invocation_id,
                    sequence: 2,
                    stage: ToolInvocationLifecycleStage::Waiting,
                    message: None,
                    metadata: serde_json::Value::Null,
                }));
                Ok(ToolInvocationResponse {
                    output: "direct capability invocation completed".to_string(),
                    is_error: false,
                    content: Vec::new(),
                    full_output: None,
                    result: None,
                })
            })
        }
    }

    #[tokio::test]
    async fn direct_rust_tool_uses_every_neutral_invocation_capability() {
        let host = Arc::new(DirectInvocationHost::default());
        let runtime = AgentRuntime::new();
        let scope = runtime.begin_turn_scope(
            "turn",
            host.clone(),
            InvocationCapabilities::new(host.clone(), host.clone(), host.clone(), host.clone()),
        );
        let catalog = UnifiedToolCatalog::new().with_inline_tool(tool_definition("direct"));
        let calls = [ToolCall {
            id: "call".to_string(),
            name: "direct".to_string(),
            arguments: serde_json::json!({}),
        }];
        let mut rounds = ToolRoundState::new(1);

        let output = runtime
            .execute_prepared_tool_batch(
                &catalog,
                &AllowBatchAuthorization::default(),
                &DirectCapabilityInvoker,
                &calls,
                &mut rounds,
                &RuntimePermissionContext::default(),
                ToolExecutionOptions::default(),
                &scope,
            )
            .await
            .expect("direct invocation should execute");

        assert!(output.results[0].is_ok());
        assert_eq!(host.exchanges.load(Ordering::SeqCst), 1);
        assert_eq!(host.inputs.load(Ordering::SeqCst), 1);
        assert_eq!(host.services.load(Ordering::SeqCst), 1);
        assert_eq!(host.artifacts.load(Ordering::SeqCst), 1);
        let events = host
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(events.len(), 6);
        assert!(matches!(
            events.as_slice(),
            [
                ScopedTurnEvent::InvocationLifecycle(ToolInvocationLifecycleEvent {
                    stage: ToolInvocationLifecycleStage::Started,
                    ..
                }),
                ScopedTurnEvent::InvocationLifecycle(ToolInvocationLifecycleEvent {
                    stage: ToolInvocationLifecycleStage::Progress,
                    ..
                }),
                ScopedTurnEvent::Contribution(_),
                ScopedTurnEvent::InvocationLifecycle(ToolInvocationLifecycleEvent {
                    stage: ToolInvocationLifecycleStage::Waiting,
                    ..
                }),
                ScopedTurnEvent::Runtime(AgentRuntimeEvent::ToolResult(_)),
                ScopedTurnEvent::InvocationLifecycle(ToolInvocationLifecycleEvent {
                    stage: ToolInvocationLifecycleStage::Completed,
                    ..
                })
            ]
        ));
        drop(events);
    }

    #[derive(Debug, Default)]
    struct LifecycleOutcomeInvoker;

    impl ToolInvoker for LifecycleOutcomeInvoker {
        fn prepare_tool<'a>(
            &'a self,
            _tool: &'a RegisteredTool,
            _request: &'a ToolPreparationRequest,
            _scope: &'a PreparationScope,
        ) -> RuntimeFuture<'a, ToolPreparationResponse> {
            Box::pin(async {
                Ok(ToolPreparationResponse {
                    authorization: Vec::new(),
                    descriptor: serde_json::Value::Null,
                })
            })
        }

        fn invoke_tool<'a>(
            &'a self,
            _tool: &'a RegisteredTool,
            invocation: &'a PreparedToolInvocation,
            scope: &'a InvocationScope,
        ) -> RuntimeFuture<'a, ToolInvocationResponse> {
            Box::pin(async move {
                if invocation.invocation.tool_name == "nested-unresolved" {
                    scope.mark_settlement_unresolved();
                }
                match invocation.invocation.tool_name.as_str() {
                    "invoke-error" => Err(RuntimeError::ToolExecution {
                        tool_name: "invoke-error".to_string(),
                        message: "failed".to_string(),
                    }),
                    "reported-error" => Ok(ToolInvocationResponse {
                        output: "reported failure".to_string(),
                        is_error: true,
                        content: Vec::new(),
                        full_output: None,
                        result: None,
                    }),
                    _ => Ok(ToolInvocationResponse {
                        output: "ok".to_string(),
                        is_error: false,
                        content: Vec::new(),
                        full_output: None,
                        result: None,
                    }),
                }
            })
        }
    }

    #[tokio::test]
    async fn returned_nested_unknown_is_not_settlement_proof() {
        let catalog =
            UnifiedToolCatalog::new().with_inline_tool(tool_definition("nested-unresolved"));
        let calls = [ToolCall {
            id: "unknown-call".into(),
            name: "nested-unresolved".into(),
            arguments: serde_json::Value::Null,
        }];
        let mut rounds = ToolRoundState::new(1);
        let output = AgentRuntime::new()
            .execute_prepared_tool_batch(
                &catalog,
                &AllowBatchAuthorization::default(),
                &LifecycleOutcomeInvoker,
                &calls,
                &mut rounds,
                &RuntimePermissionContext::default(),
                ToolExecutionOptions::default(),
                &TurnScope::without_events("turn", TurnGeneration::new(1)),
            )
            .await
            .expect("batch should return");
        assert!(output.results[0].is_ok());
        assert_eq!(output.settlement_at(0), ToolCallSettlement::Unresolved);
        assert_eq!(output.settlement_at(1), ToolCallSettlement::Unresolved);
    }

    #[tokio::test]
    async fn orchestration_emits_exactly_one_started_and_terminal_lifecycle_per_invocation() {
        let host = Arc::new(DirectInvocationHost::default());
        let scope = TurnScope::new("turn", TurnGeneration::new(1), host.clone());
        let catalog = UnifiedToolCatalog::new()
            .with_inline_tool(tool_definition("success"))
            .with_inline_tool(tool_definition("reported-error"))
            .with_inline_tool(tool_definition("invoke-error"));
        let calls = [
            ToolCall {
                id: "success-call".to_string(),
                name: "success".to_string(),
                arguments: serde_json::Value::Null,
            },
            ToolCall {
                id: "reported-error-call".to_string(),
                name: "reported-error".to_string(),
                arguments: serde_json::Value::Null,
            },
            ToolCall {
                id: "invoke-error-call".to_string(),
                name: "invoke-error".to_string(),
                arguments: serde_json::Value::Null,
            },
        ];
        let mut rounds = ToolRoundState::new(1);

        let output = AgentRuntime::new()
            .execute_prepared_tool_batch(
                &catalog,
                &AllowBatchAuthorization::default(),
                &LifecycleOutcomeInvoker,
                &calls,
                &mut rounds,
                &RuntimePermissionContext::default(),
                ToolExecutionOptions::default(),
                &scope,
            )
            .await
            .expect("batch should execute");

        assert!(output.results[0].is_ok());
        assert!(output.results[1].is_ok());
        assert!(output.results[2].is_err());
        let lifecycle = host
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter_map(|event| match event {
                ScopedTurnEvent::InvocationLifecycle(event) => {
                    Some((event.invocation_id.clone(), event.stage))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            lifecycle,
            vec![
                (
                    "success-call".to_string(),
                    ToolInvocationLifecycleStage::Started
                ),
                (
                    "success-call".to_string(),
                    ToolInvocationLifecycleStage::Completed
                ),
                (
                    "reported-error-call".to_string(),
                    ToolInvocationLifecycleStage::Started,
                ),
                (
                    "reported-error-call".to_string(),
                    ToolInvocationLifecycleStage::Failed,
                ),
                (
                    "invoke-error-call".to_string(),
                    ToolInvocationLifecycleStage::Started,
                ),
                (
                    "invoke-error-call".to_string(),
                    ToolInvocationLifecycleStage::Failed,
                ),
            ]
        );
    }

    #[derive(Debug)]
    struct GatedExchangeBroker {
        requests: AtomicUsize,
        permits: tokio::sync::Semaphore,
    }

    impl Default for GatedExchangeBroker {
        fn default() -> Self {
            Self {
                requests: AtomicUsize::new(0),
                permits: tokio::sync::Semaphore::new(0),
            }
        }
    }

    impl InvocationExchangeBroker for GatedExchangeBroker {
        fn request(
            &self,
            request: ToolExchangeRequest,
        ) -> InvocationCapabilityFuture<'_, ToolExchangeResolution> {
            self.requests.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                self.permits
                    .acquire()
                    .await
                    .expect("test semaphore should remain open")
                    .forget();
                ToolExchangeResolution::Responded {
                    payload: serde_json::json!({"exchange_id": request.exchange_id}),
                }
            })
        }
    }

    #[derive(Debug, Default)]
    struct ExchangeWaitingInvoker {
        started: AtomicUsize,
    }

    impl ToolInvoker for ExchangeWaitingInvoker {
        fn prepare_tool<'a>(
            &'a self,
            _tool: &'a RegisteredTool,
            _request: &'a ToolPreparationRequest,
            _scope: &'a PreparationScope,
        ) -> RuntimeFuture<'a, ToolPreparationResponse> {
            Box::pin(async {
                Ok(ToolPreparationResponse {
                    authorization: Vec::new(),
                    descriptor: serde_json::Value::Null,
                })
            })
        }

        fn invoke_tool<'a>(
            &'a self,
            _tool: &'a RegisteredTool,
            invocation: &'a PreparedToolInvocation,
            scope: &'a InvocationScope,
        ) -> RuntimeFuture<'a, ToolInvocationResponse> {
            self.started.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                let resolution = scope
                    .request_exchange(ToolExchangeRequest {
                        invocation_id: invocation.invocation.invocation_id.clone(),
                        exchange_id: "exchange".to_string(),
                        producer_id: "direct-tool".to_string(),
                        schema: "test.exchange".to_string(),
                        schema_version: 1,
                        payload: serde_json::Value::Null,
                        response_policy: ToolExchangeResponsePolicy::Required,
                    })
                    .await;
                if matches!(resolution, ToolExchangeResolution::Cancelled) {
                    return Err(RuntimeError::Cancelled);
                }
                assert!(matches!(
                    resolution,
                    ToolExchangeResolution::Responded { .. }
                ));
                Ok(ToolInvocationResponse {
                    output: invocation.invocation.tool_name.clone(),
                    is_error: false,
                    content: Vec::new(),
                    full_output: None,
                    result: None,
                })
            })
        }
    }

    #[tokio::test]
    async fn exchange_wait_retains_scheduler_concurrency_slot() {
        let broker = Arc::new(GatedExchangeBroker::default());
        let host = Arc::new(DirectInvocationHost::default());
        let invoker = Arc::new(ExchangeWaitingInvoker::default());
        let runtime = Arc::new(AgentRuntime::new());
        let catalog = Arc::new(
            UnifiedToolCatalog::new()
                .with_inline_tool(tool_definition("first"))
                .with_inline_tool(tool_definition("second")),
        );
        let calls = vec![
            ToolCall {
                id: "call-1".to_string(),
                name: "first".to_string(),
                arguments: serde_json::json!({}),
            },
            ToolCall {
                id: "call-2".to_string(),
                name: "second".to_string(),
                arguments: serde_json::json!({}),
            },
        ];
        let scope = runtime.begin_turn_scope(
            "turn",
            Arc::new(RuntimeStreamEventSink::default()),
            InvocationCapabilities::new(broker.clone(), host.clone(), host.clone(), host),
        );
        let task_runtime = runtime.clone();
        let task_catalog = catalog.clone();
        let task_invoker = invoker.clone();
        let task_scope = scope.clone();
        let execution = tokio::spawn(async move {
            let mut rounds = ToolRoundState::new(1);
            task_runtime
                .execute_prepared_tool_batch(
                    task_catalog.as_ref(),
                    &AllowBatchAuthorization::default(),
                    task_invoker.as_ref(),
                    &calls,
                    &mut rounds,
                    &RuntimePermissionContext::default(),
                    ToolExecutionOptions {
                        max_concurrency: Some(std::num::NonZeroUsize::MIN),
                        ..ToolExecutionOptions::default()
                    },
                    &task_scope,
                )
                .await
        });

        wait_for_atomic_value(&invoker.started, 1).await;
        assert_eq!(broker.requests.load(Ordering::SeqCst), 1);
        assert_eq!(invoker.started.load(Ordering::SeqCst), 1);
        broker.permits.add_permits(1);
        wait_for_atomic_value(&invoker.started, 2).await;
        assert_eq!(broker.requests.load(Ordering::SeqCst), 2);
        broker.permits.add_permits(1);

        let output = execution
            .await
            .expect("execution task should not panic")
            .expect("batch should complete");
        assert!(output.results.iter().all(Result::is_ok));
    }

    #[tokio::test]
    async fn cancelling_exchange_wait_terminates_scheduler_without_starting_queued_sibling() {
        let broker = Arc::new(GatedExchangeBroker::default());
        let host = Arc::new(DirectInvocationHost::default());
        let invoker = Arc::new(ExchangeWaitingInvoker::default());
        let runtime = Arc::new(AgentRuntime::new());
        let catalog = Arc::new(
            UnifiedToolCatalog::new()
                .with_inline_tool(tool_definition("first"))
                .with_inline_tool(tool_definition("second")),
        );
        let calls = vec![
            ToolCall {
                id: "call-1".to_string(),
                name: "first".to_string(),
                arguments: serde_json::json!({}),
            },
            ToolCall {
                id: "call-2".to_string(),
                name: "second".to_string(),
                arguments: serde_json::json!({}),
            },
        ];
        let scope = runtime.begin_turn_scope(
            "turn",
            Arc::new(RuntimeStreamEventSink::default()),
            InvocationCapabilities::new(broker.clone(), host.clone(), host.clone(), host),
        );
        let task_runtime = runtime.clone();
        let task_catalog = catalog.clone();
        let task_invoker = invoker.clone();
        let task_scope = scope.clone();
        let execution = tokio::spawn(async move {
            let mut rounds = ToolRoundState::new(1);
            task_runtime
                .execute_prepared_tool_batch(
                    task_catalog.as_ref(),
                    &AllowBatchAuthorization::default(),
                    task_invoker.as_ref(),
                    &calls,
                    &mut rounds,
                    &RuntimePermissionContext::default(),
                    ToolExecutionOptions {
                        max_concurrency: Some(std::num::NonZeroUsize::MIN),
                        ..ToolExecutionOptions::default()
                    },
                    &task_scope,
                )
                .await
        });

        wait_for_atomic_value(&invoker.started, 1).await;
        assert!(runtime.cancel_turn_scope(&scope));
        let output = tokio::time::timeout(Duration::from_secs(1), execution)
            .await
            .expect("cancelled scheduler should terminate")
            .expect("execution task should not panic")
            .expect("batch orchestration should return ordered outcomes");

        assert_eq!(invoker.started.load(Ordering::SeqCst), 1);
        assert_eq!(broker.requests.load(Ordering::SeqCst), 1);
        assert!(
            output
                .results
                .iter()
                .all(|result| matches!(result, Err(RuntimeError::Cancelled)))
        );
    }

    async fn wait_for_atomic_value(value: &AtomicUsize, expected: usize) {
        tokio::time::timeout(Duration::from_secs(1), async {
            while value.load(Ordering::SeqCst) != expected {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("atomic value should reach expected count");
    }

    #[derive(Debug, Default)]
    struct HostContextInvoker {
        observed: std::sync::Mutex<Vec<bcode_tool::ToolHostContextEntry>>,
    }

    impl ToolInvoker for HostContextInvoker {
        fn prepare_tool<'a>(
            &'a self,
            _tool: &'a RegisteredTool,
            request: &'a ToolPreparationRequest,
            scope: &'a PreparationScope,
        ) -> RuntimeFuture<'a, ToolPreparationResponse> {
            assert_eq!(scope.host_context(), request.host_context);
            *self
                .observed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = request.host_context.clone();
            Box::pin(async { Ok(ToolPreparationResponse::default()) })
        }

        fn invoke_tool<'a>(
            &'a self,
            _tool: &'a RegisteredTool,
            invocation: &'a PreparedToolInvocation,
            _scope: &'a InvocationScope,
        ) -> RuntimeFuture<'a, ToolInvocationResponse> {
            Box::pin(async move {
                Ok(ToolInvocationResponse {
                    output: invocation.invocation.tool_name.clone(),
                    is_error: false,
                    content: Vec::new(),
                    full_output: None,
                    result: None,
                })
            })
        }
    }

    #[tokio::test]
    async fn preparation_receives_opaque_host_context_unchanged() {
        let catalog = UnifiedToolCatalog::new().with_inline_tool(tool_definition("first"));
        let calls = [ToolCall {
            id: "call-1".to_string(),
            name: "first".to_string(),
            arguments: serde_json::json!({}),
        }];
        let host_context = [bcode_tool::ToolHostContextEntry {
            schema: "example.host-context".to_string(),
            schema_version: 7,
            payload: serde_json::json!({"opaque": [1, 2, 3]}),
        }];
        let invoker = HostContextInvoker::default();
        let mut rounds = ToolRoundState::new(1);

        let output = AgentRuntime::new()
            .execute_prepared_tool_batch_with_host_context(
                &catalog,
                &AllowBatchAuthorization::default(),
                &invoker,
                &calls,
                &mut rounds,
                &RuntimePermissionContext::default(),
                &host_context,
                ToolExecutionOptions::default(),
                &TurnScope::without_events("turn", TurnGeneration::new(1)),
            )
            .await
            .expect("batch should execute");

        assert_eq!(output.results.len(), 1);
        assert_eq!(
            *invoker
                .observed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            host_context
        );
    }

    #[tokio::test]
    async fn invalid_host_context_is_rejected_before_preparation() {
        let catalog = UnifiedToolCatalog::new().with_inline_tool(tool_definition("first"));
        let calls = [ToolCall {
            id: "call-1".to_string(),
            name: "first".to_string(),
            arguments: serde_json::json!({}),
        }];
        let host_context = [
            bcode_tool::ToolHostContextEntry {
                schema: "example.duplicate".to_string(),
                schema_version: 1,
                payload: serde_json::Value::Null,
            },
            bcode_tool::ToolHostContextEntry {
                schema: "example.duplicate".to_string(),
                schema_version: 1,
                payload: serde_json::Value::Null,
            },
        ];
        let invoker = HostContextInvoker::default();
        let mut rounds = ToolRoundState::new(1);

        let error = AgentRuntime::new()
            .execute_prepared_tool_batch_with_host_context(
                &catalog,
                &AllowBatchAuthorization::default(),
                &invoker,
                &calls,
                &mut rounds,
                &RuntimePermissionContext::default(),
                &host_context,
                ToolExecutionOptions::default(),
                &TurnScope::without_events("turn", TurnGeneration::new(1)),
            )
            .await
            .expect_err("duplicate host context should fail");

        assert!(matches!(
            error,
            RuntimeError::InvalidToolHostContext(message)
                if message.contains("duplicate schema example.duplicate version 1")
        ));
        assert_eq!(rounds.completed_rounds(), 0);
        assert!(
            invoker
                .observed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        );
    }

    #[test]
    fn host_context_validation_enforces_transport_bounds() {
        let entry = |schema: String, schema_version, payload| bcode_tool::ToolHostContextEntry {
            schema,
            schema_version,
            payload,
        };
        let maximum_count = (0..TOOL_HOST_CONTEXT_MAX_ENTRIES)
            .map(|index| entry(format!("example.{index}"), 1, serde_json::Value::Null))
            .collect::<Vec<_>>();
        assert!(validate_tool_host_context(&maximum_count).is_ok());

        let too_many = (0..=TOOL_HOST_CONTEXT_MAX_ENTRIES)
            .map(|index| entry(format!("example.{index}"), 1, serde_json::Value::Null))
            .collect::<Vec<_>>();
        assert!(matches!(
            validate_tool_host_context(&too_many),
            Err(RuntimeError::InvalidToolHostContext(message))
                if message.contains("maximum is 32")
        ));
        assert!(matches!(
            validate_tool_host_context(&[entry(
                "x".repeat(TOOL_HOST_CONTEXT_SCHEMA_MAX_BYTES + 1),
                1,
                serde_json::Value::Null,
            )]),
            Err(RuntimeError::InvalidToolHostContext(message))
                if message.contains("schema identifier")
        ));
        assert!(matches!(
            validate_tool_host_context(&[entry(
                "example.payload".to_string(),
                1,
                serde_json::Value::String("x".repeat(TOOL_HOST_CONTEXT_PAYLOAD_MAX_BYTES)),
            )]),
            Err(RuntimeError::InvalidToolHostContext(message))
                if message.contains("payload")
        ));
        let excessive_total = (0..5)
            .map(|index| {
                entry(
                    format!("example.total.{index}"),
                    1,
                    serde_json::Value::String("x".repeat(60_000)),
                )
            })
            .collect::<Vec<_>>();
        assert!(matches!(
            validate_tool_host_context(&excessive_total),
            Err(RuntimeError::InvalidToolHostContext(message))
                if message.contains("serialized context")
        ));
    }

    #[tokio::test]
    async fn default_concurrency_starts_the_complete_provider_batch() {
        let mut catalog = UnifiedToolCatalog::new();
        let calls = (0..8)
            .map(|index| {
                let name = format!("tool-{index}");
                catalog = std::mem::take(&mut catalog).with_inline_tool(tool_definition(&name));
                ToolCall {
                    id: format!("call-{index}"),
                    name,
                    arguments: serde_json::json!({}),
                }
            })
            .collect::<Vec<_>>();
        let invoker = ContractTestInvoker::new(calls.len());
        let mut rounds = ToolRoundState::new(1);

        AgentRuntime::new()
            .execute_prepared_tool_batch(
                &catalog,
                &AllowBatchAuthorization::default(),
                &invoker,
                &calls,
                &mut rounds,
                &RuntimePermissionContext::default(),
                ToolExecutionOptions::default(),
                &TurnScope::without_events("turn", TurnGeneration::new(12)),
            )
            .await
            .expect("default-unlimited batch should execute");

        assert_eq!(invoker.max_active.load(Ordering::SeqCst), calls.len());
    }

    #[tokio::test]
    async fn neutral_batch_never_exceeds_configured_concurrency() {
        let catalog = UnifiedToolCatalog::new()
            .with_inline_tool(tool_definition("first"))
            .with_inline_tool(tool_definition("second"))
            .with_inline_tool(tool_definition("third"));
        let calls = [
            ToolCall {
                id: "call-1".to_string(),
                name: "first".to_string(),
                arguments: serde_json::json!({}),
            },
            ToolCall {
                id: "call-2".to_string(),
                name: "second".to_string(),
                arguments: serde_json::json!({}),
            },
            ToolCall {
                id: "call-3".to_string(),
                name: "third".to_string(),
                arguments: serde_json::json!({}),
            },
        ];
        let invoker = ContractTestInvoker::new(3);
        let mut rounds = ToolRoundState::new(1);

        AgentRuntime::new()
            .execute_prepared_tool_batch(
                &catalog,
                &AllowBatchAuthorization::default(),
                &invoker,
                &calls,
                &mut rounds,
                &RuntimePermissionContext::default(),
                ToolExecutionOptions {
                    parallel: true,
                    max_concurrency: Some(std::num::NonZeroUsize::new(2).expect("two is non-zero")),
                    ..ToolExecutionOptions::default()
                },
                &TurnScope::without_events("turn", TurnGeneration::new(14)),
            )
            .await
            .expect("batch should execute");

        assert_eq!(invoker.started.load(Ordering::SeqCst), 3);
        assert_eq!(invoker.max_active.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn cancellation_signals_every_active_invoker_handle_and_returns_immediately() {
        let catalog = UnifiedToolCatalog::new()
            .with_inline_tool(tool_definition("first"))
            .with_inline_tool(tool_definition("second"));
        let calls = [
            ToolCall {
                id: "call-1".to_string(),
                name: "first".to_string(),
                arguments: serde_json::json!({}),
            },
            ToolCall {
                id: "call-2".to_string(),
                name: "second".to_string(),
                arguments: serde_json::json!({}),
            },
        ];
        let first = Arc::new(AtomicUsize::new(0));
        let second = Arc::new(AtomicUsize::new(0));
        let invoker = CancellationHandleInvoker {
            started: AtomicUsize::new(0),
            cancellations: BTreeMap::from([
                ("first".to_string(), Arc::clone(&first)),
                ("second".to_string(), Arc::clone(&second)),
            ]),
        };
        let host = Arc::new(DirectInvocationHost::default());
        let scope = TurnScope::new("turn", TurnGeneration::new(13), host.clone());
        let control = scope.control();
        let mut rounds = ToolRoundState::new(1);
        let runtime = AgentRuntime::new();
        let authorization = AllowBatchAuthorization::default();
        let context = RuntimePermissionContext::default();
        let execution = runtime.execute_prepared_tool_batch(
            &catalog,
            &authorization,
            &invoker,
            &calls,
            &mut rounds,
            &context,
            ToolExecutionOptions::default(),
            &scope,
        );
        let cancellation = async {
            while invoker.started.load(Ordering::SeqCst) != 2 {
                tokio::task::yield_now().await;
            }
            assert!(control.begin_cancellation());
            assert_eq!(first.load(Ordering::SeqCst), 1);
            assert_eq!(second.load(Ordering::SeqCst), 1);
        };
        let output = tokio::time::timeout(Duration::from_secs(5), async {
            let (output, ()) = tokio::join!(execution, cancellation);
            output
        })
        .await
        .expect("uncooperative invocations must not exceed bounded settlement")
        .expect("batch orchestration should finish");

        assert_eq!(output.settlement, vec![ToolCallSettlement::Unresolved; 2]);
        assert!(
            output
                .results
                .iter()
                .all(|result| matches!(result, Err(RuntimeError::Cancelled)))
        );
        let lifecycle = host
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter_map(|event| match event {
                ScopedTurnEvent::InvocationLifecycle(event) => {
                    Some((event.invocation_id.clone(), event.stage))
                }
                _ => None,
            })
            .fold(
                BTreeMap::<String, Vec<_>>::new(),
                |mut by_invocation, (id, stage)| {
                    by_invocation.entry(id).or_default().push(stage);
                    by_invocation
                },
            );
        assert_eq!(
            lifecycle,
            BTreeMap::from([
                (
                    "call-1".to_string(),
                    vec![
                        ToolInvocationLifecycleStage::Started,
                        ToolInvocationLifecycleStage::Cancelled,
                    ],
                ),
                (
                    "call-2".to_string(),
                    vec![
                        ToolInvocationLifecycleStage::Started,
                        ToolInvocationLifecycleStage::Cancelled,
                    ],
                ),
            ])
        );
    }

    #[tokio::test]
    async fn parallel_group_cancellation_returns_exactly_one_outcome_per_invocation() {
        let mut catalog = UnifiedToolCatalog::new();
        let mut calls = Vec::new();
        let mut cancellation_counts = BTreeMap::new();
        for index in 0..5 {
            let name = format!("tool-{index}");
            catalog = catalog.with_inline_tool(tool_definition(&name));
            calls.push(ToolCall {
                id: format!("call-{index}"),
                name: name.clone(),
                arguments: serde_json::Value::Null,
            });
            cancellation_counts.insert(name, Arc::new(AtomicUsize::new(0)));
        }
        let invoker = CancellationHandleInvoker {
            started: AtomicUsize::new(0),
            cancellations: cancellation_counts.clone(),
        };
        let scope = TurnScope::without_events("turn", TurnGeneration::new(15));
        let control = scope.control();
        let mut rounds = ToolRoundState::new(1);
        let runtime = AgentRuntime::new();
        let authorization = AllowBatchAuthorization::default();
        let context = RuntimePermissionContext::default();
        let execution = runtime.execute_prepared_tool_batch(
            &catalog,
            &authorization,
            &invoker,
            &calls,
            &mut rounds,
            &context,
            ToolExecutionOptions {
                parallel: true,
                max_concurrency: NonZeroUsize::new(2),
                ..ToolExecutionOptions::default()
            },
            &scope,
        );
        let cancellation = async {
            while invoker.started.load(Ordering::SeqCst) != 2 {
                tokio::task::yield_now().await;
            }
            assert!(control.begin_cancellation());
        };
        let (output, ()) = tokio::join!(execution, cancellation);
        let output = output.expect("cancelled group should return ordered outcomes");

        assert_eq!(invoker.started.load(Ordering::SeqCst), 2);
        assert_eq!(output.results.len(), calls.len());
        assert!(
            output
                .results
                .iter()
                .all(|result| matches!(result, Err(RuntimeError::Cancelled)))
        );
        assert_eq!(cancellation_counts["tool-0"].load(Ordering::SeqCst), 1);
        assert_eq!(cancellation_counts["tool-1"].load(Ordering::SeqCst), 1);
        for index in 2..5 {
            assert_eq!(
                cancellation_counts[&format!("tool-{index}")].load(Ordering::SeqCst),
                0,
                "queued invocation must not activate or receive an active-handle signal"
            );
        }
    }

    #[tokio::test]
    async fn one_provider_batch_declares_parallel_intent_without_domain_conflict_inference() {
        let catalog = UnifiedToolCatalog::new()
            .with_inline_tool(tool_definition("alpha"))
            .with_inline_tool(tool_definition("beta"))
            .with_inline_tool(tool_definition("gamma"));
        let calls = [
            ToolCall {
                id: "call-1".to_string(),
                name: "alpha".to_string(),
                arguments: serde_json::json!({}),
            },
            ToolCall {
                id: "call-2".to_string(),
                name: "beta".to_string(),
                arguments: serde_json::json!({}),
            },
            ToolCall {
                id: "call-3".to_string(),
                name: "gamma".to_string(),
                arguments: serde_json::json!({}),
            },
        ];
        let invoker = BatchOverlapInvoker {
            prepared: AtomicUsize::new(0),
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
        };
        let mut rounds = ToolRoundState::new(1);
        let output = AgentRuntime::new()
            .execute_prepared_tool_batch(
                &catalog,
                &AllowBatchAuthorization::default(),
                &invoker,
                &calls,
                &mut rounds,
                &RuntimePermissionContext::default(),
                ToolExecutionOptions::default(),
                &TurnScope::without_events("turn", TurnGeneration::new(11)),
            )
            .await
            .expect("batch should execute");

        assert_eq!(invoker.max_active.load(Ordering::SeqCst), 3);
        assert_eq!(
            output
                .results
                .iter()
                .map(|result| result
                    .as_ref()
                    .expect("call should succeed")
                    .model_result
                    .call_id
                    .as_str())
                .collect::<Vec<_>>(),
            vec!["call-1", "call-2", "call-3"]
        );
    }

    #[tokio::test]
    async fn sequential_option_prevents_compatible_overlap() {
        let catalog = UnifiedToolCatalog::new()
            .with_inline_tool(tool_definition("first"))
            .with_inline_tool(tool_definition("second"));
        let calls = [
            ToolCall {
                id: "call-1".to_string(),
                name: "first".to_string(),
                arguments: serde_json::json!({}),
            },
            ToolCall {
                id: "call-2".to_string(),
                name: "second".to_string(),
                arguments: serde_json::json!({}),
            },
        ];
        let invoker = ContractTestInvoker::new(2);
        let mut rounds = ToolRoundState::new(1);

        AgentRuntime::new()
            .execute_prepared_tool_batch(
                &catalog,
                &AllowBatchAuthorization::default(),
                &invoker,
                &calls,
                &mut rounds,
                &RuntimePermissionContext::default(),
                ToolExecutionOptions {
                    parallel: false,
                    max_concurrency: Some(
                        std::num::NonZeroUsize::new(8).expect("eight is non-zero"),
                    ),
                    ..ToolExecutionOptions::default()
                },
                &TurnScope::without_events("turn", TurnGeneration::new(12)),
            )
            .await
            .expect("batch should execute");

        assert_eq!(invoker.max_active.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn neutral_batch_keeps_preparation_failure_local_to_one_call() {
        let catalog = UnifiedToolCatalog::new()
            .with_inline_tool(tool_definition("broken"))
            .with_inline_tool(tool_definition("working"));
        let calls = [
            ToolCall {
                id: "call-1".to_string(),
                name: "broken".to_string(),
                arguments: serde_json::json!({}),
            },
            ToolCall {
                id: "call-2".to_string(),
                name: "working".to_string(),
                arguments: serde_json::json!({}),
            },
        ];
        let invoker = SelectivePreparationInvoker {
            fail_name: "broken".to_string(),
            started: AtomicUsize::new(0),
        };
        let mut rounds = ToolRoundState::new(1);
        let output = AgentRuntime::new()
            .execute_prepared_tool_batch(
                &catalog,
                &AllowBatchAuthorization::default(),
                &invoker,
                &calls,
                &mut rounds,
                &RuntimePermissionContext::default(),
                ToolExecutionOptions::default(),
                &TurnScope::without_events("turn", TurnGeneration::new(9)),
            )
            .await
            .expect("batch orchestration should succeed");

        assert!(matches!(
            &output.results[0],
            Err(RuntimeError::ToolPreparation { tool_name, .. }) if tool_name == "broken"
        ));
        assert_eq!(
            output.results[1]
                .as_ref()
                .expect("working sibling should execute")
                .model_result
                .call_id,
            "call-2"
        );
        assert_eq!(invoker.started.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn cancelled_before_permission_dispatch_has_never_dispatched_proof() {
        let catalog = UnifiedToolCatalog::new().with_inline_tool(tool_definition("first"));
        let calls = [ToolCall {
            id: "call-1".into(),
            name: "first".into(),
            arguments: serde_json::Value::Null,
        }];
        let invoker = ContractTestInvoker::new(1);
        let authorization = BlockingAuthorization::default();
        let scope = TurnScope::without_events("turn", TurnGeneration::new(10));
        assert!(scope.control().begin_cancellation());
        let mut rounds = ToolRoundState::new(1);
        let output = AgentRuntime::new()
            .execute_prepared_tool_batch(
                &catalog,
                &authorization,
                &invoker,
                &calls,
                &mut rounds,
                &RuntimePermissionContext::default(),
                ToolExecutionOptions::default(),
                &scope,
            )
            .await
            .expect("cancelled batch returns provenance");
        assert_eq!(authorization.observed.load(Ordering::SeqCst), 0);
        assert_eq!(invoker.started.load(Ordering::SeqCst), 0);
        assert!(matches!(output.results[0], Err(RuntimeError::Cancelled)));
        assert_eq!(output.settlement_at(0), ToolCallSettlement::NeverDispatched);
    }

    #[tokio::test]
    async fn cancellation_during_authorization_starts_no_tools() {
        let catalog = UnifiedToolCatalog::new().with_inline_tool(tool_definition("first"));
        let calls = [ToolCall {
            id: "call-1".to_string(),
            name: "first".to_string(),
            arguments: serde_json::json!({}),
        }];
        let invoker = ContractTestInvoker::new(1);
        let authorization = BlockingAuthorization::default();
        let scope = TurnScope::without_events("turn", TurnGeneration::new(10));
        let control = scope.control();
        let mut rounds = ToolRoundState::new(1);
        let runtime = AgentRuntime::new();
        let context = RuntimePermissionContext::default();
        let execution = runtime.execute_prepared_tool_batch(
            &catalog,
            &authorization,
            &invoker,
            &calls,
            &mut rounds,
            &context,
            ToolExecutionOptions::default(),
            &scope,
        );
        let cancellation = async {
            while authorization.observed.load(Ordering::SeqCst) != 1 {
                tokio::task::yield_now().await;
            }
            assert!(control.begin_cancellation());
        };
        let (output, ()) = tokio::join!(execution, cancellation);
        let output = output.expect("batch orchestration should finish");

        assert_eq!(invoker.started.load(Ordering::SeqCst), 0);
        assert_eq!(output.settlement_at(0), ToolCallSettlement::NeverDispatched);
        assert!(matches!(&output.results[0], Err(RuntimeError::Cancelled)));
    }

    #[tokio::test]
    async fn neutral_batch_waits_for_complete_authorization_before_starting() {
        let catalog = UnifiedToolCatalog::new()
            .with_inline_tool(tool_definition("first"))
            .with_inline_tool(tool_definition("second"));
        let calls = [
            ToolCall {
                id: "call-1".to_string(),
                name: "first".to_string(),
                arguments: serde_json::json!({}),
            },
            ToolCall {
                id: "call-2".to_string(),
                name: "second".to_string(),
                arguments: serde_json::json!({}),
            },
        ];
        let invoker = ContractTestInvoker::new(2);
        let authorization = BlockingAuthorization::default();
        let scope = TurnScope::without_events("turn", TurnGeneration::new(8));
        let mut rounds = ToolRoundState::new(1);
        let runtime = AgentRuntime::new();
        let context = RuntimePermissionContext::default();
        let execution = runtime.execute_prepared_tool_batch(
            &catalog,
            &authorization,
            &invoker,
            &calls,
            &mut rounds,
            &context,
            ToolExecutionOptions::default(),
            &scope,
        );
        let release = async {
            while authorization.observed.load(Ordering::SeqCst) != 2 {
                tokio::task::yield_now().await;
            }
            assert_eq!(invoker.started.load(Ordering::SeqCst), 0);
            authorization.release.notify_one();
        };
        let (output, ()) = tokio::join!(execution, release);

        assert!(output.is_ok());
        assert_eq!(invoker.started.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn neutral_batch_prepares_and_authorizes_before_overlapping_invocations() {
        let catalog = UnifiedToolCatalog::new()
            .with_inline_tool(tool_definition("first"))
            .with_inline_tool(tool_definition("second"));
        let calls = vec![
            ToolCall {
                id: "call-1".to_string(),
                name: "first".to_string(),
                arguments: serde_json::json!({}),
            },
            ToolCall {
                id: "call-2".to_string(),
                name: "second".to_string(),
                arguments: serde_json::json!({}),
            },
        ];
        let invoker = ContractTestInvoker::new(2);
        let authorization = AllowBatchAuthorization::default();
        let scope = TurnScope::without_events("turn", TurnGeneration::new(1));
        let mut rounds = ToolRoundState::new(1);
        let output = AgentRuntime::new()
            .execute_prepared_tool_batch(
                &catalog,
                &authorization,
                &invoker,
                &calls,
                &mut rounds,
                &RuntimePermissionContext::default(),
                ToolExecutionOptions::default(),
                &scope,
            )
            .await
            .expect("batch should execute");

        assert_eq!(authorization.observed.load(Ordering::SeqCst), 2);
        assert_eq!(invoker.max_active.load(Ordering::SeqCst), 2);
        assert_eq!(rounds.completed_rounds(), 1);
        assert_eq!(
            output
                .results
                .iter()
                .map(|result| result
                    .as_ref()
                    .expect("call should succeed")
                    .model_result
                    .call_id
                    .as_str())
                .collect::<Vec<_>>(),
            vec!["call-1", "call-2"]
        );
    }

    #[tokio::test]
    async fn parallel_batch_overlaps_without_per_tool_scheduling_metadata() {
        let catalog = UnifiedToolCatalog::new()
            .with_inline_tool(tool_definition("first"))
            .with_inline_tool(tool_definition("second"));
        let calls = [
            ToolCall {
                id: "call-1".to_string(),
                name: "first".to_string(),
                arguments: serde_json::json!({}),
            },
            ToolCall {
                id: "call-2".to_string(),
                name: "second".to_string(),
                arguments: serde_json::json!({}),
            },
        ];
        let invoker = ContractTestInvoker::new(2);
        let mut rounds = ToolRoundState::new(1);

        AgentRuntime::new()
            .execute_prepared_tool_batch(
                &catalog,
                &AllowBatchAuthorization::default(),
                &invoker,
                &calls,
                &mut rounds,
                &RuntimePermissionContext::default(),
                ToolExecutionOptions::default(),
                &TurnScope::without_events("turn", TurnGeneration::new(2)),
            )
            .await
            .expect("batch should execute");

        assert_eq!(invoker.max_active.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn neutral_batch_cancellation_prevents_queued_start() {
        let catalog = UnifiedToolCatalog::new()
            .with_inline_tool(tool_definition("first"))
            .with_inline_tool(tool_definition("second"));
        let calls = [
            ToolCall {
                id: "call-1".to_string(),
                name: "first".to_string(),
                arguments: serde_json::json!({}),
            },
            ToolCall {
                id: "call-2".to_string(),
                name: "second".to_string(),
                arguments: serde_json::json!({}),
            },
        ];
        let invoker = ContractTestInvoker::new(2);
        let host = Arc::new(DirectInvocationHost::default());
        let scope = TurnScope::new("turn", TurnGeneration::new(3), host.clone());
        let control = scope.control();
        let mut rounds = ToolRoundState::new(1);
        let cancellation = async {
            while invoker.started.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
            assert!(control.begin_cancellation());
        };
        let runtime = AgentRuntime::new();
        let authorization = AllowBatchAuthorization::default();
        let context = RuntimePermissionContext::default();
        let execution = runtime.execute_prepared_tool_batch(
            &catalog,
            &authorization,
            &invoker,
            &calls,
            &mut rounds,
            &context,
            ToolExecutionOptions {
                parallel: true,
                max_concurrency: Some(std::num::NonZeroUsize::new(1).expect("one is non-zero")),
                ..ToolExecutionOptions::default()
            },
            &scope,
        );
        let (output, ()) = tokio::join!(execution, cancellation);
        let output = output.expect("batch orchestration should finish");

        assert_eq!(invoker.started.load(Ordering::SeqCst), 1);
        assert_eq!(
            output.settlement,
            vec![
                ToolCallSettlement::Settled,
                ToolCallSettlement::NeverDispatched
            ]
        );
        assert_eq!(
            invoker.active.load(Ordering::SeqCst),
            0,
            "active work must settle before the batch returns"
        );
        assert_eq!(control.running_cancellation_count(), 1);
        assert_eq!(control.queued_cancellation_count(), 1);
        assert_eq!(control.discarded_normal_event_count(), 0);
        assert!(
            output
                .results
                .iter()
                .all(|result| matches!(result, Err(RuntimeError::Cancelled)))
        );
        let lifecycle = {
            let events = host
                .events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(events.iter().any(|event| matches!(
                event,
                ScopedTurnEvent::InvocationLifecycle(event)
                    if event.stage == ToolInvocationLifecycleStage::Cancelled
                    && event.message.as_deref() == Some("Tool cancelled; final invocation report: called first")
            )));
            events
                .iter()
                .filter_map(|event| match event {
                    ScopedTurnEvent::InvocationLifecycle(event) => {
                        Some((event.invocation_id.clone(), event.stage))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            lifecycle,
            vec![
                ("call-1".to_string(), ToolInvocationLifecycleStage::Started),
                (
                    "call-1".to_string(),
                    ToolInvocationLifecycleStage::Cancelled,
                ),
            ]
        );
    }

    #[tokio::test]
    async fn tool_batch_preserves_order_and_consumes_one_round() {
        let catalog = UnifiedToolCatalog::new()
            .with_inline_tool(tool_definition("first"))
            .with_inline_tool(tool_definition("second"));
        let calls = vec![
            ToolCall {
                id: "call-1".to_string(),
                name: "first".to_string(),
                arguments: serde_json::json!({}),
            },
            ToolCall {
                id: "call-2".to_string(),
                name: "second".to_string(),
                arguments: serde_json::json!({}),
            },
        ];
        let mut rounds = ToolRoundState::new(1);
        let output = execute_fake_batch(
            &AgentRuntime::new(),
            &catalog,
            &AllowAllPolicy,
            &calls,
            &mut rounds,
            ToolExecutionOptions {
                parallel: true,
                max_concurrency: Some(NonZeroUsize::new(2).expect("two is non-zero")),
                ..ToolExecutionOptions::default()
            },
        )
        .await
        .expect("batch should execute");

        assert_eq!(rounds.completed_rounds(), 1);
        assert_eq!(output.results.len(), 2);
        assert_eq!(
            output.results[0]
                .as_ref()
                .expect("first call should succeed")
                .model_result
                .call_id,
            "call-1"
        );
        assert_eq!(
            output.results[1]
                .as_ref()
                .expect("second call should succeed")
                .model_result
                .call_id,
            "call-2"
        );
    }

    #[derive(Default)]
    struct ArgumentRecordingInvoker {
        prepared: std::sync::Mutex<Vec<serde_json::Value>>,
        invoked: std::sync::Mutex<Vec<serde_json::Value>>,
    }

    impl ToolInvoker for ArgumentRecordingInvoker {
        fn prepare_tool<'a>(
            &'a self,
            tool: &'a RegisteredTool,
            request: &'a ToolPreparationRequest,
            scope: &'a PreparationScope,
        ) -> RuntimeFuture<'a, ToolPreparationResponse> {
            self.prepared
                .lock()
                .expect("prepared arguments")
                .push(request.invocation.arguments.clone());
            FakeToolInvoker.prepare_tool(tool, request, scope)
        }

        fn invoke_tool<'a>(
            &'a self,
            tool: &'a RegisteredTool,
            invocation: &'a PreparedToolInvocation,
            scope: &'a InvocationScope,
        ) -> RuntimeFuture<'a, ToolInvocationResponse> {
            self.invoked
                .lock()
                .expect("invoked arguments")
                .push(invocation.invocation.arguments.clone());
            FakeToolInvoker.invoke_tool(tool, invocation, scope)
        }
    }

    #[tokio::test]
    async fn null_for_an_optional_argument_reaches_tools_as_omitted() {
        let catalog = UnifiedToolCatalog::new().with_inline_tool(ToolDefinition {
            name: "create".to_string(),
            description: "test tool".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "required": ["name"],
                "properties": {
                    "name": {"type": "string"},
                    "branch": {"type": "string"},
                    "detach": {"type": "boolean"},
                    "note": {"type": ["string", "null"]}
                }
            }),
        });
        let call = ToolCall {
            id: "call-1".to_string(),
            name: "create".to_string(),
            arguments: serde_json::json!({
                "name": "feature", "branch": null, "detach": null, "note": null
            }),
        };
        let invoker = ArgumentRecordingInvoker::default();
        let authorization = PermissionPolicyAuthorization::new(&AllowAllPolicy);
        let scope = TurnScope::without_events("test-tool-batch", TurnGeneration::new(0));
        let mut rounds = ToolRoundState::new(u32::MAX);

        AgentRuntime::new()
            .execute_prepared_tool_batch(
                &catalog,
                &authorization,
                &invoker,
                std::slice::from_ref(&call),
                &mut rounds,
                &RuntimePermissionContext::default(),
                ToolExecutionOptions::default(),
                &scope,
            )
            .await
            .expect("tool batch")
            .results
            .into_iter()
            .next()
            .expect("single call result")
            .expect("single call should succeed");

        let canonical = serde_json::json!({"name": "feature", "note": null});
        assert_eq!(*invoker.prepared.lock().unwrap(), vec![canonical.clone()]);
        assert_eq!(*invoker.invoked.lock().unwrap(), vec![canonical]);
    }

    #[tokio::test]
    async fn unified_tool_catalog_routes_inline_tool_execution() {
        let catalog = UnifiedToolCatalog::new().with_inline_tool(tool_definition("echo"));
        let call = ToolCall {
            id: "call-1".to_string(),
            name: "echo".to_string(),
            arguments: serde_json::json!({ "text": "hi" }),
        };
        let runtime = AgentRuntime::new();
        let mut rounds = ToolRoundState::new(u32::MAX);
        let output = execute_fake_batch(
            &runtime,
            &catalog,
            &AllowAllPolicy,
            std::slice::from_ref(&call),
            &mut rounds,
            ToolExecutionOptions {
                parallel: false,
                ..ToolExecutionOptions::default()
            },
        )
        .await
        .expect("tool should execute")
        .results
        .into_iter()
        .next()
        .expect("single call result")
        .expect("single call should succeed");

        assert_eq!(output.model_result.call_id, "call-1");
        assert_eq!(output.model_result.output, "called echo");
        assert_eq!(output.model_result.content.len(), 1);
        assert!(matches!(
            output.events.as_slice(),
            [
                AgentRuntimeEvent::ToolCallFinished(call),
                AgentRuntimeEvent::ToolResult(result)
            ] if call.id == "call-1" && result.call_id == "call-1"
        ));
    }

    #[tokio::test]
    async fn tool_round_state_enforces_max_tool_rounds() {
        let catalog = UnifiedToolCatalog::new().with_inline_tool(tool_definition("echo"));
        let call = ToolCall {
            id: "call-1".to_string(),
            name: "echo".to_string(),
            arguments: serde_json::json!({ "text": "hi" }),
        };
        let runtime = AgentRuntime::new();
        let mut rounds = ToolRoundState::new(1);

        execute_fake_batch(
            &runtime,
            &catalog,
            &AllowAllPolicy,
            std::slice::from_ref(&call),
            &mut rounds,
            ToolExecutionOptions {
                parallel: false,
                ..ToolExecutionOptions::default()
            },
        )
        .await
        .expect("first tool round should execute");
        let error = execute_fake_batch(
            &runtime,
            &catalog,
            &AllowAllPolicy,
            std::slice::from_ref(&call),
            &mut rounds,
            ToolExecutionOptions {
                parallel: false,
                ..ToolExecutionOptions::default()
            },
        )
        .await
        .expect_err("second tool round should exceed max");

        assert!(matches!(error, RuntimeError::MaxToolRounds(1)));
    }

    #[tokio::test]
    async fn unified_tool_catalog_preserves_plugin_routing_source() {
        let catalog = UnifiedToolCatalog::new()
            .with_plugin_tool(tool_definition("search"), "synthetic-plugin");
        let tool = catalog
            .find_tool("search")
            .expect("plugin tool should be registered");

        assert!(matches!(
            tool.source,
            ToolSource::Plugin { ref plugin_id } if plugin_id == "synthetic-plugin"
        ));
    }

    #[tokio::test]
    async fn tool_permission_denial_is_actionable() {
        struct DenyPolicy;
        impl PermissionPolicy for DenyPolicy {
            fn evaluate_tool_call<'a>(
                &'a self,
                _request: &'a RuntimePermissionRequest,
            ) -> RuntimeFuture<'a, PermissionDecision> {
                Box::pin(async { Ok(PermissionDecision::Deny("blocked".to_string())) })
            }
        }

        let catalog = UnifiedToolCatalog::new().with_inline_tool(tool_definition("echo"));
        let call = ToolCall {
            id: "call-1".to_string(),
            name: "echo".to_string(),
            arguments: serde_json::json!({}),
        };
        let runtime = AgentRuntime::new();
        let mut rounds = ToolRoundState::new(u32::MAX);
        let error = execute_fake_batch(
            &runtime,
            &catalog,
            &DenyPolicy,
            std::slice::from_ref(&call),
            &mut rounds,
            ToolExecutionOptions {
                parallel: false,
                ..ToolExecutionOptions::default()
            },
        )
        .await
        .expect("batch authorization should complete")
        .results
        .into_iter()
        .next()
        .expect("single call result")
        .expect_err("policy should deny tool");

        assert!(matches!(error, RuntimeError::PermissionDenied(reason) if reason == "blocked"));
    }

    #[tokio::test]
    async fn text_turn_accumulates_provider_deltas() {
        let mut provider = FakeProvider::new([
            ProviderTurnEvent::TextDelta {
                text: "hello".to_string(),
            },
            ProviderTurnEvent::TextDelta {
                text: " world".to_string(),
            },
            ProviderTurnEvent::TurnFinished {
                stop_reason: StopReason::EndTurn,
            },
        ]);
        let runtime = AgentRuntime::new();

        let response = runtime
            .run_text_turn(&mut provider, AgentTurnRequest::new("test-model", "hello"))
            .await
            .expect("turn should finish");

        assert_eq!(response.text, "hello world");
        assert_eq!(response.stop_reason, Some(StopReason::EndTurn));
        assert!(provider.finished);
    }

    #[tokio::test]
    async fn streaming_text_turn_preserves_structured_reasoning_activity() {
        let reasoning_events = [
            bcode_session_models::ReasoningActivityEvent::Started {
                activity_id: "reasoning-1".to_string(),
                order: 0,
            },
            bcode_session_models::ReasoningActivityEvent::PartDelta {
                activity_id: "reasoning-1".to_string(),
                activity_order: 0,
                part_id: "summary-0".to_string(),
                kind: bcode_session_models::ReasoningContentKind::Summary,
                role: bcode_session_models::ReasoningContentRole::Milestone,
                part_order: 0,
                text: "planning".to_string(),
            },
            bcode_session_models::ReasoningActivityEvent::OpaqueObserved {
                activity_id: "reasoning-1".to_string(),
                activity_order: 0,
            },
            bcode_session_models::ReasoningActivityEvent::Finished {
                activity_id: "reasoning-1".to_string(),
                activity_order: 0,
                status: bcode_session_models::ReasoningActivityStatus::Completed,
            },
        ];
        let mut provider_events = reasoning_events
            .iter()
            .cloned()
            .map(|event| ProviderTurnEvent::ReasoningActivity { event })
            .collect::<Vec<_>>();
        provider_events.push(ProviderTurnEvent::TurnFinished {
            stop_reason: StopReason::EndTurn,
        });
        let provider = FakeProvider::new(provider_events);
        let runtime = AgentRuntime::new();
        let mut stream =
            runtime.run_streaming_text_turn(provider, AgentTurnRequest::new("test-model", "hello"));
        let mut observed = Vec::new();
        let mut final_events = None;

        while let Some(item) = stream.next().await {
            match item {
                AgentRuntimeStreamItem::Event(AgentRuntimeEvent::ReasoningActivity(event)) => {
                    observed.push(event);
                }
                AgentRuntimeStreamItem::Finished(response) => final_events = Some(response.events),
                AgentRuntimeStreamItem::Event(_) | AgentRuntimeStreamItem::Error(_) => {}
            }
        }

        assert_eq!(observed, reasoning_events);
        let retained = final_events.expect("final response");
        assert!(reasoning_events.iter().all(|expected| {
            retained.contains(&AgentRuntimeEvent::ReasoningActivity(expected.clone()))
        }));
    }

    #[tokio::test]
    async fn streaming_text_turn_emits_deltas_and_final_response() {
        let provider = FakeProvider::new([
            ProviderTurnEvent::TextDelta {
                text: "hello".to_string(),
            },
            ProviderTurnEvent::ReasoningDelta {
                text: "thinking".to_string(),
            },
            ProviderTurnEvent::TurnFinished {
                stop_reason: StopReason::EndTurn,
            },
        ]);
        let runtime = AgentRuntime::new();
        let mut stream =
            runtime.run_streaming_text_turn(provider, AgentTurnRequest::new("test-model", "hello"));
        let mut text_delta = None;
        let mut reasoning_delta = None;
        let mut final_text = None;

        while let Some(item) = StreamExt::next(&mut stream).await {
            match item {
                AgentRuntimeStreamItem::Event(AgentRuntimeEvent::TextDelta(text)) => {
                    text_delta = Some(text);
                }
                AgentRuntimeStreamItem::Event(AgentRuntimeEvent::ReasoningDelta(text)) => {
                    reasoning_delta = Some(text);
                }
                AgentRuntimeStreamItem::Finished(response) => {
                    final_text = Some(response.text);
                    break;
                }
                AgentRuntimeStreamItem::Error(error) => panic!("unexpected stream error: {error}"),
                AgentRuntimeStreamItem::Event(_) => {}
            }
        }

        assert_eq!(text_delta.as_deref(), Some("hello"));
        assert_eq!(reasoning_delta.as_deref(), Some("thinking"));
        assert_eq!(final_text.as_deref(), Some("hello"));
    }

    #[tokio::test]
    async fn bounded_stream_reports_overflow_without_unbounded_queueing() {
        let provider = FakeProvider::new([
            ProviderTurnEvent::TextDelta {
                text: "hello".to_string(),
            },
            ProviderTurnEvent::TurnFinished {
                stop_reason: StopReason::EndTurn,
            },
        ]);
        let runtime = AgentRuntime::new().with_stream_buffer_capacity(
            NonZeroUsize::new(1).expect("test capacity should be positive"),
        );
        let mut stream =
            runtime.run_streaming_text_turn(provider, AgentTurnRequest::new("test-model", "hello"));

        tokio::task::yield_now().await;

        let first = stream.next().await;
        assert!(matches!(
            first,
            Some(AgentRuntimeStreamItem::Event(
                AgentRuntimeEvent::TurnStarted
            ))
        ));
        let terminal = tokio::time::timeout(Duration::from_millis(100), stream.next())
            .await
            .expect("overflow should terminate the stream");
        assert!(matches!(
            terminal,
            Some(AgentRuntimeStreamItem::Error(
                RuntimeError::StreamBufferFull { capacity: 1 }
            ))
        ));
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn provider_continuation_state_does_not_cross_runtime_public_events() {
        let sentinel = "encrypted-sentinel-do-not-expose";
        let provider = FakeProvider::new([
            ProviderTurnEvent::OriginalUsage {
                original: bcode_session_models::OriginalUsage {
                    provider_id: "provider".into(),
                    api_shape: "responses".into(),
                    reports: vec![bcode_session_models::OriginalUsageReport {
                        source: "usage".into(),
                        usage_json: format!(r#"{{"{sentinel}":42}}"#),
                        confirmed: std::collections::BTreeMap::new(),
                    }],
                    ..Default::default()
                },
            },
            ProviderTurnEvent::ProviderMetadata {
                metadata: bcode_model::ProviderMetadata {
                    key: "provider_state".to_owned(),
                    value: sentinel.to_owned(),
                },
            },
            ProviderTurnEvent::TurnFinished {
                stop_reason: StopReason::EndTurn,
            },
        ]);
        let runtime = AgentRuntime::new();
        let mut stream =
            runtime.run_streaming_text_turn(provider, AgentTurnRequest::new("test-model", "hello"));
        let mut terminal = None;

        while let Some(item) = stream.next().await {
            match item {
                AgentRuntimeStreamItem::Finished(response) => {
                    terminal = Some(response);
                    break;
                }
                AgentRuntimeStreamItem::Error(error) => panic!("unexpected stream error: {error}"),
                AgentRuntimeStreamItem::Event(event) => {
                    assert!(!format!("{event:?}").contains(sentinel));
                    assert!(!matches!(
                        event,
                        AgentRuntimeEvent::ProviderMetadata { ref key, .. }
                            if key == "provider_state"
                    ));
                }
            }
        }

        let terminal = terminal.expect("turn should finish");
        let encoded = serde_json::to_string(&terminal).expect("serialize terminal response");
        assert!(!encoded.contains(sentinel));
        assert!(!encoded.contains("provider_state"));
    }

    #[test]
    fn runtime_provider_metadata_debug_redacts_private_values() {
        let sentinel = "encrypted-sentinel-do-not-log";
        let event = AgentRuntimeEvent::ProviderMetadata {
            key: "provider_state".to_owned(),
            value: sentinel.to_owned(),
        };
        let debug = format!("{event:?}");
        assert!(debug.contains("provider_state"));
        assert!(debug.contains("[REDACTED]"));
        assert!(!debug.contains(sentinel));

        let diagnostic = AgentRuntimeEvent::ProviderMetadata {
            key: "diagnostic.safe".to_owned(),
            value: "visible".to_owned(),
        };
        assert!(format!("{diagnostic:?}").contains("visible"));
    }

    #[tokio::test]
    async fn streaming_text_turn_preserves_provider_metadata_events() {
        let provider = FakeProvider::new([
            ProviderTurnEvent::RequestProjection {
                projection: ProviderRequestProjection {
                    context_representation: None,
                    provider: Some("example-provider".to_string()),
                    ..ProviderRequestProjection::default()
                },
            },
            ProviderTurnEvent::ProviderMetadata {
                metadata: bcode_model::ProviderMetadata {
                    key: "conversation".to_string(),
                    value: "reused".to_string(),
                },
            },
            ProviderTurnEvent::RetryScheduled {
                message: "retrying".to_string(),
                retry_at_unix: 42,
            },
            ProviderTurnEvent::TurnFinished {
                stop_reason: StopReason::EndTurn,
            },
        ]);
        let runtime = AgentRuntime::new();
        let mut stream =
            runtime.run_streaming_text_turn(provider, AgentTurnRequest::new("test-model", "hello"));
        let mut saw_projection = false;
        let mut saw_metadata = false;
        let mut saw_retry = false;

        while let Some(item) = stream.next().await {
            match item {
                AgentRuntimeStreamItem::Event(AgentRuntimeEvent::RequestProjection(projection)) => {
                    saw_projection = projection.provider.as_deref() == Some("example-provider");
                }
                AgentRuntimeStreamItem::Event(AgentRuntimeEvent::ProviderMetadata {
                    key,
                    value,
                }) => {
                    saw_metadata = key == "conversation" && value == "reused";
                }
                AgentRuntimeStreamItem::Event(AgentRuntimeEvent::RetryScheduled {
                    message,
                    retry_at_unix,
                }) => {
                    saw_retry = message == "retrying" && retry_at_unix == 42;
                }
                AgentRuntimeStreamItem::Finished(_) => break,
                AgentRuntimeStreamItem::Error(error) => panic!("unexpected stream error: {error}"),
                AgentRuntimeStreamItem::Event(_) => {}
            }
        }

        assert!(saw_projection);
        assert!(saw_metadata);
        assert!(saw_retry);
    }

    #[tokio::test]
    async fn newer_runtime_text_turn_supersedes_blocked_older_turn() {
        let runtime = AgentRuntime::new();
        let mut first = runtime.run_streaming_text_turn(
            FakeProvider::new([]),
            AgentTurnRequest::new("test-model", "first"),
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
        let mut second = runtime.run_streaming_text_turn(
            FakeProvider::new([ProviderTurnEvent::TurnFinished {
                stop_reason: StopReason::EndTurn,
            }]),
            AgentTurnRequest::new("test-model", "second"),
        );

        let first_terminal = tokio::time::timeout(Duration::from_secs(1), async {
            while let Some(item) = first.next().await {
                if matches!(item, AgentRuntimeStreamItem::Error(RuntimeError::Cancelled)) {
                    return true;
                }
            }
            false
        })
        .await
        .expect("superseded turn should terminate");
        let second_terminal = tokio::time::timeout(Duration::from_secs(1), async {
            while let Some(item) = second.next().await {
                if matches!(item, AgentRuntimeStreamItem::Finished(_)) {
                    return true;
                }
            }
            false
        })
        .await
        .expect("newer turn should complete");

        assert!(first_terminal);
        assert!(second_terminal);
        assert_eq!(runtime.active_turn_generation(), None);
    }

    #[tokio::test]
    async fn streaming_turn_uses_explicit_cancellation_token() {
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        let mut request = AgentTurnRequest::new("test-model", "hello");
        request.cancellation = cancellation;
        let runtime = AgentRuntime::new();
        let mut stream = runtime.run_streaming_text_turn(FakeProvider::new([]), request);

        let mut cancelled = false;
        while let Some(item) = stream.next().await {
            if matches!(item, AgentRuntimeStreamItem::Error(RuntimeError::Cancelled)) {
                cancelled = true;
                break;
            }
        }

        assert!(cancelled);
    }
    #[derive(Debug, Default)]
    struct ProviderLifecycle {
        started: AtomicBool,
        running: AtomicBool,
        turn_count: AtomicUsize,
        cancelled: AtomicBool,
        fail_cancel: AtomicBool,
        fail_finish: AtomicBool,
        panic_start: AtomicUsize,
        panic_cancel: AtomicBool,
        panic_finish: AtomicBool,
        cancel_count: AtomicUsize,
        finish_count: AtomicUsize,
        finished: AtomicBool,
        dropped: AtomicBool,
        release_turn: Notify,
    }

    impl ProviderLifecycle {
        /// End the turn after the provider observed cancellation.
        fn cancelled_turn(&self) -> Result<RunTurnResponse> {
            self.cancelled.store(true, Ordering::Release);
            self.cancel_count.fetch_add(1, Ordering::AcqRel);
            assert!(
                !self.panic_cancel.load(Ordering::Acquire),
                "cancel polling secret"
            );
            if self.fail_cancel.load(Ordering::Acquire) {
                return Err(RuntimeError::ProviderInvocation(
                    "CANCEL_SECRET_SENTINEL".into(),
                ));
            }
            Ok(RunTurnResponse::stopped(StopReason::Cancelled))
        }

        /// End the turn after the provider delivered its terminal event.
        fn finished_turn(&self, stop_reason: StopReason) -> Result<RunTurnResponse> {
            assert!(
                !self.panic_finish.load(Ordering::Acquire),
                "finish polling secret"
            );
            if self.fail_finish.load(Ordering::Acquire) {
                return Err(RuntimeError::ProviderInvocation(
                    "FINISH_SECRET_SENTINEL".into(),
                ));
            }
            Ok(RunTurnResponse::stopped(stop_reason))
        }
    }

    /// Counts a provider turn's end however it ends, including unwinding or being dropped.
    struct LifecycleTurnEnd<'a>(&'a ProviderLifecycle);

    impl Drop for LifecycleTurnEnd<'_> {
        fn drop(&mut self) {
            self.0.finished.store(true, Ordering::Release);
            self.0.finish_count.fetch_add(1, Ordering::AcqRel);
        }
    }

    #[derive(Clone, Copy)]
    enum LifecycleOutcome {
        TurnError,
        Finish,
        Cancelled,
        ProviderError,
        Flood,
        ToolCall,
        Pending,
        Panic,
    }

    struct LifecycleProvider {
        lifecycle: Arc<ProviderLifecycle>,
        outcome: LifecycleOutcome,
    }

    impl Drop for LifecycleProvider {
        fn drop(&mut self) {
            self.lifecycle.dropped.store(true, Ordering::Release);
        }
    }

    impl ModelProviderInvoker for LifecycleProvider {
        fn run_turn<'a>(
            &'a mut self,
            _provider_plugin_id: Option<&'a str>,
            _request: &'a ModelTurnRequest,
            events: ProviderTurnEventSink,
            cancellation: CancellationToken,
        ) -> RuntimeFuture<'a, RunTurnResponse> {
            self.lifecycle.started.store(true, Ordering::Release);
            assert_ne!(
                self.lifecycle.panic_start.load(Ordering::Acquire),
                1,
                "private startup construction payload"
            );
            let outcome = self.outcome;
            Box::pin(async move {
                let lifecycle = &*self.lifecycle;
                assert_ne!(
                    lifecycle.panic_start.load(Ordering::Acquire),
                    2,
                    "private startup polling payload"
                );
                let _end = LifecycleTurnEnd(lifecycle);
                let round = lifecycle.turn_count.fetch_add(1, Ordering::AcqRel);
                lifecycle.running.store(true, Ordering::Release);
                if round == 0 {
                    switchy::unsync::select! {
                        biased;
                        () = cancellation.cancelled() => return lifecycle.cancelled_turn(),
                        () = lifecycle.release_turn.notified() => {},
                    }
                }
                match outcome {
                    LifecycleOutcome::Cancelled => {
                        events.emit(ProviderTurnEvent::Cancelled);
                        lifecycle.finished_turn(StopReason::Cancelled)
                    }
                    LifecycleOutcome::ProviderError => {
                        events.emit(ProviderTurnEvent::Error {
                            error: ProviderError {
                                code: "lifecycle_error".to_string(),
                                category: bcode_model::ProviderErrorCategory::ProviderInternal,
                                message: "provider failed".to_string(),
                                retryable: false,
                                provider_message: None,
                                failure: None,
                                request_id: None,
                                diagnostic_context: BTreeMap::new(),
                                sources: Vec::new(),
                                retry: None,
                            },
                        });
                        cancellation.cancelled().await;
                        lifecycle.cancelled_turn()
                    }
                    LifecycleOutcome::Flood => {
                        for text in ["first", "second"] {
                            events.emit(ProviderTurnEvent::TextDelta {
                                text: text.to_string(),
                            });
                        }
                        events.emit(ProviderTurnEvent::TurnFinished {
                            stop_reason: StopReason::EndTurn,
                        });
                        lifecycle.finished_turn(StopReason::EndTurn)
                    }
                    LifecycleOutcome::ToolCall if round == 0 => {
                        events.emit(ProviderTurnEvent::ToolCallFinished {
                            call: ToolCall {
                                id: "lifecycle-call".to_string(),
                                name: "fails".to_string(),
                                arguments: serde_json::json!({}),
                            },
                        });
                        events.emit(ProviderTurnEvent::TurnFinished {
                            stop_reason: StopReason::ToolCall,
                        });
                        lifecycle.finished_turn(StopReason::ToolCall)
                    }
                    LifecycleOutcome::Finish | LifecycleOutcome::ToolCall => {
                        events.emit(ProviderTurnEvent::TurnFinished {
                            stop_reason: StopReason::EndTurn,
                        });
                        lifecycle.finished_turn(StopReason::EndTurn)
                    }
                    LifecycleOutcome::TurnError => Err(RuntimeError::ProviderInvocation(
                        "temporary polling failure".into(),
                    )),
                    LifecycleOutcome::Panic => panic!("private provider panic payload"),
                    LifecycleOutcome::Pending => {
                        cancellation.cancelled().await;
                        lifecycle.cancelled_turn()
                    }
                }
            })
        }
    }

    #[tokio::test]
    async fn cancellation_panics_still_release_and_preserve_cancellation() {
        for panic in [false, true] {
            let lifecycle = Arc::new(ProviderLifecycle::default());
            lifecycle.panic_cancel.store(panic, Ordering::Release);
            let runtime = AgentRuntime::new();
            let mut stream = runtime.run_streaming_text_turn(
                LifecycleProvider {
                    lifecycle: Arc::clone(&lifecycle),
                    outcome: LifecycleOutcome::Pending,
                },
                AgentTurnRequest::new("model", "cancel"),
            );
            wait_for_flag(&lifecycle.running, "provider running").await;
            stream.cancel();
            tokio::time::timeout(Duration::from_secs(2), async {
                let mut errors = 0;
                while let Some(item) = stream.next().await {
                    match item {
                        AgentRuntimeStreamItem::Error(RuntimeError::Cancelled) => errors += 1,
                        AgentRuntimeStreamItem::Event(_) => {}
                        other => panic!("unexpected cancellation outcome: {other:?}"),
                    }
                }
                assert_eq!(errors, 1);
            })
            .await
            .expect("cleanup terminates");
            assert_eq!(lifecycle.cancel_count.load(Ordering::Acquire), 1);
            assert_eq!(lifecycle.finish_count.load(Ordering::Acquire), 1);
            assert_eq!(runtime.active_turn_generation(), None);
        }
    }

    #[tokio::test]
    async fn provider_error_event_requires_verified_release() {
        for panic_cancel in [false, true] {
            let lifecycle = Arc::new(ProviderLifecycle::default());
            lifecycle
                .panic_cancel
                .store(panic_cancel, Ordering::Release);
            lifecycle.release_turn.notify_one();
            let runtime = AgentRuntime::new();
            let mut provider = LifecycleProvider {
                lifecycle: Arc::clone(&lifecycle),
                outcome: LifecycleOutcome::ProviderError,
            };
            let result = runtime
                .run_text_turn(&mut provider, AgentTurnRequest::new("model", "error"))
                .await;
            if panic_cancel {
                assert!(matches!(
                    result,
                    Err(RuntimeError::ProviderExecutionUnverified(_))
                ));
            } else {
                assert!(matches!(result, Err(RuntimeError::Provider { .. })));
            }
            assert_eq!(lifecycle.cancel_count.load(Ordering::Acquire), 1);
            assert_eq!(lifecycle.finish_count.load(Ordering::Acquire), 1);
            assert_eq!(runtime.active_turn_generation(), None);
        }
    }

    #[tokio::test]
    async fn turn_call_failure_is_terminal_after_release() {
        let lifecycle = Arc::new(ProviderLifecycle::default());
        lifecycle.release_turn.notify_one();
        let runtime = AgentRuntime::new();
        let mut provider = LifecycleProvider {
            lifecycle: Arc::clone(&lifecycle),
            outcome: LifecycleOutcome::TurnError,
        };
        let result = runtime
            .run_text_turn(&mut provider, AgentTurnRequest::new("model", "poll"))
            .await;
        assert!(matches!(result, Err(RuntimeError::ProviderInvocation(_))));
        assert_eq!(lifecycle.cancel_count.load(Ordering::Acquire), 0);
        assert_eq!(lifecycle.finish_count.load(Ordering::Acquire), 1);
        assert_eq!(runtime.active_turn_generation(), None);
    }

    #[tokio::test]
    async fn provider_turn_panic_reports_unverified_release() {
        let lifecycle = Arc::new(ProviderLifecycle::default());
        lifecycle.release_turn.notify_one();
        let runtime = AgentRuntime::new();
        let mut provider = LifecycleProvider {
            lifecycle: Arc::clone(&lifecycle),
            outcome: LifecycleOutcome::Panic,
        };
        let result = runtime
            .run_text_turn(&mut provider, AgentTurnRequest::new("model", "panic"))
            .await;
        assert!(
            matches!(result, Err(RuntimeError::ProviderExecutionUnverified(message))
            if message == "provider turn panicked; resource release is unverified")
        );
        assert_eq!(lifecycle.cancel_count.load(Ordering::Acquire), 0);
        assert_eq!(lifecycle.finish_count.load(Ordering::Acquire), 1);
        assert_eq!(runtime.active_turn_generation(), None);
    }

    #[tokio::test]
    async fn provider_cancelled_event_preserves_outcome_when_finish_panics() {
        let lifecycle = Arc::new(ProviderLifecycle::default());
        lifecycle.panic_finish.store(true, Ordering::Release);
        lifecycle.release_turn.notify_one();
        let runtime = AgentRuntime::new();
        let mut provider = LifecycleProvider {
            lifecycle: Arc::clone(&lifecycle),
            outcome: LifecycleOutcome::Cancelled,
        };
        let result = runtime
            .run_text_turn(&mut provider, AgentTurnRequest::new("model", "cancel"))
            .await;
        assert!(matches!(result, Err(RuntimeError::Cancelled)));
        assert_eq!(lifecycle.finish_count.load(Ordering::Acquire), 1);
        assert_eq!(runtime.active_turn_generation(), None);
    }

    #[tokio::test]
    async fn cancelled_event_on_closed_scope_still_ends_provider_turn() {
        let runtime = AgentRuntime::new();
        let scope = runtime.begin_turn_scope(
            "closed",
            Arc::new(RuntimeStreamEventSink::default()),
            InvocationCapabilities::default(),
        );
        assert!(runtime.cancel_turn_scope(&scope));
        let mut provider = FakeProvider::new([]);
        let model_request = model_turn_request(&AgentTurnRequest::new("model", "closed"), None)
            .expect("model request");
        let mut turn = RunningProviderTurn::start(&mut provider, None, &model_request);
        let mut output = ProviderTurnOutput {
            provider_plugin_id: None,
            scope: &scope,
            start: instant_now(),
            events: Vec::new(),
            text: String::new(),
            usage: None,
            started: true,
        };
        let result = output.apply(&mut turn, ProviderTurnEvent::Cancelled).await;
        assert!(matches!(result, Err(RuntimeError::Cancelled)));
        assert!(
            output.events.is_empty(),
            "closed scope must reject event delivery"
        );
        drop(turn);
        assert!(provider.finished);
        assert!(provider.cancelled);
        // This direct disposition test owns scope release (normally ActiveRuntimeTurn does).
        assert!(scope.control().mark_cancelled());
        assert!(runtime.turns.release_terminal_turn(&scope));
        assert!(runtime.active_turn_generation().is_none());
    }

    #[tokio::test]
    async fn provider_cancellation_survives_finish_error() {
        let lifecycle = Arc::new(ProviderLifecycle::default());
        lifecycle.fail_finish.store(true, Ordering::Release);
        lifecycle.release_turn.notify_one();
        let mut provider = LifecycleProvider {
            lifecycle: Arc::clone(&lifecycle),
            outcome: LifecycleOutcome::Cancelled,
        };
        let runtime = AgentRuntime::new();
        let error = runtime
            .run_text_turn(&mut provider, AgentTurnRequest::new("model", "cancelled"))
            .await
            .expect_err("provider cancellation is terminal");
        assert!(matches!(error, RuntimeError::Cancelled));
        assert_eq!(lifecycle.cancel_count.load(Ordering::Acquire), 0);
        assert_eq!(lifecycle.finish_count.load(Ordering::Acquire), 1);
        assert!(runtime.active_turn_generation().is_none());
    }

    #[tokio::test]
    async fn streaming_provider_cancellation_survives_finish_error() {
        let lifecycle = Arc::new(ProviderLifecycle::default());
        lifecycle.fail_finish.store(true, Ordering::Release);
        lifecycle.release_turn.notify_one();
        let provider = LifecycleProvider {
            lifecycle: Arc::clone(&lifecycle),
            outcome: LifecycleOutcome::Cancelled,
        };
        let runtime = AgentRuntime::new();
        let mut stream = runtime
            .run_streaming_text_turn(provider, AgentTurnRequest::new("model", "cancelled stream"));
        let mut terminal_count = 0;
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(item) = stream.next().await {
                match item {
                    AgentRuntimeStreamItem::Error(RuntimeError::Cancelled) => terminal_count += 1,
                    AgentRuntimeStreamItem::Error(error) => panic!("unexpected error: {error}"),
                    AgentRuntimeStreamItem::Finished(_) => {
                        panic!("cancelled turn must not succeed")
                    }
                    AgentRuntimeStreamItem::Event(_) => {}
                }
            }
        })
        .await
        .expect("cancelled stream closes");
        assert_eq!(terminal_count, 1);
        assert_eq!(lifecycle.cancel_count.load(Ordering::Acquire), 0);
        assert_eq!(lifecycle.finish_count.load(Ordering::Acquire), 1);
        assert!(runtime.active_turn_generation().is_none());
    }

    #[tokio::test]
    async fn cancel_error_after_provider_error_preserves_provider_error() {
        check_cleanup_errors(true, false).await;
    }

    #[tokio::test]
    async fn cancel_panic_reports_unverified_provider_release() {
        check_cleanup_errors(false, true).await;
    }

    #[derive(Clone, Default)]
    struct CleanupLog(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for CleanupLog {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .expect("capture lock")
                .extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn cleanup_diagnostics_omit_provider_error_text() {
        for (fail_cancel, panic_cancel) in [(false, false), (true, false), (false, true)] {
            check_cleanup_diagnostics(fail_cancel, panic_cancel).await;
        }
    }

    async fn check_cleanup_diagnostics(fail_cancel: bool, panic_cancel: bool) {
        use tracing::instrument::WithSubscriber as _;

        let capture = CleanupLog::default();
        let writer = capture.clone();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(move || writer.clone())
            .finish();
        check_cleanup_errors(fail_cancel, panic_cancel)
            .with_subscriber(subscriber)
            .await;
        let text = String::from_utf8(capture.0.lock().expect("capture lock").clone())
            .expect("UTF-8 diagnostics");
        assert_eq!(
            text.matches("bcode.provider_cleanup_failed").count(),
            usize::from(panic_cancel)
        );
        assert_eq!(text.contains("operation=\"cancel\""), panic_cancel);
        assert!(!text.contains("CANCEL_SECRET_SENTINEL"));
        assert!(!text.contains("cancel polling secret"));
    }

    async fn check_cleanup_errors(fail_cancel: bool, panic_cancel: bool) {
        let lifecycle = Arc::new(ProviderLifecycle::default());
        lifecycle.fail_cancel.store(fail_cancel, Ordering::Release);
        lifecycle
            .panic_cancel
            .store(panic_cancel, Ordering::Release);
        lifecycle.release_turn.notify_one();
        let mut provider = LifecycleProvider {
            lifecycle: Arc::clone(&lifecycle),
            outcome: LifecycleOutcome::ProviderError,
        };
        let runtime = AgentRuntime::new();
        let error = runtime
            .run_text_turn(&mut provider, AgentTurnRequest::new("model", "cleanup"))
            .await
            .expect_err("provider error remains terminal");
        if panic_cancel {
            assert!(matches!(
                error,
                RuntimeError::ProviderExecutionUnverified(_)
            ));
        } else {
            assert!(
                matches!(error, RuntimeError::Provider { code, .. } if code == "lifecycle_error")
            );
        }
        assert!(lifecycle.cancelled.load(Ordering::Acquire));
        assert!(lifecycle.finished.load(Ordering::Acquire));
        assert_eq!(lifecycle.cancel_count.load(Ordering::Acquire), 1);
        assert_eq!(lifecycle.finish_count.load(Ordering::Acquire), 1);
        assert!(runtime.active_turn_generation().is_none());
    }

    async fn wait_for_flag(flag: &AtomicBool, message: &str) {
        tokio::time::timeout(Duration::from_millis(100), async {
            while !flag.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{message}"));
    }

    struct FinalizationBlockingProvider {
        lifecycle: Arc<ProviderLifecycle>,
        round: usize,
    }

    impl ModelProviderInvoker for FinalizationBlockingProvider {
        fn run_turn<'a>(
            &'a mut self,
            _provider_plugin_id: Option<&'a str>,
            _request: &'a ModelTurnRequest,
            events: ProviderTurnEventSink,
            cancellation: CancellationToken,
        ) -> RuntimeFuture<'a, RunTurnResponse> {
            self.round = self.round.saturating_add(1);
            self.lifecycle.started.store(true, Ordering::Release);
            Box::pin(async move {
                let _end = LifecycleTurnEnd(&self.lifecycle);
                self.lifecycle.running.store(true, Ordering::Release);
                if self.round == 1 {
                    events.emit(ProviderTurnEvent::TextDelta {
                        text: "work complete".to_string(),
                    });
                    events.emit(ProviderTurnEvent::TurnFinished {
                        stop_reason: StopReason::EndTurn,
                    });
                    return Ok(RunTurnResponse::stopped(StopReason::EndTurn));
                }
                cancellation.cancelled().await;
                self.lifecycle.cancelled_turn()
            })
        }
    }

    fn tool_free_finalization_request(cancellation: CancellationToken) -> AgentTurnRequest {
        let mut request = AgentTurnRequest::new("test-model", "finish structured output");
        request.tools.push(tool_definition("available"));
        request.structured_output = Some(bcode_model::StructuredOutputRequest {
            name: "result".to_string(),
            schema: serde_json::json!({ "type": "object" }),
            strict: true,
        });
        request.structured_output_execution =
            bcode_model::CapabilityExecution::ToolFreeProviderRound;
        request.cancellation = cancellation;
        request
    }

    #[test]
    fn stale_runtime_turn_guard_drop_preserves_new_owner() {
        let runtime = AgentRuntime::new();
        let stale = super::ActiveRuntimeTurn::new(
            runtime.turns.clone(),
            "stale",
            Arc::new(AcceptingEventSink),
            InvocationCapabilities::default(),
        );
        let mut current = super::ActiveRuntimeTurn::new(
            runtime.turns.clone(),
            "current",
            Arc::new(AcceptingEventSink),
            InvocationCapabilities::default(),
        );
        let generation = runtime.active_turn_generation();
        assert!(generation.is_some());
        drop(stale);
        assert_eq!(runtime.active_turn_generation(), generation);
        assert!(
            current.complete(),
            "stale drop must not cancel current scope"
        );
        assert_eq!(runtime.active_turn_generation(), None);
    }

    #[tokio::test]
    async fn cancellation_during_structured_finalization_is_terminal_and_cleans_up() {
        let lifecycle = Arc::new(ProviderLifecycle::default());
        let cancellation = CancellationToken::new();
        let runtime = AgentRuntime::new();
        let mut stream = runtime.run_streaming_provider_tool_loop(
            FinalizationBlockingProvider {
                lifecycle: Arc::clone(&lifecycle),
                round: 0,
            },
            tool_free_finalization_request(cancellation.clone()),
            Arc::new(UnifiedToolCatalog::new().with_inline_tool(tool_definition("available"))),
            Arc::new(AllowBatchAuthorization::default()),
            Arc::new(FakeToolInvoker),
            RuntimePermissionContext::default(),
            Vec::new(),
            ToolExecutionOptions::default(),
            Arc::new(AcceptingEventSink),
            InvocationCapabilities::default(),
            Arc::new(NoopToolRoundObserver),
            Arc::new(NoopProviderRoundPlanner),
        );

        let mut saw_transition = false;
        while let Some(item) = stream.next().await {
            if matches!(
                item,
                AgentLoopStreamItem::Event(ScopedTurnEvent::Runtime(
                    AgentRuntimeEvent::StructuredOutputFinalizationStarted
                ))
            ) {
                saw_transition = true;
                cancellation.cancel();
            }
            if matches!(item, AgentLoopStreamItem::Error(RuntimeError::Cancelled)) {
                break;
            }
        }

        assert!(saw_transition);
        wait_for_flag(
            &lifecycle.cancelled,
            "finalization should cancel provider work",
        )
        .await;
        wait_for_flag(
            &lifecycle.finished,
            "finalization should finish provider cleanup",
        )
        .await;
        assert_eq!(runtime.active_turn_generation(), None);
    }

    #[tokio::test]
    async fn structured_finalization_timeout_is_terminal_and_cleans_up() {
        let lifecycle = Arc::new(ProviderLifecycle::default());
        let runtime = AgentRuntime::new();
        let mut request = tool_free_finalization_request(CancellationToken::new());
        request.timeout = Duration::from_millis(25);
        let mut stream = runtime.run_streaming_provider_tool_loop(
            FinalizationBlockingProvider {
                lifecycle: Arc::clone(&lifecycle),
                round: 0,
            },
            request,
            Arc::new(UnifiedToolCatalog::new().with_inline_tool(tool_definition("available"))),
            Arc::new(AllowBatchAuthorization::default()),
            Arc::new(FakeToolInvoker),
            RuntimePermissionContext::default(),
            Vec::new(),
            ToolExecutionOptions::default(),
            Arc::new(AcceptingEventSink),
            InvocationCapabilities::default(),
            Arc::new(NoopToolRoundObserver),
            Arc::new(NoopProviderRoundPlanner),
        );

        let mut terminal = None;
        while let Some(item) = stream.next().await {
            if matches!(item, AgentLoopStreamItem::Error(_)) {
                terminal = Some(item);
            }
        }

        assert!(matches!(
            terminal,
            Some(AgentLoopStreamItem::Error(RuntimeError::Timeout { .. }))
        ));
        wait_for_flag(
            &lifecycle.cancelled,
            "timed-out finalization should cancel provider",
        )
        .await;
        wait_for_flag(
            &lifecycle.finished,
            "timed-out finalization should finish provider",
        )
        .await;
        assert_eq!(runtime.active_turn_generation(), None);
    }

    struct UnresponsiveProvider;

    impl ModelProviderInvoker for UnresponsiveProvider {
        fn run_turn<'a>(
            &'a mut self,
            _provider_plugin_id: Option<&'a str>,
            _request: &'a ModelTurnRequest,
            _events: ProviderTurnEventSink,
            _cancellation: CancellationToken,
        ) -> RuntimeFuture<'a, RunTurnResponse> {
            // Ignores its cancellation token; only dropping the turn future stops it.
            Box::pin(std::future::pending())
        }
    }

    #[tokio::test]
    async fn cancellation_interrupts_blocked_provider_turn() {
        let cancellation = CancellationToken::new();
        let mut request = AgentTurnRequest::new("test-model", "hello");
        request.cancellation = cancellation.clone();
        let runtime = AgentRuntime::new();
        let mut stream = runtime.run_streaming_text_turn(UnresponsiveProvider, request);

        cancellation.cancel();
        // The provider ignores its token, so the runtime drops it after the settlement grace.
        let cancelled = tokio::time::timeout(PROVIDER_SETTLEMENT_GRACE * 2, async {
            while let Some(item) = stream.next().await {
                if matches!(item, AgentRuntimeStreamItem::Error(RuntimeError::Cancelled)) {
                    return true;
                }
            }
            false
        })
        .await
        .expect("cancellation should interrupt a blocked provider turn");

        assert!(cancelled);
    }

    #[derive(Debug)]
    struct FailingLifecycleToolInvoker;

    impl ToolInvoker for FailingLifecycleToolInvoker {
        fn prepare_tool<'a>(
            &'a self,
            _tool: &'a RegisteredTool,
            _request: &'a ToolPreparationRequest,
            _scope: &'a PreparationScope,
        ) -> RuntimeFuture<'a, ToolPreparationResponse> {
            Box::pin(async {
                Ok(ToolPreparationResponse {
                    authorization: Vec::new(),
                    descriptor: serde_json::Value::Null,
                })
            })
        }

        fn invoke_tool<'a>(
            &'a self,
            _tool: &'a RegisteredTool,
            _invocation: &'a PreparedToolInvocation,
            _scope: &'a InvocationScope,
        ) -> RuntimeFuture<'a, ToolInvocationResponse> {
            Box::pin(async {
                Err(RuntimeError::ToolExecution {
                    tool_name: "fails".to_string(),
                    message: "synthetic tool failure".to_string(),
                })
            })
        }
    }

    #[tokio::test]
    async fn slow_consumer_overflow_cleans_provider_task_and_active_turn() {
        let lifecycle = Arc::new(ProviderLifecycle::default());
        let runtime = AgentRuntime::new().with_stream_buffer_capacity(
            NonZeroUsize::new(1).expect("test capacity should be positive"),
        );
        let mut stream = runtime.run_streaming_text_turn(
            LifecycleProvider {
                lifecycle: Arc::clone(&lifecycle),
                outcome: LifecycleOutcome::Flood,
            },
            AgentTurnRequest::new("test-model", "hello"),
        );
        wait_for_flag(
            &lifecycle.running,
            "provider should enter polling before overflow",
        )
        .await;
        lifecycle.release_turn.notify_one();
        wait_for_flag(
            &lifecycle.dropped,
            "provider task should terminate after overflow",
        )
        .await;

        let mut terminal = None;
        while let Some(item) = stream.next().await {
            if matches!(item, AgentRuntimeStreamItem::Error(_)) {
                terminal = Some(item);
            }
        }

        assert!(matches!(
            terminal,
            Some(AgentRuntimeStreamItem::Error(
                RuntimeError::StreamBufferFull { capacity: 1 }
            ))
        ));
        assert!(lifecycle.finished.load(Ordering::Acquire));
        assert_eq!(runtime.active_turn_generation(), None);
    }

    #[tokio::test]
    async fn streaming_tool_failure_is_model_visible_and_releases_runtime_scope() {
        let lifecycle = Arc::new(ProviderLifecycle::default());
        let runtime = AgentRuntime::new();
        let mut request = AgentTurnRequest::new("test-model", "hello");
        request.tools.push(tool_definition("fails"));
        let catalog =
            Arc::new(UnifiedToolCatalog::new().with_inline_tool(tool_definition("fails")));
        let mut stream = runtime.run_streaming_provider_tool_loop(
            LifecycleProvider {
                lifecycle: Arc::clone(&lifecycle),
                outcome: LifecycleOutcome::ToolCall,
            },
            request,
            catalog,
            Arc::new(AllowBatchAuthorization::default()),
            Arc::new(FailingLifecycleToolInvoker),
            RuntimePermissionContext::default(),
            Vec::new(),
            ToolExecutionOptions::default(),
            Arc::new(AcceptingEventSink),
            InvocationCapabilities::default(),
            Arc::new(NoopToolRoundObserver),
            Arc::new(NoopProviderRoundPlanner),
        );
        wait_for_flag(
            &lifecycle.running,
            "provider should enter polling before tool failure",
        )
        .await;
        lifecycle.release_turn.notify_one();

        let mut saw_tool_error = false;
        let mut terminal = None;
        while let Some(item) = stream.next().await {
            match item {
                AgentLoopStreamItem::Event(ScopedTurnEvent::Runtime(
                    AgentRuntimeEvent::ToolResult(result),
                )) if result.is_error => saw_tool_error = true,
                AgentLoopStreamItem::Finished(_) | AgentLoopStreamItem::Error(_) => {
                    terminal = Some(item);
                }
                AgentLoopStreamItem::Event(_) => {}
            }
        }
        wait_for_flag(
            &lifecycle.dropped,
            "provider task should terminate after tool failure",
        )
        .await;

        assert!(saw_tool_error);
        assert!(matches!(terminal, Some(AgentLoopStreamItem::Finished(_))));
        assert!(lifecycle.finished.load(Ordering::Acquire));
        assert_eq!(runtime.active_turn_generation(), None);
    }

    #[tokio::test]
    async fn normal_stream_completion_finishes_and_releases_provider_turn() {
        let lifecycle = Arc::new(ProviderLifecycle::default());
        let runtime = AgentRuntime::new();
        let mut stream = runtime.run_streaming_text_turn(
            LifecycleProvider {
                lifecycle: Arc::clone(&lifecycle),
                outcome: LifecycleOutcome::Finish,
            },
            AgentTurnRequest::new("test-model", "hello"),
        );
        wait_for_flag(
            &lifecycle.running,
            "provider should enter polling before completion",
        )
        .await;
        lifecycle.release_turn.notify_one();

        let mut terminals = Vec::new();
        while let Some(item) = stream.next().await {
            if matches!(
                item,
                AgentRuntimeStreamItem::Finished(_) | AgentRuntimeStreamItem::Error(_)
            ) {
                terminals.push(item);
            }
        }
        wait_for_flag(
            &lifecycle.dropped,
            "provider task should terminate after completion",
        )
        .await;

        assert_eq!(terminals.len(), 1);
        assert!(matches!(
            terminals.first(),
            Some(AgentRuntimeStreamItem::Finished(_))
        ));
        assert!(!lifecycle.cancelled.load(Ordering::Acquire));
        assert!(lifecycle.finished.load(Ordering::Acquire));
        assert_eq!(runtime.active_turn_generation(), None);
    }

    #[tokio::test]
    async fn provider_stream_failure_cancels_finishes_and_releases_turn() {
        let lifecycle = Arc::new(ProviderLifecycle::default());
        let runtime = AgentRuntime::new();
        let mut stream = runtime.run_streaming_text_turn(
            LifecycleProvider {
                lifecycle: Arc::clone(&lifecycle),
                outcome: LifecycleOutcome::ProviderError,
            },
            AgentTurnRequest::new("test-model", "hello"),
        );
        wait_for_flag(
            &lifecycle.running,
            "provider should enter polling before failure",
        )
        .await;
        lifecycle.release_turn.notify_one();

        let mut terminal = None;
        while let Some(item) = stream.next().await {
            if matches!(item, AgentRuntimeStreamItem::Error(_)) {
                terminal = Some(item);
            }
        }
        wait_for_flag(
            &lifecycle.dropped,
            "provider task should terminate after failure",
        )
        .await;

        assert!(matches!(
            terminal,
            Some(AgentRuntimeStreamItem::Error(RuntimeError::Provider { .. }))
        ));
        assert!(lifecycle.cancelled.load(Ordering::Acquire));
        assert!(lifecycle.finished.load(Ordering::Acquire));
        assert_eq!(runtime.active_turn_generation(), None);
    }

    #[tokio::test]
    async fn stream_timeout_cancels_finishes_and_releases_provider_turn() {
        let lifecycle = Arc::new(ProviderLifecycle::default());
        let runtime = AgentRuntime::new();
        let mut request = AgentTurnRequest::new("test-model", "hello");
        request.timeout = Duration::from_millis(20);
        let mut stream = runtime.run_streaming_text_turn(
            LifecycleProvider {
                lifecycle: Arc::clone(&lifecycle),
                outcome: LifecycleOutcome::Pending,
            },
            request,
        );

        let mut terminal = None;
        while let Some(item) = stream.next().await {
            if matches!(item, AgentRuntimeStreamItem::Error(_)) {
                terminal = Some(item);
            }
        }
        wait_for_flag(
            &lifecycle.dropped,
            "provider task should terminate after timeout",
        )
        .await;

        assert!(matches!(
            terminal,
            Some(AgentRuntimeStreamItem::Error(RuntimeError::Timeout { .. }))
        ));
        assert!(lifecycle.cancelled.load(Ordering::Acquire));
        assert!(lifecycle.finished.load(Ordering::Acquire));
        assert_eq!(runtime.active_turn_generation(), None);
    }

    #[tokio::test]
    async fn explicit_stream_cancel_preserves_terminal_observation() {
        let lifecycle = Arc::new(ProviderLifecycle::default());
        let runtime = AgentRuntime::new();
        let mut stream = runtime.run_streaming_text_turn(
            LifecycleProvider {
                lifecycle: Arc::clone(&lifecycle),
                outcome: LifecycleOutcome::Pending,
            },
            AgentTurnRequest::new("test-model", "hello"),
        );
        wait_for_flag(&lifecycle.running, "provider should enter polling").await;
        stream.cancel();
        stream.cancel();
        let terminals = tokio::time::timeout(Duration::from_secs(2), async {
            let mut terminals = 0;
            while let Some(item) = stream.next().await {
                match item {
                    AgentRuntimeStreamItem::Error(RuntimeError::Cancelled) => terminals += 1,
                    AgentRuntimeStreamItem::Event(_) => {}
                    other => panic!("unexpected outcome: {other:?}"),
                }
            }
            terminals
        })
        .await
        .expect("cancelled stream terminates");
        assert_eq!(terminals, 1);
        wait_for_flag(&lifecycle.dropped, "provider task should terminate").await;
        assert!(lifecycle.cancelled.load(Ordering::Acquire));
        assert!(lifecycle.finished.load(Ordering::Acquire));
        assert_eq!(runtime.active_turn_generation(), None);
    }

    #[tokio::test]
    async fn panicking_stream_worker_publishes_one_sanitized_terminal() {
        let lifecycle = Arc::new(ProviderLifecycle::default());
        lifecycle.release_turn.notify_one();
        let runtime = AgentRuntime::new();
        let mut stream = runtime.run_streaming_text_turn(
            LifecycleProvider {
                lifecycle: Arc::clone(&lifecycle),
                outcome: LifecycleOutcome::Panic,
            },
            AgentTurnRequest::new("model", "hello"),
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            let mut errors = 0;
            while let Some(item) = stream.next().await {
                assert_eq!(errors, 0, "terminal error must be last");
                match item {
                    AgentRuntimeStreamItem::Error(RuntimeError::ProviderExecutionUnverified(
                        message,
                    )) => {
                        assert_eq!(
                            message,
                            "provider turn panicked; resource release is unverified"
                        );
                        errors += 1;
                    }
                    AgentRuntimeStreamItem::Event(_) => {}
                    other => panic!("unexpected stream item: {other:?}"),
                }
            }
            assert_eq!(errors, 1);
        })
        .await
        .expect("interrupted stream terminates");
        assert!(lifecycle.dropped.load(Ordering::Acquire));
        assert_eq!(runtime.active_turn_generation(), None);
        stream.cancel();
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn panicking_loop_worker_publishes_terminal_before_channel_closure() {
        let lifecycle = Arc::new(ProviderLifecycle::default());
        lifecycle.release_turn.notify_one();
        let runtime = AgentRuntime::new();
        let mut stream = runtime.run_streaming_provider_tool_loop(
            LifecycleProvider {
                lifecycle: Arc::clone(&lifecycle),
                outcome: LifecycleOutcome::Panic,
            },
            AgentTurnRequest::new("model", "hello"),
            Arc::new(UnifiedToolCatalog::new()),
            Arc::new(AllowBatchAuthorization::default()),
            Arc::new(FailingLifecycleToolInvoker),
            RuntimePermissionContext::default(),
            Vec::new(),
            ToolExecutionOptions::default(),
            Arc::new(AcceptingEventSink),
            InvocationCapabilities::default(),
            Arc::new(NoopToolRoundObserver),
            Arc::new(NoopProviderRoundPlanner),
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            let mut errors = 0;
            while let Some(item) = stream.next().await {
                assert_eq!(errors, 0, "terminal error must be last");
                match item {
                    AgentLoopStreamItem::Error(RuntimeError::ProviderExecutionUnverified(
                        message,
                    )) => {
                        assert_eq!(
                            message,
                            "provider turn panicked; resource release is unverified"
                        );
                        errors += 1;
                    }
                    AgentLoopStreamItem::Event(_) => {}
                    other => panic!("unexpected loop item: {other:?}"),
                }
            }
            assert_eq!(errors, 1);
        })
        .await
        .expect("interrupted loop terminates");
        assert!(lifecycle.dropped.load(Ordering::Acquire));
        assert_eq!(runtime.active_turn_generation(), None);
        stream.cancel();
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn unpolled_stream_worker_release_preserves_existing_terminal() {
        for existing in [false, true] {
            let (sender, mut receiver) = mpsc::channel(1);
            let terminal = Arc::new(Mutex::new(existing.then_some(7)));
            let lifecycle = Arc::new(StreamLifecycle::new(CancellationToken::new()));
            let worker = StreamWorker {
                _sender: sender,
                terminal: Arc::clone(&terminal),
                lifecycle: Arc::clone(&lifecycle),
                interrupted: Some(9),
            };
            let future = async move { worker.complete(11) };
            drop(future);
            assert_eq!(receiver.recv().await, None);
            assert_eq!(take_terminal(&terminal), Some(if existing { 7 } else { 9 }));
            assert!(take_terminal(&terminal).is_none());
            assert!(lifecycle.cancellation.is_cancelled());
            assert!(lifecycle.completed.load(Ordering::Acquire));
        }
    }

    #[tokio::test]
    async fn early_stream_drop_cleans_active_provider_turn_and_task() {
        let lifecycle = Arc::new(ProviderLifecycle::default());
        let runtime = AgentRuntime::new();
        let stream = runtime.run_streaming_text_turn(
            LifecycleProvider {
                lifecycle: Arc::clone(&lifecycle),
                outcome: LifecycleOutcome::Pending,
            },
            AgentTurnRequest::new("test-model", "hello"),
        );
        wait_for_flag(
            &lifecycle.running,
            "provider should enter polling before drop",
        )
        .await;

        drop(stream);

        wait_for_flag(
            &lifecycle.dropped,
            "provider task should terminate after drop",
        )
        .await;
        assert!(lifecycle.started.load(Ordering::Acquire));
        assert!(lifecycle.running.load(Ordering::Acquire));
        assert!(lifecycle.cancelled.load(Ordering::Acquire));
        assert!(lifecycle.finished.load(Ordering::Acquire));
        assert_eq!(runtime.active_turn_generation(), None);
    }

    #[tokio::test]
    async fn cancellation_completion_race_has_one_terminal_and_cleans_provider() {
        let lifecycle = Arc::new(ProviderLifecycle::default());
        let cancellation = CancellationToken::new();
        let mut request = AgentTurnRequest::new("test-model", "hello");
        request.cancellation = cancellation.clone();
        let runtime = AgentRuntime::new();
        let mut stream = runtime.run_streaming_text_turn(
            LifecycleProvider {
                lifecycle: Arc::clone(&lifecycle),
                outcome: LifecycleOutcome::Finish,
            },
            request,
        );
        wait_for_flag(
            &lifecycle.running,
            "provider should enter polling before cancellation race",
        )
        .await;

        cancellation.cancel();
        lifecycle.release_turn.notify_one();

        let mut terminals = Vec::new();
        while let Some(item) = stream.next().await {
            if matches!(
                item,
                AgentRuntimeStreamItem::Finished(_) | AgentRuntimeStreamItem::Error(_)
            ) {
                terminals.push(item);
            }
        }
        wait_for_flag(
            &lifecycle.dropped,
            "provider task should terminate after cancellation race",
        )
        .await;

        assert_eq!(terminals.len(), 1);
        assert!(matches!(
            terminals.first(),
            Some(AgentRuntimeStreamItem::Error(RuntimeError::Cancelled))
        ));
        assert!(lifecycle.cancelled.load(Ordering::Acquire));
        assert!(lifecycle.finished.load(Ordering::Acquire));
        assert_eq!(runtime.active_turn_generation(), None);
    }

    #[tokio::test]
    async fn dropping_stream_cancels_blocked_provider_poll() {
        let cancellation = CancellationToken::new();
        let mut request = AgentTurnRequest::new("test-model", "hello");
        request.cancellation = cancellation.clone();
        let runtime = AgentRuntime::new();
        let stream = runtime.run_streaming_text_turn(UnresponsiveProvider, request);

        drop(stream);

        tokio::time::timeout(Duration::from_millis(100), cancellation.cancelled())
            .await
            .expect("dropping the stream should request turn cancellation");
        assert!(cancellation.is_cancelled());
    }

    #[tokio::test]
    async fn dropping_completed_stream_does_not_cancel_request_token() {
        let cancellation = CancellationToken::new();
        let mut request = AgentTurnRequest::new("test-model", "hello");
        request.cancellation = cancellation.clone();
        let runtime = AgentRuntime::new();
        let mut stream = runtime.run_streaming_text_turn(
            FakeProvider::new([ProviderTurnEvent::TurnFinished {
                stop_reason: StopReason::EndTurn,
            }]),
            request,
        );

        while let Some(item) = stream.next().await {
            if matches!(item, AgentRuntimeStreamItem::Finished(_)) {
                break;
            }
        }
        drop(stream);

        assert!(!cancellation.is_cancelled());
    }
}

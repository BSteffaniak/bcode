//! Ergonomic in-process provider extension boundary.

use crate::{CancellationToken, ModelProviderInvoker, ProviderTurnEventSink, RuntimeFuture};
use bcode_model::{
    ModelTurnRequest, ProviderError, ProviderErrorCategory, ProviderTurnEvent, RunTurnResponse,
    StopReason,
};
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

/// Boxed future returned by an [`InProcessModelProvider`].
pub type InProcessProviderFuture<'a> = Pin<
    Box<
        dyn Future<Output = std::result::Result<InProcessProviderOutcome, ProviderError>>
            + Send
            + 'a,
    >,
>;

/// Result of one in-process provider round.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InProcessProviderOutcome {
    /// The model produced a complete assistant response.
    EndTurn,
    /// The model produced one or more complete tool calls.
    ToolCall,
    /// Generation stopped at the provider's output-token limit.
    MaxTokens,
    /// Generation stopped at a configured/provider stop sequence.
    StopSequence,
}

impl InProcessProviderOutcome {
    const fn stop_reason(self) -> StopReason {
        match self {
            Self::EndTurn => StopReason::EndTurn,
            Self::ToolCall => StopReason::ToolCall,
            Self::MaxTokens => StopReason::MaxTokens,
            Self::StopSequence => StopReason::StopSequence,
        }
    }
}

/// Context supplied to one in-process provider round.
#[derive(Debug, Clone)]
pub struct InProcessProviderContext {
    events: InProcessProviderEventSink,
    cancellation: CancellationToken,
}

impl InProcessProviderContext {
    /// Return the ordered event sink for this round.
    #[must_use]
    pub const fn events(&self) -> &InProcessProviderEventSink {
        &self.events
    }

    /// Return the originating observation context for explicit child-task propagation.
    /// This does not enable capture or confer execution authority.
    // Option is already must-use; repository policy forbids redundant must-use attributes.
    #[allow(clippy::must_use_candidate)]
    pub fn capture_context(&self) -> Option<bcode_xray::CaptureContext> {
        self.events.state.capture.clone()
    }

    /// Return cancellation state for the complete provider round.
    #[must_use]
    pub const fn cancellation(&self) -> &CancellationToken {
        &self.cancellation
    }
}

/// Cloneable ordered event sink for an in-process provider round.
#[derive(Debug, Clone)]
pub struct InProcessProviderEventSink {
    state: Arc<InProcessTurnState>,
}

impl InProcessProviderEventSink {
    /// Emit one normalized nonterminal provider event.
    ///
    /// Lifecycle events are adapter-owned. Providers must return an
    /// [`InProcessProviderOutcome`] or `ProviderError` instead of emitting `TurnStarted`,
    /// `TurnFinished`, `Cancelled`, or `Error` directly.
    ///
    /// # Errors
    ///
    /// Returns an error when the event is adapter-owned, the turn is terminal, the
    /// configured event-count capacity is exhausted, or the event exceeds the byte
    /// limit or cannot be encoded.
    pub fn emit(&self, event: ProviderTurnEvent) -> Result<(), InProcessProviderEmitError> {
        if is_adapter_owned_event(&event) {
            return Err(InProcessProviderEmitError::AdapterOwnedEvent);
        }
        self.state.push_nonterminal(event)
    }
}

/// Error returned while emitting an in-process provider event.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InProcessProviderEmitError {
    /// The event is owned by [`InProcessModelProviderAdapter`].
    #[error("provider lifecycle events are owned by the in-process adapter")]
    AdapterOwnedEvent,
    /// The event queue or encoded event size reached its configured limit; the turn is terminated.
    #[error("in-process provider event buffer is full")]
    BufferFull,
    /// The provider round has already reached a terminal state.
    #[error("in-process provider turn is already finished")]
    TurnFinished,
}

/// Minimal extension trait for application-defined in-process model providers.
///
/// Implementations receive the complete provider-neutral request, emit normalized nonterminal
/// events, and return one normal stop outcome or a structured provider error. The adapter owns the
/// polling lifecycle, cancellation races, and cleanup required by [`ModelProviderInvoker`].
pub trait InProcessModelProvider: Send + Sync + 'static {
    /// Run one provider round.
    ///
    /// # Errors
    ///
    /// The future returns a [`ProviderError`] when the round fails; the adapter delivers it as
    /// the turn's error event.
    fn run_turn(
        &self,
        request: ModelTurnRequest,
        context: InProcessProviderContext,
    ) -> InProcessProviderFuture<'_>;
}

/// Adapt an [`InProcessModelProvider`] to the canonical [`ModelProviderInvoker`] boundary.
///
/// Each turn runs inline inside [`ModelProviderInvoker::run_turn`]: provider events are queued
/// in a bounded buffer and forwarded in order to the runtime's sink while the provider future
/// is polled, and dropping or cancelling the turn drops the provider future.
#[derive(Debug)]
pub struct InProcessModelProviderAdapter<P> {
    provider: P,
    closed: bool,
    event_capacity: std::num::NonZeroUsize,
    event_byte_limit: std::num::NonZeroUsize,
}

impl<P> InProcessModelProviderAdapter<P>
where
    P: InProcessModelProvider,
{
    /// Create an adapter around an application-defined provider.
    #[must_use]
    pub const fn new(provider: P) -> Self {
        Self {
            provider,
            closed: false,
            event_capacity: const { std::num::NonZeroUsize::new(1024).unwrap() },
            event_byte_limit: const { std::num::NonZeroUsize::new(1024 * 1024).unwrap() },
        }
    }

    /// Limit events queued between the provider and the runtime for subsequent turns.
    ///
    /// Defaults to 1024 events. Events are forwarded whenever the turn is polled, so this bounds
    /// output a provider emits without yielding. Two additional slots are reserved for terminal
    /// error/cancellation and finish events. Overflow terminates the turn rather than silently
    /// dropping output. This limits event count, not payload bytes.
    #[must_use]
    pub const fn with_event_capacity(mut self, capacity: std::num::NonZeroUsize) -> Self {
        self.event_capacity = capacity;
        self
    }

    /// Limit the JSON-encoded size of each subsequently emitted provider event.
    ///
    /// Defaults to one MiB. Size checking does not allocate an encoded copy.
    /// Oversized or unencodable events fail the turn without retaining the payload.
    /// Returned provider errors are also checked; oversized errors are replaced
    /// with a fixed non-retryable diagnostic. Adapter-owned lifecycle events and
    /// fixed diagnostics are exempt so even tiny limits permit terminal delivery.
    /// This bounds accepted event representations, not provider-side allocations.
    #[must_use]
    pub const fn with_event_byte_limit(mut self, limit: std::num::NonZeroUsize) -> Self {
        self.event_byte_limit = limit;
        self
    }

    /// Close admission; subsequent turns are rejected.
    ///
    /// Turns run inline in [`ModelProviderInvoker::run_turn`], which borrows the adapter
    /// mutably, so no admitted turn can outlive its call and release is already acknowledged.
    /// The budget is therefore never consumed.
    ///
    /// # Errors
    /// Never fails; the signature matches [`ModelProviderInvoker::shutdown`].
    pub fn shutdown(&mut self, _budget: std::time::Duration) -> RuntimeFuture<'_, ()> {
        self.shutdown_wait()
    }

    /// Close admission and acknowledge release without a timer.
    ///
    /// Admission closes on call, even if the returned future is never polled.
    ///
    /// # Errors
    /// Never fails; the signature matches [`ModelProviderInvoker::shutdown_wait`].
    pub fn shutdown_wait(&mut self) -> RuntimeFuture<'_, ()> {
        self.closed = true;
        Box::pin(async { Ok(()) })
    }
}

/// Owns one inline turn's state; dropping it terminalizes the turn and cancels its context.
struct InProcessTurnGuard(Arc<InProcessTurnState>);

impl Drop for InProcessTurnGuard {
    fn drop(&mut self) {
        // Retained sinks must reject late events, and provider work the application spawned
        // observes cancellation through its retained context.
        self.0.finish_cancelled();
        self.0.cancellation.cancel();
        if let Some(capture) = &self.0.capture {
            capture.emit("provider", "worker_released", serde_json::json!({}), false);
        }
    }
}

enum InProcessTurnWake {
    Cancelled,
    Queued,
    Provider(Box<std::thread::Result<Result<InProcessProviderOutcome, ProviderError>>>),
}

impl<P> ModelProviderInvoker for InProcessModelProviderAdapter<P>
where
    P: InProcessModelProvider,
{
    fn shutdown_wait(&mut self) -> RuntimeFuture<'_, ()> {
        Self::shutdown_wait(self)
    }

    fn shutdown(&mut self, budget: std::time::Duration) -> RuntimeFuture<'_, ()> {
        Self::shutdown(self, budget)
    }

    fn run_turn<'a>(
        &'a mut self,
        _provider_plugin_id: Option<&'a str>,
        request: &'a ModelTurnRequest,
        events: ProviderTurnEventSink,
        cancellation: CancellationToken,
    ) -> RuntimeFuture<'a, RunTurnResponse> {
        Box::pin(async move {
            use futures::FutureExt as _;
            if self.closed {
                let error = in_process_provider_error(
                    "in_process_admission_closed",
                    ProviderErrorCategory::ProviderInternal,
                    "in-process provider admission is closed",
                );
                return Err(crate::RuntimeError::Provider {
                    code: error.code.clone(),
                    message: error.message.clone(),
                    error: Box::new(error),
                });
            }
            let state = Arc::new(InProcessTurnState {
                capacity: self.event_capacity.get(),
                byte_limit: self.event_byte_limit.get(),
                capture: bcode_xray::CaptureContext::current(),
                ..InProcessTurnState::new()
            });
            let _guard = InProcessTurnGuard(Arc::clone(&state));
            state.push(ProviderTurnEvent::TurnStarted);
            let capture = state.capture.clone();
            state.observe_request_started(request);
            let context = InProcessProviderContext {
                events: InProcessProviderEventSink {
                    state: Arc::clone(&state),
                },
                cancellation: state.cancellation.clone(),
            };
            let provider = &self.provider;
            let execution = async move {
                let execution = std::panic::AssertUnwindSafe(async {
                    provider.run_turn(request.clone(), context).await
                })
                .catch_unwind();
                if let Some(capture) = capture {
                    capture.scope(execution).await
                } else {
                    execution.await
                }
            };
            let mut execution = Some(Box::pin(execution));
            loop {
                for event in state.drain() {
                    let stop_reason = match &event {
                        ProviderTurnEvent::TurnFinished { stop_reason } => Some(*stop_reason),
                        _ => None,
                    };
                    if !events.emit(event) {
                        // The consumer abandoned the turn; stop the provider.
                        return Ok(RunTurnResponse::stopped(StopReason::Cancelled));
                    }
                    if stop_reason.is_some() {
                        return Ok(RunTurnResponse {
                            stop_reason,
                            ..RunTurnResponse::default()
                        });
                    }
                }
                let Some(running) = execution.as_mut() else {
                    // Every provider outcome queues a terminal event, so this is unreachable;
                    // still end the turn explicitly rather than waiting forever.
                    state.finish_cancelled();
                    continue;
                };
                let wake = switchy::unsync::select! {
                    biased;
                    () = cancellation.cancelled() => InProcessTurnWake::Cancelled,
                    () = state.queued.notified() => InProcessTurnWake::Queued,
                    result = running => InProcessTurnWake::Provider(Box::new(result)),
                };
                match wake {
                    InProcessTurnWake::Cancelled => {
                        state.cancel_requested();
                        execution = None;
                    }
                    InProcessTurnWake::Queued => {}
                    InProcessTurnWake::Provider(result) => {
                        execution = None;
                        state.finish_outcome(*result);
                    }
                }
            }
        })
    }
}

impl<P> From<P> for InProcessModelProviderAdapter<P>
where
    P: InProcessModelProvider,
{
    fn from(provider: P) -> Self {
        Self::new(provider)
    }
}

struct InProcessTurnState {
    capacity: usize,
    byte_limit: usize,
    events: Mutex<VecDeque<ProviderTurnEvent>>,
    queued: Notify,
    cancellation: CancellationToken,
    terminal: AtomicBool,
    capture: Option<bcode_xray::CaptureContext>,
}

impl std::fmt::Debug for InProcessTurnState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InProcessTurnState")
            .field("capacity", &self.capacity)
            .field("byte_limit", &self.byte_limit)
            .field("terminal", &self.terminal.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod diagnostic_tests {
    use super::*;
    use bcode_xray::{XRAY_SCHEMA_VERSION, XrayCorrelation, XrayHub, XrayObserveRequest};

    #[test]
    fn terminal_state_does_not_reopen_or_double_report_usage() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let hub = XrayHub::default();
                let mut observer = hub
                    .observe(XrayObserveRequest {
                        schema_version: XRAY_SCHEMA_VERSION,
                        session_id: "session".into(),
                        deep_capture: true,
                    })
                    .unwrap();
                let state = InProcessTurnState {
                    capture: Some(hub.context(XrayCorrelation {
                        session_id: "session".into(),
                        turn_id: Some("turn".into()),
                        attempt_id: Some("attempt".into()),
                        ..XrayCorrelation::default()
                    })),
                    ..InProcessTurnState::new()
                };
                let usage = ProviderTurnEvent::Usage {
                    usage: bcode_model::TokenUsage {
                        input_tokens: Some(11),
                        output_tokens: Some(2),
                        ..Default::default()
                    },
                };
                state.push_nonterminal(usage.clone()).unwrap();
                state.finish(StopReason::EndTurn);
                state.finish(StopReason::Error);
                assert_eq!(
                    state.push_nonterminal(usage.clone()),
                    Err(InProcessProviderEmitError::TurnFinished)
                );
                let events = state.drain();
                assert_eq!(events.len(), 2);
                assert_eq!(events[0], usage);
                assert_eq!(
                    events[1],
                    ProviderTurnEvent::TurnFinished {
                        stop_reason: StopReason::EndTurn
                    }
                );
                observer.finalize().unwrap();
                assert_eq!(observer.recv().await.unwrap().event.name, "ready");
                let usage_event = observer.recv().await.unwrap().event;
                assert_eq!(usage_event.name, "usage");
                assert_eq!(usage_event.data["input_tokens"], 11);
                assert_eq!(
                    usage_event.correlation.attempt_id.as_deref(),
                    Some("attempt")
                );
                assert_eq!(observer.recv().await.unwrap().event.name, "turn_finished");
                assert_eq!(observer.recv().await.unwrap().event.name, "finalized");
            });
    }

    #[test]
    fn shallow_stream_observation_excludes_text_content() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let hub = XrayHub::default();
                let mut observer = hub
                    .observe(XrayObserveRequest {
                        schema_version: XRAY_SCHEMA_VERSION,
                        session_id: "session".into(),
                        deep_capture: false,
                    })
                    .unwrap();
                let state = InProcessTurnState {
                    capture: Some(hub.context(XrayCorrelation {
                        session_id: "session".into(),
                        ..XrayCorrelation::default()
                    })),
                    ..InProcessTurnState::new()
                };
                state
                    .push_nonterminal(ProviderTurnEvent::TextDelta {
                        text: "sensitive body".into(),
                    })
                    .unwrap();
                observer.finalize().unwrap();
                assert_eq!(observer.recv().await.unwrap().event.name, "ready");
                let event = observer.recv().await.unwrap().event;
                assert_eq!(event.name, "stream_event");
                assert_eq!(event.data, serde_json::json!({}));
                assert!(!event.sensitive);
                assert_eq!(observer.recv().await.unwrap().event.name, "finalized");
            });
    }
}

struct EventSizeBudget(usize);

impl std::io::Write for EventSizeBudget {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self
            .0
            .checked_sub(bytes.len())
            .ok_or_else(|| std::io::Error::other("provider event exceeds size budget"))?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl InProcessTurnState {
    fn observe_request_started(&self, request: &ModelTurnRequest) {
        if let Some(capture) = &self.capture {
            capture.emit(
                "provider",
                "request_started",
                serde_json::json!({
                    "message_count": request.messages.len(),
                    "tool_count": request.tools.len(),
                    "surface": "in_process",
                }),
                false,
            );
        }
    }

    /// Terminalize the turn because the runtime cancelled it, and cancel the provider context.
    fn cancel_requested(&self) {
        if let Some(capture) = &self.capture {
            capture.emit(
                "provider",
                "cancellation_requested",
                serde_json::json!({}),
                false,
            );
        }
        self.finish_cancelled();
        self.cancellation.cancel();
    }

    /// Terminalize the turn from the provider future's outcome.
    fn finish_outcome(
        &self,
        result: std::thread::Result<Result<InProcessProviderOutcome, ProviderError>>,
    ) {
        match result {
            Ok(Ok(outcome)) => self.finish(outcome.stop_reason()),
            Ok(Err(error)) => self.finish_error(error),
            // No panic payload crosses the provider boundary.
            Err(_) => self.finish_error(in_process_provider_error(
                "in_process_worker_stopped",
                ProviderErrorCategory::ProviderInternal,
                "in-process provider worker stopped before completing its turn",
            )),
        }
    }

    fn new() -> Self {
        Self {
            capacity: 1024,
            byte_limit: 1024 * 1024,
            events: Mutex::new(VecDeque::new()),
            queued: Notify::new(),
            cancellation: CancellationToken::new(),
            terminal: AtomicBool::new(false),
            capture: None,
        }
    }

    fn observe(&self, event: &ProviderTurnEvent) {
        let Some(capture) = &self.capture else { return };
        if !capture.capture_active() {
            return;
        }
        // Do not serialize arbitrary errors, metadata, or provider-private content here.
        let (name, data) = match event {
            ProviderTurnEvent::TurnStarted => ("turn_started", serde_json::json!({})),
            ProviderTurnEvent::TurnFinished { stop_reason } => (
                "turn_finished",
                serde_json::json!({ "stop_reason": stop_reason }),
            ),
            ProviderTurnEvent::Cancelled => ("cancelled", serde_json::json!({})),
            ProviderTurnEvent::Error { error } => {
                ("error", serde_json::json!({ "category": error.category }))
            }
            ProviderTurnEvent::Usage { usage } => (
                "usage",
                serde_json::json!({
                    "input_tokens": usage.input_tokens,
                    "output_tokens": usage.output_tokens,
                    "total_tokens": usage.total_tokens,
                    "cached_input_tokens": usage.cached_input_tokens,
                    "cache_write_input_tokens": usage.cache_write_input_tokens,
                    "reasoning_tokens": usage.reasoning_tokens,
                    "semantics": "final_cumulative_per_request",
                }),
            ),
            ProviderTurnEvent::RetryScheduled { retry_at_unix, .. } => (
                "retry_scheduled",
                serde_json::json!({ "retry_at_unix": retry_at_unix }),
            ),
            ProviderTurnEvent::Output { .. }
            | ProviderTurnEvent::TextDelta { .. }
            | ProviderTurnEvent::ReasoningDelta { .. }
            | ProviderTurnEvent::ReasoningActivity { .. }
            | ProviderTurnEvent::ToolCallStarted { .. }
            | ProviderTurnEvent::ToolCallDelta { .. }
            | ProviderTurnEvent::ToolCallFinished { .. } => {
                capture.emit("provider", "stream_event", serde_json::json!({}), false);
                if capture.deep_capture_active() {
                    let encoded = serde_json::to_writer(EventSizeBudget(16 * 1024), event)
                        .ok()
                        .and_then(|()| serde_json::to_value(event).ok());
                    if let Some(data) = encoded {
                        capture.emit("provider", "normalized_stream_event", data, true);
                    } else {
                        capture.emit(
                            "provider",
                            "payload_omitted",
                            serde_json::json!({
                                "event": "normalized_stream_event",
                                "reason": "encoding_failed_or_budget_exceeded",
                                "max_bytes": 16 * 1024,
                                "complete": false,
                            }),
                            false,
                        );
                    }
                }
                return;
            }
            _ => return,
        };
        capture.emit("provider", name, data, false);
    }

    fn push(&self, event: ProviderTurnEvent) {
        self.observe(&event);
        self.events
            .lock()
            .expect("in-process provider event lock should not be poisoned")
            .push_back(event);
    }

    fn push_nonterminal(&self, event: ProviderTurnEvent) -> Result<(), InProcessProviderEmitError> {
        let mut events = self
            .events
            .lock()
            .expect("in-process provider event lock should not be poisoned");
        if self.terminal.load(Ordering::Acquire) {
            drop(events);
            return Err(InProcessProviderEmitError::TurnFinished);
        }
        let invalid_size = serde_json::to_writer(EventSizeBudget(self.byte_limit), &event).is_err();
        if events.len() >= self.capacity || invalid_size {
            if self.begin_finish() {
                events.extend([
                    ProviderTurnEvent::Error {
                        error: in_process_provider_error(
                            "in_process_buffer_full",
                            ProviderErrorCategory::ProviderInternal,
                            "in-process provider event buffer is full",
                        ),
                    },
                    ProviderTurnEvent::TurnFinished {
                        stop_reason: StopReason::Error,
                    },
                ]);
            }
            drop(events);
            self.queued.notify_one();
            self.cancellation.cancel();
            return Err(InProcessProviderEmitError::BufferFull);
        }
        self.observe(&event);
        events.push_back(event);
        drop(events);
        self.queued.notify_one();
        Ok(())
    }

    fn drain(&self) -> Vec<ProviderTurnEvent> {
        self.events
            .lock()
            .expect("in-process provider event lock should not be poisoned")
            .drain(..)
            .collect()
    }

    fn begin_finish(&self) -> bool {
        self.terminal
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    fn finish_events<const N: usize>(&self, terminal_events: [ProviderTurnEvent; N]) {
        let mut events = self
            .events
            .lock()
            .expect("in-process provider event lock should not be poisoned");
        if self.begin_finish() {
            for event in &terminal_events {
                self.observe(event);
            }
            events.extend(terminal_events);
            drop(events);
            self.queued.notify_one();
        }
    }

    fn finish(&self, stop_reason: StopReason) {
        self.finish_events([ProviderTurnEvent::TurnFinished { stop_reason }]);
    }

    fn finish_error(&self, error: ProviderError) {
        let event = ProviderTurnEvent::Error { error };
        let event = if serde_json::to_writer(EventSizeBudget(self.byte_limit), &event).is_ok() {
            event
        } else {
            ProviderTurnEvent::Error {
                error: in_process_provider_error(
                    "in_process_error_too_large",
                    ProviderErrorCategory::ProviderInternal,
                    "in-process provider error exceeds the event size limit",
                ),
            }
        };
        self.finish_events([
            event,
            ProviderTurnEvent::TurnFinished {
                stop_reason: StopReason::Error,
            },
        ]);
    }

    fn finish_cancelled(&self) {
        self.finish_events([
            ProviderTurnEvent::Cancelled,
            ProviderTurnEvent::TurnFinished {
                stop_reason: StopReason::Cancelled,
            },
        ]);
    }
}

const fn is_adapter_owned_event(event: &ProviderTurnEvent) -> bool {
    matches!(
        event,
        ProviderTurnEvent::TurnStarted
            | ProviderTurnEvent::TurnFinished { .. }
            | ProviderTurnEvent::Cancelled
            | ProviderTurnEvent::Error { .. }
    )
}

/// Construct a non-retryable in-process provider error.
#[must_use]
pub fn in_process_provider_error(
    code: impl Into<String>,
    category: ProviderErrorCategory,
    message: impl Into<String>,
) -> ProviderError {
    ProviderError {
        code: code.into(),
        category,
        message: message.into(),
        retryable: false,
        provider_message: None,
        failure: None,
        request_id: None,
        diagnostic_context: std::collections::BTreeMap::new(),
        sources: Vec::new(),
        retry: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AgentRuntime, AgentTurnRequest, RuntimeError};
    use bcode_model::{TokenUsage, ToolCall};
    use std::sync::atomic::AtomicU64;
    use std::time::Duration;

    #[derive(Debug)]
    struct EchoProvider;

    impl InProcessModelProvider for EchoProvider {
        fn run_turn(
            &self,
            _request: ModelTurnRequest,
            context: InProcessProviderContext,
        ) -> InProcessProviderFuture<'_> {
            Box::pin(async move {
                context
                    .events()
                    .emit(ProviderTurnEvent::TextDelta {
                        text: "hello from custom provider".to_string(),
                    })
                    .expect("emit text");
                context
                    .events()
                    .emit(ProviderTurnEvent::Usage {
                        usage: TokenUsage {
                            input_tokens: Some(2),
                            output_tokens: Some(4),
                            total_tokens: Some(6),
                            ..TokenUsage::default()
                        },
                    })
                    .expect("emit usage");
                Ok(InProcessProviderOutcome::EndTurn)
            })
        }
    }

    #[tokio::test]
    async fn event_overflow_is_terminal_and_worker_is_released() {
        let mut provider = InProcessModelProviderAdapter::new(EchoProvider)
            .with_event_capacity(std::num::NonZeroUsize::new(1).unwrap());
        let error = AgentRuntime::new()
            .run_text_turn(&mut provider, AgentTurnRequest::new("model", "overflow"))
            .await
            .expect_err("producer exceeds queue capacity");
        let RuntimeError::ProviderAfterOutput(error) = error else {
            panic!("overflow after output must prevent retry");
        };
        assert!(matches!(*error, RuntimeError::Provider { code, .. }
            if code == "in_process_buffer_full"));
    }

    #[tokio::test]
    async fn boxed_provider_shutdown_delegates_and_rejects_new_turns() {
        let mut provider: Box<dyn ModelProviderInvoker> =
            Box::new(InProcessModelProviderAdapter::new(EchoProvider));
        provider.shutdown(Duration::from_secs(1)).await.unwrap();
        let error = AgentRuntime::new()
            .run_text_turn(&mut provider, AgentTurnRequest::new("model", "closed"))
            .await
            .expect_err("boxed shutdown closes admission");
        assert!(matches!(error, RuntimeError::Provider { code, error, .. }
            if code == "in_process_admission_closed" && !error.retryable));
    }

    /// Drive one adapter turn directly, collecting every pushed event.
    async fn drive_turn<P: InProcessModelProvider>(
        adapter: &mut InProcessModelProviderAdapter<P>,
        cancellation: CancellationToken,
    ) -> (crate::Result<RunTurnResponse>, Vec<ProviderTurnEvent>) {
        let request = model_request("direct");
        let (sink, mut receiver) = ProviderTurnEventSink::channel();
        let result = adapter.run_turn(None, &request, sink, cancellation).await;
        let mut events = Vec::new();
        while let Some(event) = receiver.try_recv() {
            events.push(event);
        }
        (result, events)
    }

    #[tokio::test]
    async fn run_turn_pushes_ordered_events_and_returns_stop_reason() {
        let mut adapter = InProcessModelProviderAdapter::new(EchoProvider);
        let (result, events) = drive_turn(&mut adapter, CancellationToken::new()).await;
        assert_eq!(result.expect("turn").stop_reason, Some(StopReason::EndTurn));
        assert!(matches!(
            events.as_slice(),
            [
                ProviderTurnEvent::TurnStarted,
                ProviderTurnEvent::TextDelta { .. },
                ProviderTurnEvent::Usage { .. },
                ProviderTurnEvent::TurnFinished {
                    stop_reason: StopReason::EndTurn
                }
            ]
        ));
    }

    #[tokio::test]
    async fn shutdown_closes_admission_on_call() {
        let mut provider: Box<dyn ModelProviderInvoker> =
            Box::new(InProcessModelProviderAdapter::new(EchoProvider));
        drop(provider.shutdown_wait());
        let request = model_request("closed");
        let (sink, _receiver) = ProviderTurnEventSink::channel();
        assert!(
            provider
                .run_turn(None, &request, sink, CancellationToken::new())
                .await
                .is_err()
        );
        provider.shutdown_wait().await.unwrap();
        provider.shutdown(Duration::ZERO).await.unwrap();
    }

    #[test]
    fn turn_guard_cancels_retained_context_and_terminalizes_once() {
        let state = Arc::new(InProcessTurnState::new());
        let cancellation = state.cancellation.clone();
        drop(InProcessTurnGuard(Arc::clone(&state)));
        assert!(cancellation.is_cancelled());
        assert!(matches!(
            state.drain().as_slice(),
            [
                ProviderTurnEvent::Cancelled,
                ProviderTurnEvent::TurnFinished {
                    stop_reason: StopReason::Cancelled
                }
            ]
        ));
        drop(InProcessTurnGuard(Arc::clone(&state)));
        assert_eq!(state.drain(), [] as [ProviderTurnEvent; 0]);
    }

    #[tokio::test]
    async fn cancelling_turn_drops_provider_future_resource() {
        let started = Arc::new(AtomicBool::new(false));
        let released = Arc::new(AtomicBool::new(false));
        let mut adapter = InProcessModelProviderAdapter::new(ResourceProvider {
            started: Arc::clone(&started),
            released: Arc::clone(&released),
        });
        let cancellation = CancellationToken::new();
        let request = model_request("resource");
        let (sink, mut receiver) = ProviderTurnEventSink::channel();
        let mut turn = adapter.run_turn(None, &request, sink, cancellation.clone());
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                tokio::select! {
                    result = &mut turn => panic!("pending provider completed: {result:?}"),
                    () = tokio::task::yield_now() => {
                        if started.load(Ordering::Acquire) { break; }
                    }
                }
            }
        })
        .await
        .expect("provider acquired resource");
        assert!(!released.load(Ordering::Acquire));
        cancellation.cancel();
        let response = turn.await.expect("cancelled turn");
        assert_eq!(response.stop_reason, Some(StopReason::Cancelled));
        assert!(released.load(Ordering::Acquire));
        let mut events = Vec::new();
        while let Some(event) = receiver.try_recv() {
            events.push(event);
        }
        assert!(matches!(
            events.as_slice(),
            [
                ProviderTurnEvent::TurnStarted,
                ProviderTurnEvent::Cancelled,
                ProviderTurnEvent::TurnFinished {
                    stop_reason: StopReason::Cancelled
                }
            ]
        ));
    }

    #[tokio::test]
    async fn abandoning_runtime_generation_releases_running_provider_resource() {
        let started = Arc::new(AtomicBool::new(false));
        let released = Arc::new(AtomicBool::new(false));
        let mut adapter = InProcessModelProviderAdapter::new(ResourceProvider {
            started: started.clone(),
            released: released.clone(),
        });
        let runtime = AgentRuntime::new();
        let mut generation = Box::pin(
            runtime.run_text_turn(&mut adapter, AgentTurnRequest::new("model", "abandon")),
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                tokio::select! {
                    result = &mut generation => panic!("pending provider completed: {result:?}"),
                    () = tokio::task::yield_now() => {
                        if started.load(Ordering::Acquire) { break; }
                    }
                }
            }
        })
        .await
        .expect("provider acquired resource");
        assert!(!released.load(Ordering::Acquire));
        drop(generation);
        assert!(released.load(Ordering::Acquire));
        assert!(runtime.active_turn_generation().is_none());
        adapter.shutdown(Duration::from_secs(1)).await.unwrap();
    }

    #[tokio::test]
    async fn consumer_abandonment_stops_the_provider() {
        let started = Arc::new(AtomicBool::new(false));
        let released = Arc::new(AtomicBool::new(false));
        let mut adapter = InProcessModelProviderAdapter::new(ResourceProvider {
            started: Arc::clone(&started),
            released: Arc::clone(&released),
        });
        let request = model_request("abandoned consumer");
        let (sink, receiver) = ProviderTurnEventSink::channel();
        drop(receiver);
        let response = adapter
            .run_turn(None, &request, sink, CancellationToken::new())
            .await
            .expect("abandoned turn");
        assert_eq!(response.stop_reason, Some(StopReason::Cancelled));
        assert!(!started.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn cancellation_before_poll_skips_provider_invocation() {
        let calls = Arc::new(AtomicU64::new(0));
        let mut adapter = InProcessModelProviderAdapter::new(CountInvocations(calls.clone()));
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        let (result, events) = drive_turn(&mut adapter, cancellation).await;
        assert_eq!(
            result.expect("cancelled turn").stop_reason,
            Some(StopReason::Cancelled)
        );
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert!(matches!(
            events.last(),
            Some(ProviderTurnEvent::TurnFinished {
                stop_reason: StopReason::Cancelled
            })
        ));
    }

    #[test]
    fn unpolled_turn_does_not_invoke_provider() {
        // No async executor is installed: constructing a future must not run provider work.
        let calls = Arc::new(AtomicU64::new(0));
        let mut adapter = InProcessModelProviderAdapter::new(CountInvocations(calls.clone()));
        let request = model_request("unpolled");
        let (sink, _receiver) = ProviderTurnEventSink::channel();
        drop(adapter.run_turn(None, &request, sink, CancellationToken::new()));
        assert_eq!(calls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn runtime_timeout_cancels_custom_provider() {
        let mut provider = InProcessModelProviderAdapter::new(BlockingProvider);
        let mut request = AgentTurnRequest::new("model", "wait");
        request.timeout = Duration::from_millis(10);
        let runtime = AgentRuntime::new();
        let error = tokio::time::timeout(
            Duration::from_secs(2),
            runtime.run_text_turn(&mut provider, request),
        )
        .await
        .expect("turn deadline must interrupt the blocked provider")
        .expect_err("blocking provider must time out");
        assert!(matches!(error, RuntimeError::Timeout { .. }));
        assert!(runtime.active_turn_generation().is_none());
    }

    #[tokio::test]
    async fn request_cancellation_interrupts_blocked_provider() {
        let mut provider = InProcessModelProviderAdapter::new(BlockingProvider);
        let mut request = AgentTurnRequest::new("model", "cancel while waiting");
        request.timeout = Duration::from_mins(2);
        let cancellation = request.cancellation.clone();
        let runtime = AgentRuntime::new();
        let mut generation = Box::pin(runtime.run_text_turn(&mut provider, request));
        std::future::poll_fn(|context| {
            assert!(generation.as_mut().poll(context).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        cancellation.cancel();
        let error = tokio::time::timeout(Duration::from_secs(2), generation)
            .await
            .expect("request cancellation must interrupt the blocked provider")
            .expect_err("cancelled request");
        assert!(matches!(error, RuntimeError::Cancelled));
        assert!(runtime.active_turn_generation().is_none());
    }

    #[tokio::test]
    async fn scope_cancellation_interrupts_blocked_provider() {
        struct Sink;
        impl crate::TurnEventSink for Sink {
            fn emit(&self, _event: crate::ScopedTurnEvent) -> bool {
                true
            }
        }
        let mut provider = InProcessModelProviderAdapter::new(BlockingProvider);
        let mut request = AgentTurnRequest::new("model", "scope cancellation");
        request.timeout = Duration::from_mins(2);
        let runtime = AgentRuntime::new();
        let scope = runtime.begin_turn_scope(
            "scoped wait",
            Arc::new(Sink),
            crate::InvocationCapabilities::default(),
        );
        let mut generation =
            Box::pin(runtime.run_text_turn_in_scope(&mut provider, &request, &scope));
        std::future::poll_fn(|context| {
            assert!(generation.as_mut().poll(context).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        assert!(runtime.cancel_turn_scope(&scope));
        let error = tokio::time::timeout(Duration::from_secs(2), generation)
            .await
            .expect("scope cancellation interrupts the blocked provider")
            .expect_err("cancelled scope");
        assert!(matches!(error, RuntimeError::Cancelled));
        assert!(!request.cancellation.is_cancelled());
    }

    #[tokio::test]
    async fn superseded_turn_releases_provider_without_releasing_new_scope() {
        struct Sink;
        impl crate::TurnEventSink for Sink {
            fn emit(&self, _event: crate::ScopedTurnEvent) -> bool {
                true
            }
        }
        let mut provider = InProcessModelProviderAdapter::new(BlockingProvider);
        let mut request = AgentTurnRequest::new("model", "superseded");
        request.timeout = Duration::from_mins(2);
        let runtime = AgentRuntime::new();
        let mut generation = Box::pin(runtime.run_text_turn(&mut provider, request));
        std::future::poll_fn(|context| {
            assert!(generation.as_mut().poll(context).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        let replacement = runtime.begin_turn_scope(
            "replacement",
            Arc::new(Sink),
            crate::InvocationCapabilities::default(),
        );
        let active = runtime.active_turn_generation();
        let error = tokio::time::timeout(Duration::from_secs(2), generation)
            .await
            .expect("superseding scope interrupts the blocked provider")
            .expect_err("superseded turn");
        assert!(matches!(error, RuntimeError::Cancelled));
        assert!(replacement.accepts_work());
        assert_eq!(runtime.active_turn_generation(), active);
        assert!(runtime.cancel_turn_scope(&replacement));
    }

    #[derive(Debug, Default)]
    struct RetainingProvider {
        retained: Mutex<Option<InProcessProviderContext>>,
    }

    impl InProcessModelProvider for RetainingProvider {
        fn run_turn(
            &self,
            _request: ModelTurnRequest,
            context: InProcessProviderContext,
        ) -> InProcessProviderFuture<'_> {
            *self.retained.lock().expect("retained context") = Some(context.clone());
            Box::pin(async move {
                context.cancellation().cancelled().await;
                Ok(InProcessProviderOutcome::EndTurn)
            })
        }
    }

    #[tokio::test]
    async fn ended_turn_rejects_retained_event_sink_and_cancels_context() {
        let mut adapter = InProcessModelProviderAdapter::new(RetainingProvider::default());
        let cancellation = CancellationToken::new();
        let request = model_request("retained");
        let (sink, _receiver) = ProviderTurnEventSink::channel();
        let mut turn = adapter.run_turn(None, &request, sink, cancellation.clone());
        std::future::poll_fn(|context| {
            assert!(turn.as_mut().poll(context).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        cancellation.cancel();
        turn.await.expect("cancelled turn");
        let retained = adapter
            .provider
            .retained
            .lock()
            .expect("retained context")
            .take()
            .expect("provider retained its context");
        assert!(retained.cancellation().is_cancelled());
        assert_eq!(
            retained.events().emit(ProviderTurnEvent::TextDelta {
                text: "late".into()
            }),
            Err(InProcessProviderEmitError::TurnFinished)
        );
    }

    #[test]
    fn terminal_error_limit_preserves_valid_errors_and_replaces_oversized_errors() {
        let mut error = in_process_provider_error(
            "provider_failure",
            ProviderErrorCategory::ProviderInternal,
            "failure",
        );
        error.retryable = true;
        error.provider_message = Some("private payload".repeat(100));
        let event = ProviderTurnEvent::Error {
            error: error.clone(),
        };
        let size = serde_json::to_vec(&event).unwrap().len();
        let state = InProcessTurnState {
            byte_limit: size,
            ..InProcessTurnState::new()
        };
        state.finish_error(error.clone());
        let events = state.drain();
        assert_eq!(
            serde_json::to_value(&events[0]).unwrap(),
            serde_json::to_value(&event).unwrap()
        );
        for byte_limit in [1, size - 1] {
            let state = InProcessTurnState {
                byte_limit,
                ..InProcessTurnState::new()
            };
            state.finish_error(error.clone());
            state.finish(StopReason::EndTurn);
            let events = state.drain();
            assert_eq!(events.len(), 2);
            assert!(matches!(&events[0], ProviderTurnEvent::Error { error }
                if error.code == "in_process_error_too_large"
                    && !error.retryable && error.provider_message.is_none()));
            assert!(matches!(
                events[1],
                ProviderTurnEvent::TurnFinished {
                    stop_reason: StopReason::Error
                }
            ));
            assert!(
                !serde_json::to_string(&events)
                    .unwrap()
                    .contains("private payload")
            );
        }
    }

    #[test]
    fn oversized_event_is_rejected_without_retaining_payload() {
        let event = ProviderTurnEvent::TextDelta {
            text: "sensitive large payload".repeat(100),
        };
        let size = serde_json::to_vec(&event).unwrap().len();
        let state = InProcessTurnState {
            byte_limit: size,
            ..InProcessTurnState::new()
        };
        state
            .push_nonterminal(event.clone())
            .expect("exact byte limit accepted");
        assert_eq!(state.drain().len(), 1);
        let state = InProcessTurnState {
            byte_limit: size - 1,
            ..InProcessTurnState::new()
        };
        assert_eq!(
            state.push_nonterminal(event),
            Err(InProcessProviderEmitError::BufferFull)
        );
        let events = state.drain();
        assert_eq!(events.len(), 2);
        assert!(matches!(&events[0], ProviderTurnEvent::Error { error }
            if error.code == "in_process_buffer_full"));
        assert!(state.cancellation.is_cancelled());
    }

    #[test]
    fn overflow_retains_bounded_history_and_rejects_late_events() {
        let state = InProcessTurnState {
            capacity: 1,
            ..InProcessTurnState::new()
        };
        let event = || ProviderTurnEvent::TextDelta {
            text: "delta".into(),
        };
        assert!(state.push_nonterminal(event()).is_ok());
        assert_eq!(
            state.push_nonterminal(event()),
            Err(InProcessProviderEmitError::BufferFull)
        );
        assert_eq!(
            state.push_nonterminal(event()),
            Err(InProcessProviderEmitError::TurnFinished)
        );
        state.finish(StopReason::EndTurn);
        let events = state.drain();
        assert_eq!(events.len(), 3);
        assert!(matches!(
            events.last(),
            Some(ProviderTurnEvent::TurnFinished {
                stop_reason: StopReason::Error
            })
        ));
        assert!(state.cancellation.is_cancelled());
    }

    #[tokio::test]
    async fn adapter_runs_custom_provider_through_canonical_runtime() {
        let mut provider = InProcessModelProviderAdapter::new(EchoProvider);
        let response = AgentRuntime::new()
            .run_text_turn(&mut provider, AgentTurnRequest::new("model", "hello"))
            .await
            .expect("custom provider turn");

        assert_eq!(response.text, "hello from custom provider");
        assert_eq!(
            response.usage.expect("provider usage").total_tokens,
            Some(6)
        );
    }

    #[derive(Debug)]
    struct ToolProvider;

    impl InProcessModelProvider for ToolProvider {
        fn run_turn(
            &self,
            _request: ModelTurnRequest,
            context: InProcessProviderContext,
        ) -> InProcessProviderFuture<'_> {
            Box::pin(async move {
                let call = ToolCall {
                    id: "call-1".to_string(),
                    name: "custom.tool".to_string(),
                    arguments: serde_json::json!({}),
                };
                context
                    .events()
                    .emit(ProviderTurnEvent::ToolCallStarted {
                        call_id: call.id.clone(),
                        name: call.name.clone(),
                    })
                    .expect("emit tool start");
                context
                    .events()
                    .emit(ProviderTurnEvent::ToolCallFinished { call })
                    .expect("emit tool completion");
                context
                    .events()
                    .emit(ProviderTurnEvent::Usage {
                        usage: TokenUsage::default(),
                    })
                    .expect("emit usage");
                Ok(InProcessProviderOutcome::ToolCall)
            })
        }
    }

    #[tokio::test]
    async fn adapter_preserves_tool_calls_for_canonical_orchestration() {
        let mut provider = InProcessModelProviderAdapter::new(ToolProvider);
        let response = AgentRuntime::new()
            .run_text_turn(&mut provider, AgentTurnRequest::new("model", "tool"))
            .await
            .expect("custom provider tool turn");

        assert_eq!(response.stop_reason, Some(StopReason::ToolCall));
        let calls = response
            .events
            .iter()
            .filter_map(|event| match event {
                crate::AgentRuntimeEvent::ToolCallFinished(call) => Some(call),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "custom.tool");
    }

    #[derive(Debug)]
    struct ErrorProvider;

    impl InProcessModelProvider for ErrorProvider {
        fn run_turn(
            &self,
            _request: ModelTurnRequest,
            _context: InProcessProviderContext,
        ) -> InProcessProviderFuture<'_> {
            Box::pin(async {
                Err(in_process_provider_error(
                    "custom_failure",
                    ProviderErrorCategory::ProviderInternal,
                    "custom provider failed",
                ))
            })
        }
    }

    #[tokio::test]
    async fn adapter_preserves_structured_provider_errors() {
        let mut provider = InProcessModelProviderAdapter::new(ErrorProvider);
        let error = AgentRuntime::new()
            .run_text_turn(&mut provider, AgentTurnRequest::new("model", "fail"))
            .await
            .expect_err("custom provider error must remain terminal");

        assert!(matches!(
            error,
            RuntimeError::Provider { code, message, .. }
                if code == "custom_failure" && message == "custom provider failed"
        ));
    }

    #[derive(Debug)]
    struct BlockingProvider;

    impl InProcessModelProvider for BlockingProvider {
        fn run_turn(
            &self,
            _request: ModelTurnRequest,
            context: InProcessProviderContext,
        ) -> InProcessProviderFuture<'_> {
            Box::pin(async move {
                context.cancellation().cancelled().await;
                Ok(InProcessProviderOutcome::EndTurn)
            })
        }
    }

    #[derive(Debug)]
    struct ResourceProvider {
        started: Arc<AtomicBool>,
        released: Arc<AtomicBool>,
    }

    impl InProcessModelProvider for ResourceProvider {
        fn run_turn(
            &self,
            _request: ModelTurnRequest,
            _context: InProcessProviderContext,
        ) -> InProcessProviderFuture<'_> {
            struct Resource(Arc<AtomicBool>);
            impl Drop for Resource {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::Release);
                }
            }
            Box::pin(async move {
                let _resource = Resource(self.released.clone());
                self.started.store(true, Ordering::Release);
                std::future::pending().await
            })
        }
    }

    #[derive(Debug)]
    struct PanickingProvider;

    impl InProcessModelProvider for PanickingProvider {
        fn run_turn(
            &self,
            _request: ModelTurnRequest,
            _context: InProcessProviderContext,
        ) -> InProcessProviderFuture<'_> {
            Box::pin(async { panic!("private panic payload") })
        }
    }

    #[tokio::test]
    async fn worker_panic_returns_normalized_error_and_releases_turn() {
        let mut adapter = InProcessModelProviderAdapter::new(PanickingProvider);
        let error = AgentRuntime::new()
            .run_text_turn(&mut adapter, AgentTurnRequest::new("model", "panic"))
            .await
            .expect_err("worker panic must terminalize");
        assert!(matches!(error, RuntimeError::Provider { code, message, .. }
            if code == "in_process_worker_stopped"
            && message == "in-process provider worker stopped before completing its turn"));
    }

    #[derive(Debug)]
    struct CountInvocations(Arc<AtomicU64>);

    impl InProcessModelProvider for CountInvocations {
        fn run_turn(
            &self,
            _request: ModelTurnRequest,
            _context: InProcessProviderContext,
        ) -> InProcessProviderFuture<'_> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Box::pin(async { Ok(InProcessProviderOutcome::EndTurn) })
        }
    }

    fn model_request(turn_id: &str) -> ModelTurnRequest {
        ModelTurnRequest {
            context_lineage: None,
            session_id: bcode_session_models::SessionId::new().into(),
            turn_id: turn_id.to_string(),
            model_id: "model".to_string(),
            provider_context: bcode_model::ProviderRequestContext::default(),
            system_prompt: None,
            messages: Vec::new(),
            tools: Vec::new(),
            tool_call_policy: bcode_model::ToolCallRequestPolicy::default(),
            tool_schema_mode: None,
            parameters: bcode_model::ModelParameters::default(),
            structured_output: None,
            context_management: bcode_model::ContextManagementRequest::default(),
            prompt_cache: bcode_model::PromptCacheHints::default(),
            conversation_reuse: bcode_model::ConversationReuseHints::default(),
            metadata: std::collections::BTreeMap::new(),
        }
    }

    #[test]
    fn sink_rejects_events_after_adapter_finishes_turn() {
        let state = Arc::new(InProcessTurnState::new());
        let sink = InProcessProviderEventSink {
            state: Arc::clone(&state),
        };
        state.finish(StopReason::EndTurn);

        assert_eq!(
            sink.emit(ProviderTurnEvent::TextDelta {
                text: "late".to_string(),
            }),
            Err(InProcessProviderEmitError::TurnFinished)
        );
        assert!(matches!(
            state.drain().as_slice(),
            [ProviderTurnEvent::TurnFinished {
                stop_reason: StopReason::EndTurn
            }]
        ));
    }

    #[test]
    fn sink_rejects_adapter_owned_lifecycle_events() {
        let state = Arc::new(InProcessTurnState::new());
        let sink = InProcessProviderEventSink { state };

        assert_eq!(
            sink.emit(ProviderTurnEvent::TurnStarted),
            Err(InProcessProviderEmitError::AdapterOwnedEvent)
        );
    }
}

//! Deterministic provider utilities for SDK tests.
//!
//! [`ScriptedProvider`] implements the same [`ModelProviderInvoker`]
//! boundary as production providers. Scripts are finite, ordered, and network-free. Raw event
//! batches deliberately permit malformed provider output so applications can exercise validation
//! and failure paths as well as successful responses.

use crate::{
    CancellationToken, ModelProviderInvoker, ProviderRequestIdentity,
    ProviderRequestIdentitySource, ProviderTurnEventSink, RuntimeError, RuntimeFuture,
};
use bcode_model::{
    ModelMessage, ModelParameters, ModelTurnRequest, ProviderError, ProviderErrorCategory,
    ProviderTurnEvent, RunTurnResponse, StopReason, StructuredOutputRequest, ToolDefinition,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::Notify;

/// Finite provider request identities consumed in allocation order.
///
/// Clones share consumption state. Construct a fresh source for each replay run.
/// Exhaustion fails before provider startup and never falls back to random allocation.
#[derive(Debug, Clone)]
pub struct ScriptedRequestIdentities {
    remaining: Arc<Mutex<VecDeque<ProviderRequestIdentity>>>,
}

impl ScriptedRequestIdentities {
    /// Validate and create an identity script.
    ///
    /// # Errors
    /// Returns an error for an empty turn ID or a duplicate session/turn pair.
    pub fn new(
        identities: impl IntoIterator<Item = ProviderRequestIdentity>,
    ) -> crate::Result<Self> {
        let mut seen = BTreeSet::new();
        let mut remaining = VecDeque::new();
        for identity in identities {
            if identity.turn_id.is_empty()
                || !seen.insert((identity.session_id, identity.turn_id.clone()))
            {
                return Err(RuntimeError::ProviderInvocation(
                    "invalid scripted request identity".to_string(),
                ));
            }
            remaining.push_back(identity);
        }
        Ok(Self {
            remaining: Arc::new(Mutex::new(remaining)),
        })
    }
}

impl ProviderRequestIdentitySource for ScriptedRequestIdentities {
    fn next_identity(&self) -> crate::Result<ProviderRequestIdentity> {
        self.remaining
            .lock()
            .map_err(|_| {
                RuntimeError::ProviderInvocation("request identity script poisoned".to_string())
            })?
            .pop_front()
            .ok_or_else(|| {
                RuntimeError::ProviderInvocation("request identity script exhausted".to_string())
            })
    }
}

/// One step in a scripted provider turn.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScriptedProviderAction {
    /// Push this exact ordered event batch.
    ///
    /// A batch containing [`ProviderTurnEvent::TurnFinished`] ends the turn after it is pushed.
    Events(Vec<ProviderTurnEvent>),
    /// Wait for the duration, ending early if the turn is cancelled.
    ///
    /// The delay uses the selected Switchy runtime clock. With the production Tokio backend,
    /// applications can use Tokio's optional paused-time support in their test configuration.
    Delay(Duration),
    /// Fail the turn call after the events pushed so far.
    TurnError(ProviderError),
    /// Stay pending until the turn is cancelled.
    Pending,
}

/// One provider turn consumed by [`ScriptedProvider`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptedProviderTurn {
    start_error: Option<ProviderError>,
    actions: VecDeque<ScriptedProviderAction>,
}

impl Default for ScriptedProviderTurn {
    fn default() -> Self {
        Self::new()
    }
}

impl ScriptedProviderTurn {
    /// Create an empty turn script.
    ///
    /// An exhausted nonterminal script remains pending until cancellation rather than
    /// busy-spinning. Successful scripts should therefore include a terminal event.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            start_error: None,
            actions: VecDeque::new(),
        }
    }

    /// Create a complete text response with canonical lifecycle events.
    #[must_use]
    pub fn complete_text(text: impl Into<String>) -> Self {
        Self::new().events([
            ProviderTurnEvent::TurnStarted,
            ProviderTurnEvent::TextDelta { text: text.into() },
            ProviderTurnEvent::TurnFinished {
                stop_reason: StopReason::EndTurn,
            },
        ])
    }

    /// Create a turn that emits a normalized provider error.
    #[must_use]
    pub fn provider_error(error: ProviderError) -> Self {
        Self::new().events([
            ProviderTurnEvent::TurnStarted,
            ProviderTurnEvent::Error { error },
        ])
    }

    /// Create a turn whose call fails before the provider starts it.
    #[must_use]
    pub fn start_error(error: ProviderError) -> Self {
        Self {
            start_error: Some(error),
            ..Self::new()
        }
    }

    /// Append one exact event batch.
    ///
    /// No lifecycle normalization is performed. This is intentional: callers can script usage,
    /// warnings, metadata, tool calls, malformed output, duplicate terminals, or any other event
    /// sequence accepted by the public provider contract.
    #[must_use]
    pub fn events(mut self, events: impl IntoIterator<Item = ProviderTurnEvent>) -> Self {
        self.actions
            .push_back(ScriptedProviderAction::Events(events.into_iter().collect()));
        self
    }

    /// Append a deterministic delay on the selected Switchy runtime clock.
    #[must_use]
    pub fn delay(mut self, delay: Duration) -> Self {
        self.actions.push_back(ScriptedProviderAction::Delay(delay));
        self
    }

    /// Append a failure of the turn call after the events pushed so far.
    #[must_use]
    pub fn turn_error(mut self, error: ProviderError) -> Self {
        self.actions
            .push_back(ScriptedProviderAction::TurnError(error));
        self
    }

    /// Append a step that remains pending until cancellation or timeout.
    #[must_use]
    pub fn pending(mut self) -> Self {
        self.actions.push_back(ScriptedProviderAction::Pending);
        self
    }
}

/// One captured provider request and its selected provider plugin.
#[derive(Debug, Clone, PartialEq)]
pub struct CapturedProviderRequest {
    /// Zero-based start order across this scripted provider.
    pub sequence: usize,
    /// Provider plugin selected by routing, if any.
    pub provider_plugin_id: Option<String>,
    /// Complete post-middleware request received by the provider.
    pub request: ModelTurnRequest,
}

/// Expectation for one field of a captured provider request: ignored, or an exact value.
#[derive(Debug, Clone, Default, PartialEq)]
enum Expected<T> {
    #[default]
    Ignored,
    Value(T),
}

/// Exact, opt-in field expectations for one captured provider request.
///
/// Unconfigured fields are ignored. Configured fields use exact equality, making continuation and
/// middleware assertions concise without hiding the complete captured request.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ScriptedRequestExpectation {
    provider_plugin_id: Expected<Option<String>>,
    model_id: Expected<String>,
    messages: Expected<Vec<ModelMessage>>,
    tools: Expected<Vec<ToolDefinition>>,
    structured_output: Expected<Option<StructuredOutputRequest>>,
    parameters: Expected<ModelParameters>,
    metadata: Expected<BTreeMap<String, String>>,
}

impl ScriptedRequestExpectation {
    /// Create an expectation that initially accepts every request.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Require the selected provider plugin ID.
    #[must_use]
    pub fn provider_plugin_id(mut self, provider_plugin_id: impl Into<String>) -> Self {
        self.provider_plugin_id = Expected::Value(Some(provider_plugin_id.into()));
        self
    }

    /// Require that routing selected no provider plugin ID.
    #[must_use]
    pub fn without_provider_plugin_id(mut self) -> Self {
        self.provider_plugin_id = Expected::Value(None);
        self
    }

    /// Require the selected model ID.
    #[must_use]
    pub fn model_id(mut self, model_id: impl Into<String>) -> Self {
        self.model_id = Expected::Value(model_id.into());
        self
    }

    /// Require the complete ordered provider message list.
    #[must_use]
    pub fn messages(mut self, messages: impl IntoIterator<Item = ModelMessage>) -> Self {
        self.messages = Expected::Value(messages.into_iter().collect());
        self
    }

    /// Require the complete ordered tool definition list.
    #[must_use]
    pub fn tools(mut self, tools: impl IntoIterator<Item = ToolDefinition>) -> Self {
        self.tools = Expected::Value(tools.into_iter().collect());
        self
    }

    /// Require this structured-output request.
    #[must_use]
    pub fn structured_output(mut self, structured_output: StructuredOutputRequest) -> Self {
        self.structured_output = Expected::Value(Some(structured_output));
        self
    }

    /// Require that no structured-output request is present.
    #[must_use]
    pub fn without_structured_output(mut self) -> Self {
        self.structured_output = Expected::Value(None);
        self
    }

    /// Require the complete model parameter set.
    #[must_use]
    pub fn parameters(mut self, parameters: ModelParameters) -> Self {
        self.parameters = Expected::Value(parameters);
        self
    }

    /// Require the complete application metadata map.
    #[must_use]
    pub fn metadata(mut self, metadata: BTreeMap<String, String>) -> Self {
        self.metadata = Expected::Value(metadata);
        self
    }

    fn assert_matches(
        &self,
        index: usize,
        captured: &CapturedProviderRequest,
    ) -> Result<(), ScriptedProviderAssertionError> {
        assert_optional_field(
            index,
            "provider_plugin_id",
            &self.provider_plugin_id,
            &captured.provider_plugin_id,
        )?;
        assert_optional_field(
            index,
            "model_id",
            &self.model_id,
            &captured.request.model_id,
        )?;
        assert_optional_field(
            index,
            "messages",
            &self.messages,
            &captured.request.messages,
        )?;
        assert_optional_field(index, "tools", &self.tools, &captured.request.tools)?;
        assert_optional_field(
            index,
            "structured_output",
            &self.structured_output,
            &captured.request.structured_output,
        )?;
        assert_optional_field(
            index,
            "parameters",
            &self.parameters,
            &captured.request.parameters,
        )?;
        assert_optional_field(
            index,
            "metadata",
            &self.metadata,
            &captured.request.metadata,
        )
    }
}

fn assert_optional_field<T: std::fmt::Debug + PartialEq>(
    index: usize,
    field: &'static str,
    expected: &Expected<T>,
    actual: &T,
) -> Result<(), ScriptedProviderAssertionError> {
    if let Expected::Value(expected) = expected
        && expected != actual
    {
        return Err(ScriptedProviderAssertionError::FieldMismatch {
            request_index: index,
            field,
            expected: format!("{expected:?}"),
            actual: format!("{actual:?}"),
        });
    }
    Ok(())
}

/// Failure from a scripted-provider request or lifecycle assertion.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ScriptedProviderAssertionError {
    /// The number of observed calls did not match.
    #[error("expected {expected} {operation} call(s), observed {actual}")]
    CallCount {
        /// Lifecycle operation being checked.
        operation: &'static str,
        /// Expected call count.
        expected: usize,
        /// Observed call count.
        actual: usize,
    },
    /// One exact request field did not match.
    #[error(
        "request {request_index} field {field} mismatch: expected {expected}, observed {actual}"
    )]
    FieldMismatch {
        /// Zero-based captured request index.
        request_index: usize,
        /// Field being compared.
        field: &'static str,
        /// Debug representation of the expected value.
        expected: String,
        /// Debug representation of the observed value.
        actual: String,
    },
}

/// Read-only probe for captured scripted-provider interactions.
#[derive(Debug, Clone)]
pub struct ScriptedProviderProbe {
    state: Arc<Mutex<ScriptedProviderState>>,
}

impl ScriptedProviderProbe {
    /// Snapshot all captured requests in start order.
    #[must_use]
    pub fn requests(&self) -> Vec<CapturedProviderRequest> {
        lock_state(&self.state).requests.clone()
    }

    /// Snapshot scripted turn IDs that ended by cancellation or abandonment, in order.
    #[must_use]
    pub fn cancellations(&self) -> Vec<String> {
        lock_state(&self.state).cancellations.clone()
    }

    /// Snapshot scripted turn IDs whose turn call ended (released), in order.
    #[must_use]
    pub fn finishes(&self) -> Vec<String> {
        lock_state(&self.state).finishes.clone()
    }

    /// Assert the exact request count and selected fields for every request.
    ///
    /// # Errors
    ///
    /// Returns a field-aware error when the count or any configured expectation differs.
    pub fn assert_requests(
        &self,
        expected: &[ScriptedRequestExpectation],
    ) -> Result<(), ScriptedProviderAssertionError> {
        let actual = self.requests();
        if actual.len() != expected.len() {
            return Err(ScriptedProviderAssertionError::CallCount {
                operation: "request",
                expected: expected.len(),
                actual: actual.len(),
            });
        }
        for (index, (expectation, captured)) in expected.iter().zip(&actual).enumerate() {
            expectation.assert_matches(index, captured)?;
        }
        Ok(())
    }

    /// Assert how many started turns ended by cancellation or abandonment.
    ///
    /// # Errors
    ///
    /// Returns an error when the count differs.
    pub fn assert_cancellation_count(
        &self,
        expected: usize,
    ) -> Result<(), ScriptedProviderAssertionError> {
        assert_call_count("cancellation", expected, self.cancellations().len())
    }

    /// Assert how many started turns were released.
    ///
    /// # Errors
    ///
    /// Returns an error when the count differs.
    pub fn assert_finish_count(
        &self,
        expected: usize,
    ) -> Result<(), ScriptedProviderAssertionError> {
        assert_call_count("finish", expected, self.finishes().len())
    }
}

const fn assert_call_count(
    operation: &'static str,
    expected: usize,
    actual: usize,
) -> Result<(), ScriptedProviderAssertionError> {
    if expected == actual {
        Ok(())
    } else {
        Err(ScriptedProviderAssertionError::CallCount {
            operation,
            expected,
            actual,
        })
    }
}

/// Deterministic in-process implementation of the production provider boundary.
///
/// Clones share scripts and captures, which allows a probe to outlive a provider moved into an
/// SDK stream or provider factory. A `run_turn` call consumes one configured turn when first
/// polled, unless the provider has been shut down.
#[derive(Debug, Clone)]
pub struct ScriptedProvider {
    state: Arc<Mutex<ScriptedProviderState>>,
    released: Arc<Notify>,
}

#[derive(Debug)]
struct ScriptedProviderState {
    closed: bool,
    turns: VecDeque<ScriptedProviderTurn>,
    active: BTreeMap<String, CancellationToken>,
    requests: Vec<CapturedProviderRequest>,
    cancellations: Vec<String>,
    finishes: Vec<String>,
    next_turn_id: u64,
}

impl ScriptedProvider {
    /// Create a provider from turns consumed in start order.
    #[must_use]
    pub fn new(turns: impl IntoIterator<Item = ScriptedProviderTurn>) -> Self {
        Self {
            state: Arc::new(Mutex::new(ScriptedProviderState {
                closed: false,
                turns: turns.into_iter().collect(),
                active: BTreeMap::new(),
                requests: Vec::new(),
                cancellations: Vec::new(),
                finishes: Vec::new(),
                next_turn_id: 0,
            })),
            released: Arc::new(Notify::new()),
        }
    }

    /// Return a read-only probe sharing this provider's captures.
    #[must_use]
    pub fn probe(&self) -> ScriptedProviderProbe {
        ScriptedProviderProbe {
            state: Arc::clone(&self.state),
        }
    }

    /// Record the request and admit the next scripted turn.
    fn admit(
        &self,
        provider_plugin_id: Option<&str>,
        request: &ModelTurnRequest,
        cancellation: &CancellationToken,
    ) -> crate::Result<(String, VecDeque<ScriptedProviderAction>)> {
        let mut state = lock_state(&self.state);
        if state.closed {
            return Err(RuntimeError::ProviderExecutionUnverified(
                "scripted provider admission is closed".into(),
            ));
        }
        let next_turn_id = state.next_turn_id.checked_add(1).ok_or_else(|| {
            RuntimeError::ProviderInvocation("scripted provider turn ID space exhausted".into())
        })?;
        let sequence = state.requests.len();
        state.requests.push(CapturedProviderRequest {
            sequence,
            provider_plugin_id: provider_plugin_id.map(str::to_string),
            request: request.clone(),
        });
        let Some(mut turn) = state.turns.pop_front() else {
            return Err(script_exhausted_error());
        };
        if let Some(error) = turn.start_error.take() {
            return Err(runtime_provider_error(error));
        }
        state.next_turn_id = next_turn_id;
        let turn_id = format!("scripted-turn-{next_turn_id}");
        state.active.insert(turn_id.clone(), cancellation.clone());
        drop(state);
        Ok((turn_id, turn.actions))
    }
}

/// Releases one admitted scripted turn when its call ends, however it ends.
struct ScriptedTurnRelease {
    state: Arc<Mutex<ScriptedProviderState>>,
    released: Arc<Notify>,
    turn_id: String,
    completed: bool,
}

impl Drop for ScriptedTurnRelease {
    fn drop(&mut self) {
        let mut state = lock_state(&self.state);
        state.active.remove(&self.turn_id);
        if !self.completed {
            state.cancellations.push(self.turn_id.clone());
        }
        state.finishes.push(self.turn_id.clone());
        drop(state);
        self.released.notify_waiters();
    }
}

fn cancelled_turn(events: &ProviderTurnEventSink) -> RunTurnResponse {
    events.emit(ProviderTurnEvent::Cancelled);
    events.emit(ProviderTurnEvent::TurnFinished {
        stop_reason: StopReason::Cancelled,
    });
    RunTurnResponse::stopped(StopReason::Cancelled)
}

impl ModelProviderInvoker for ScriptedProvider {
    fn shutdown_wait(&mut self) -> RuntimeFuture<'_, ()> {
        let mut state = lock_state(&self.state);
        state.closed = true;
        for cancellation in state.active.values() {
            cancellation.cancel();
        }
        drop(state);
        Box::pin(async move {
            loop {
                let released = self.released.notified();
                let mut released = std::pin::pin!(released);
                released.as_mut().enable();
                if lock_state(&self.state).active.is_empty() {
                    return Ok(());
                }
                released.await;
            }
        })
    }

    fn shutdown(&mut self, _budget: Duration) -> RuntimeFuture<'_, ()> {
        // Scripted turns own no background work; draining requires no clock advancement.
        self.shutdown_wait()
    }

    fn run_turn<'a>(
        &'a mut self,
        provider_plugin_id: Option<&'a str>,
        request: &'a ModelTurnRequest,
        events: ProviderTurnEventSink,
        cancellation: CancellationToken,
    ) -> RuntimeFuture<'a, RunTurnResponse> {
        Box::pin(async move {
            let (turn_id, mut actions) = self.admit(provider_plugin_id, request, &cancellation)?;
            let mut release = ScriptedTurnRelease {
                state: Arc::clone(&self.state),
                released: Arc::clone(&self.released),
                turn_id,
                completed: false,
            };
            loop {
                if cancellation.is_cancelled() {
                    return Ok(cancelled_turn(&events));
                }
                match actions
                    .pop_front()
                    .unwrap_or(ScriptedProviderAction::Pending)
                {
                    ScriptedProviderAction::Events(batch) => {
                        let stop_reason = batch.iter().find_map(|event| match event {
                            ProviderTurnEvent::TurnFinished { stop_reason } => Some(*stop_reason),
                            _ => None,
                        });
                        for event in batch {
                            events.emit(event);
                        }
                        if stop_reason.is_some() {
                            release.completed = true;
                            return Ok(RunTurnResponse {
                                stop_reason,
                                ..RunTurnResponse::default()
                            });
                        }
                    }
                    ScriptedProviderAction::Delay(delay) => {
                        switchy::unsync::select! {
                            () = cancellation.cancelled() => {},
                            () = switchy::unsync::time::sleep(delay) => {},
                        }
                    }
                    ScriptedProviderAction::TurnError(error) => {
                        release.completed = true;
                        return Err(runtime_provider_error(error));
                    }
                    ScriptedProviderAction::Pending => cancellation.cancelled().await,
                }
            }
        })
    }
}

fn lock_state(state: &Arc<Mutex<ScriptedProviderState>>) -> MutexGuard<'_, ScriptedProviderState> {
    state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn runtime_provider_error(error: ProviderError) -> RuntimeError {
    RuntimeError::Provider {
        code: error.code.clone(),
        message: error.message.clone(),
        error: Box::new(error),
    }
}

fn script_exhausted_error() -> RuntimeError {
    runtime_provider_error(ProviderError {
        code: "script_exhausted".to_string(),
        category: ProviderErrorCategory::Config,
        message: "scripted provider has no remaining turn".to_string(),
        retryable: false,
        provider_message: None,
        failure: None,
        request_id: None,
        diagnostic_context: BTreeMap::default(),
        sources: Vec::default(),
        retry: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model_request(prompt: &str) -> ModelTurnRequest {
        crate::model_turn_request(&crate::AgentTurnRequest::new("model", prompt), None)
            .expect("request")
    }

    #[tokio::test]
    async fn cancellation_ends_pending_turn_and_records_release() {
        let mut provider = ScriptedProvider::new([ScriptedProviderTurn::new().pending().events([
            ProviderTurnEvent::TextDelta {
                text: "unreachable".into(),
            },
        ])]);
        let request = model_request("pending");
        let (sink, mut receiver) = ProviderTurnEventSink::channel();
        let cancellation = CancellationToken::new();
        let mut turn = provider.run_turn(None, &request, sink, cancellation.clone());
        std::future::poll_fn(|cx| {
            assert!(turn.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        cancellation.cancel();
        let response = turn.await.expect("cancelled turn");
        assert_eq!(response.stop_reason, Some(StopReason::Cancelled));
        assert_eq!(receiver.try_recv(), Some(ProviderTurnEvent::Cancelled));
        let probe = provider.probe();
        assert_eq!(probe.cancellations(), ["scripted-turn-1"]);
        assert_eq!(probe.finishes(), ["scripted-turn-1"]);
        provider.shutdown_wait().await.expect("drain");
    }

    #[tokio::test]
    async fn cancellation_before_start_prevents_scripted_output() {
        let mut provider = ScriptedProvider::new([ScriptedProviderTurn::complete_text("stale")]);
        let request = model_request("cancel");
        let (sink, mut receiver) = ProviderTurnEventSink::channel();
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        let response = provider
            .run_turn(None, &request, sink, cancellation)
            .await
            .expect("cancelled turn");
        assert_eq!(response.stop_reason, Some(StopReason::Cancelled));
        while let Some(event) = receiver.try_recv() {
            assert!(!matches!(event, ProviderTurnEvent::TextDelta { .. }));
        }
    }

    #[tokio::test]
    async fn terminal_batch_ends_turn_without_cancellation() {
        let mut provider = ScriptedProvider::new([ScriptedProviderTurn::complete_text("done")]);
        let request = model_request("done");
        let (sink, mut receiver) = ProviderTurnEventSink::channel();
        let response = provider
            .run_turn(None, &request, sink, CancellationToken::new())
            .await
            .expect("turn");
        assert_eq!(response.stop_reason, Some(StopReason::EndTurn));
        assert_eq!(receiver.try_recv(), Some(ProviderTurnEvent::TurnStarted));
        let probe = provider.probe();
        assert_eq!(probe.cancellations(), [] as [String; 0]);
        assert_eq!(probe.finishes(), ["scripted-turn-1"]);
    }

    #[tokio::test]
    async fn abandoned_shutdown_closes_admission_and_drains_turns() {
        let mut provider = ScriptedProvider::new([ScriptedProviderTurn::new().pending()]);
        let mut running = provider.clone();
        let request = model_request("shutdown");
        let (sink, _receiver) = ProviderTurnEventSink::channel();
        let turn = tokio::spawn({
            let request = request.clone();
            async move {
                running
                    .run_turn(None, &request, sink, CancellationToken::new())
                    .await
            }
        });
        while lock_state(&provider.state).active.is_empty() {
            tokio::task::yield_now().await;
        }
        drop(provider.shutdown_wait());
        let (sink, _receiver) = ProviderTurnEventSink::channel();
        assert!(
            provider
                .run_turn(None, &request, sink, CancellationToken::new())
                .await
                .is_err()
        );
        provider.shutdown(Duration::ZERO).await.expect("drain");
        provider.shutdown_wait().await.expect("idempotent drain");
        let response = turn.await.expect("join").expect("cancelled turn");
        assert_eq!(response.stop_reason, Some(StopReason::Cancelled));
        let state = lock_state(&provider.state);
        assert!(state.active.is_empty());
        assert_eq!(
            state.requests.len(),
            1,
            "closed admission records no request"
        );
        assert_eq!(state.finishes, ["scripted-turn-1"]);
        drop(state);
    }

    #[tokio::test]
    async fn exhausted_turn_ids_preserve_unused_script() {
        let mut provider = ScriptedProvider::new([ScriptedProviderTurn::complete_text("unused")]);
        lock_state(&provider.state).next_turn_id = u64::MAX;
        let request = model_request("exhaustion");
        for _ in 0..2 {
            let (sink, _receiver) = ProviderTurnEventSink::channel();
            let error = provider
                .run_turn(None, &request, sink, CancellationToken::new())
                .await
                .expect_err("ID exhaustion");
            assert!(matches!(error, RuntimeError::ProviderInvocation(message)
                if message == "scripted provider turn ID space exhausted"));
            let state = lock_state(&provider.state);
            assert!(state.active.is_empty());
            assert_eq!(state.requests, [] as [CapturedProviderRequest; 0]);
            assert_eq!(state.turns.len(), 1);
            drop(state);
        }
    }

    #[tokio::test]
    async fn dropping_unpolled_turn_preserves_script_and_acquires_nothing() {
        let mut provider = ScriptedProvider::new([ScriptedProviderTurn::complete_text("retained")]);
        let request = model_request("unpolled");
        let (sink, _receiver) = ProviderTurnEventSink::channel();
        drop(provider.run_turn(None, &request, sink, CancellationToken::new()));
        {
            let state = lock_state(&provider.state);
            assert!(state.active.is_empty());
            assert_eq!(state.requests, [] as [CapturedProviderRequest; 0]);
            assert_eq!(state.cancellations, [] as [String; 0]);
            assert_eq!(state.finishes, [] as [String; 0]);
            assert_eq!(state.turns.len(), 1);
            drop(state);
        }
        let response = crate::AgentRuntime::new()
            .run_text_turn(
                &mut provider,
                crate::AgentTurnRequest::new("model", "recovery"),
            )
            .await
            .expect("unused script remains runnable");
        assert_eq!(response.text, "retained");
        let state = lock_state(&provider.state);
        assert!(state.active.is_empty());
        assert_eq!(state.requests.len(), 1);
        assert_eq!(state.finishes.len(), 1);
        assert_eq!(state.cancellations, [] as [String; 0]);
        drop(state);
    }
}

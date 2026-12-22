#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
#![deny(unsafe_op_in_unsafe_fn)]

//! Plugin author SDK for Bcode native plugins.

pub mod activation;
pub mod advisory_selection;
pub mod application;
pub mod artifact_resources;
pub mod auxiliary_generation;
pub mod background_interaction;
pub mod background_job;
pub mod categorization;
pub mod child_outcome;
pub mod cli_extension;
pub mod command_service;
pub mod composer;
pub mod definition;
pub mod dispatch_notification;
pub mod generation;
pub mod harness;
pub mod host_failure;
pub mod interaction;
pub mod interaction_application;
pub mod loop_advisory;
pub mod managed_session;
pub mod milestones;
pub mod model_provider_service;
pub mod notifications;
pub mod prompt_contribution;
pub mod session_derivation;
pub mod settled_turn;
pub mod tool_service;
/// Human-friendly path presentation helpers.
pub use bcode_path_display as path;
/// Portable contributor-owned action declarations.
pub use bcode_plugin_models::keymap;
pub use bcode_plugin_models::partial_json;
#[cfg(feature = "tui")]
pub mod tui;
pub mod tui_visual;
pub mod workspace_access;
pub use workspace_access::WorkspaceContext;

/// The shared SDK, for macro expansions in plugin crates (`define_plugin!`).
#[doc(hidden)]
pub use bmux_plugin_sdk as __shared;

/// The endpoint trait every BPDL-generated client endpoint implements, which
/// [`decode_endpoint_request`] and [`endpoint_response`] serve.
pub use bmux_plugin_sdk::TypedServiceEndpoint;

pub use bcode_agent_profile::{ToolPolicyIdentity, ToolPolicyOperation, ToolPolicyPreparation};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

/// Discovery snapshot of plugin-owned manifest metadata and registered commands.
///
/// Reading this snapshot does not invoke commands or execute returned effects.
/// Missing collections decode as empty for compatibility with existing senders.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginContributions {
    #[serde(default)]
    pub commands: Vec<bcode_plugin_models::PluginOwnedCommandContribution>,
    #[serde(default)]
    pub command_contributions: Vec<bcode_command::CommandContribution>,
    #[serde(default)]
    pub config_extensions: Vec<bcode_plugin_models::PluginConfigExtension>,
    /// Enabled plugins' renderer-neutral composer declarations.
    #[serde(default)]
    pub composer_contributions: Vec<bcode_plugin_models::composer::PluginOwnedComposerContribution>,
}

/// The session-status contract generated from `bpdl/session-status.bpdl`: a plugin's active
/// status contribution to a session, which frontends show near the composer.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod session_status {
    include!(concat!(env!("OUT_DIR"), "/session_status.rs"));
}

pub use session_status::session_status::{
    SessionStatusContribution, SessionStatusRequest, SessionStatusResponse,
};

/// ABI-safe callback used by plugins to register command contributions during activation.
pub type CommandRegistrationCallback = extern "C" fn(*const u8, usize, *mut c_void);

/// ABI-safe callback used by plugins to register authentication providers during activation.
pub type AuthRegistrationCallback = extern "C" fn(*const u8, usize, *mut c_void);

/// ABI-safe callback used by plugins to emit incremental service events.
pub type ServiceEventCallback = extern "C" fn(*const u8, usize, *mut c_void);

/// Whether an invocation's consumer holds credit for its next event: `Pending` (waking the
/// context later) while its window is full, an error once the stream ended.
pub type EventReadiness =
    Arc<dyn Fn(&mut std::task::Context<'_>) -> std::task::Poll<Result<(), String>> + Send + Sync>;

/// ABI-safe callback used by plugins for one bounded invocation request/reply operation.
pub type ServiceBridgeCallback =
    extern "C" fn(*const u8, usize, *mut u8, usize, *mut usize, *mut c_void) -> i32;

/// ABI-safe callback used to wait for host cancellation for at most `timeout_ms`.
pub type ServiceCancellationWaitCallback = extern "C" fn(u64, *mut c_void) -> bool;

/// Maximum encoded bridge request accepted by the native ABI.
pub const SERVICE_BRIDGE_MAX_REQUEST_BYTES: usize = 1024 * 1024;
/// Maximum encoded artifact write. An artifact carries file content, such as an image, so it
/// may be larger than other requests; it crosses the native ABI in parts where one call is
/// bounded to less.
pub const SERVICE_BRIDGE_MAX_ARTIFACT_REQUEST_BYTES: usize = 6 * 1024 * 1024;
/// Maximum encoded bridge response accepted by the native ABI.
pub const SERVICE_BRIDGE_MAX_RESPONSE_BYTES: usize = 1024 * 1024;
/// Bridge request completed successfully.
pub const SERVICE_BRIDGE_STATUS_OK: i32 = 0;
/// Bridge request or output pointers were invalid.
pub const SERVICE_BRIDGE_STATUS_INVALID_ARGUMENT: i32 = 2;
/// Bridge response exceeded the supplied output buffer.
pub const SERVICE_BRIDGE_STATUS_RESPONSE_TOO_LARGE: i32 = 4;
/// Bridge request was cancelled.
pub const SERVICE_BRIDGE_STATUS_CANCELLED: i32 = 6;
/// Host bridge operation failed.
pub const SERVICE_BRIDGE_STATUS_FAILED: i32 = 70;

/// Cloneable cancellation state scoped to one service invocation.
#[derive(Debug, Clone)]
pub struct ServiceCancellation {
    state: Arc<ServiceCancellationState>,
    wait_callback: Option<ServiceCancellationWaitCallback>,
    wait_user_data: usize,
    shared: Option<bmux_plugin_sdk::ServiceCancellation>,
}

#[derive(Debug)]
struct ServiceCancellationState {
    cancelled: Arc<AtomicBool>,
    mutex: Mutex<()>,
    wakeup: Condvar,
    // Async observers woken by `cancel` on this handle or any clone.
    wakers: Mutex<Vec<std::task::Waker>>,
    // Shared runtime tokens handed out by `link_shared`, cancelled with this state.
    linked: Mutex<Vec<bmux_plugin_sdk::ServiceCancellation>>,
}

impl Default for ServiceCancellation {
    fn default() -> Self {
        Self::new(Arc::new(AtomicBool::new(false)))
    }
}

impl ServiceCancellation {
    /// Create cancellation state from a shared flag.
    #[must_use]
    pub fn new(cancelled: Arc<AtomicBool>) -> Self {
        Self {
            state: Arc::new(ServiceCancellationState {
                cancelled,
                mutex: Mutex::new(()),
                wakeup: Condvar::new(),
                wakers: Mutex::new(Vec::new()),
                linked: Mutex::new(Vec::new()),
            }),
            wait_callback: None,
            wait_user_data: 0,
            shared: None,
        }
    }

    /// Create cancellation state backed by an ABI wait callback.
    #[must_use]
    pub fn from_wait_callback(
        callback: Option<ServiceCancellationWaitCallback>,
        user_data: *mut c_void,
    ) -> Self {
        Self {
            wait_callback: callback,
            wait_user_data: user_data as usize,
            ..Self::default()
        }
    }

    /// Retain the shared runtime's live cancellation authority.
    #[must_use]
    pub fn from_shared(shared: bmux_plugin_sdk::ServiceCancellation) -> Self {
        Self {
            shared: Some(shared),
            ..Self::default()
        }
    }

    /// A shared runtime token that observes this state: cancelled by [`Self::cancel`] on
    /// this handle or any clone, and already cancelled when this state is. A handle that
    /// retains a shared runtime token hands out that token itself.
    #[must_use]
    pub fn link_shared(&self) -> bmux_plugin_sdk::ServiceCancellation {
        if let Some(shared) = &self.shared {
            return shared.clone();
        }
        let linked = bmux_plugin_sdk::ServiceCancellation::new();
        let mut tokens = self
            .state
            .linked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Checked under the registration lock: `cancel` stores the flag before draining.
        if self.is_cancelled() {
            linked.cancel();
        } else {
            tokens.push(linked.clone());
        }
        drop(tokens);
        linked
    }

    /// Request cancellation and wake threads blocked on this state.
    pub fn cancel(&self) {
        if let Some(shared) = &self.shared {
            shared.cancel();
        }
        // Serialize the predicate update with the waiter's check-and-sleep transition.
        // Otherwise notification can be lost after its check but before it starts waiting.
        let guard = self
            .state
            .mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.state.cancelled.store(true, Ordering::SeqCst);
        self.state.wakeup.notify_all();
        drop(guard);
        let wakers = std::mem::take(
            &mut *self
                .state
                .wakers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for waker in wakers {
            waker.wake();
        }
        let linked = std::mem::take(
            &mut *self
                .state
                .linked
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for token in linked {
            token.cancel();
        }
    }

    /// Resolve once cancellation is requested, without a timer.
    ///
    /// `cancel` on this handle or any clone wakes the future. Flags shared with
    /// an external source (a shared runtime token or an ABI wait callback)
    /// expose no wake, so their state is observed whenever the future is polled.
    pub fn cancelled(&self) -> impl std::future::Future<Output = ()> + Send + '_ {
        std::future::poll_fn(move |context| {
            if self.is_cancelled() {
                return std::task::Poll::Ready(());
            }
            let mut wakers = self
                .state
                .wakers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Re-check under the registration lock: `cancel` stores the flag
            // before draining wakers, so no wake is lost between the checks.
            if self.is_cancelled() {
                return std::task::Poll::Ready(());
            }
            if !wakers.iter().any(|waker| waker.will_wake(context.waker())) {
                wakers.push(context.waker().clone());
            }
            drop(wakers);
            std::task::Poll::Pending
        })
    }

    /// Return whether host cancellation has been requested.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.shared
            .as_ref()
            .is_some_and(bmux_plugin_sdk::ServiceCancellation::is_cancelled)
            || self.state.cancelled.load(Ordering::SeqCst)
            || self
                .wait_callback
                .is_some_and(|callback| callback(0, self.wait_user_data as *mut c_void))
    }

    /// Block until cancellation is requested or `timeout` elapses.
    ///
    /// Returns `true` when cancellation was requested.
    #[must_use]
    pub fn wait_cancelled(&self, timeout: Duration) -> bool {
        if let Some(callback) = self.wait_callback {
            let timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
            return callback(timeout_ms, self.wait_user_data as *mut c_void);
        }
        if self.is_cancelled() {
            return true;
        }
        let deadline = Instant::now() + timeout;
        let mut guard = self
            .state
            .mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if self.is_cancelled() {
                drop(guard);
                return true;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                drop(guard);
                return false;
            }
            let (next_guard, wait) = self
                .state
                .wakeup
                .wait_timeout(
                    guard,
                    if self.shared.is_some() {
                        remaining.min(Duration::from_millis(10))
                    } else {
                        remaining
                    },
                )
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard = next_guard;
            if wait.timed_out() && Instant::now() >= deadline && !self.is_cancelled() {
                drop(guard);
                return false;
            }
        }
    }
}

/// Cloneable command registrar scoped to plugin activation.
///
/// Registrars cannot leave the activation thread or be shared between threads.
///
/// ```compile_fail
/// fn require_send<T: Send>() {}
/// require_send::<bcode_plugin_sdk::CommandRegistrar>();
/// ```
///
/// ```compile_fail
/// fn require_sync<T: Sync>() {}
/// require_sync::<bcode_plugin_sdk::CommandRegistrar>();
/// ```
#[derive(Debug, Clone, Default)]
pub struct CommandRegistrar {
    collected: Option<Arc<Mutex<Vec<bcode_command::CommandContribution>>>>,
    callback: Option<CommandRegistrationCallback>,
    user_data: usize,
    not_send_or_sync: PhantomData<Rc<()>>,
}

impl CommandRegistrar {
    pub(crate) fn collect(into: Arc<Mutex<Vec<bcode_command::CommandContribution>>>) -> Self {
        Self {
            collected: Some(into),
            ..Self::default()
        }
    }

    /// Create a registrar from raw ABI callback parts.
    #[must_use]
    pub fn new(callback: Option<CommandRegistrationCallback>, user_data: *mut c_void) -> Self {
        Self {
            callback,
            user_data: user_data as usize,
            not_send_or_sync: PhantomData,
            collected: None,
        }
    }

    /// Return whether command registration is available.
    #[must_use]
    pub fn is_available(&self) -> bool {
        self.callback.is_some() || self.collected.is_some()
    }

    /// Register a command contribution with the host.
    ///
    /// # Errors
    ///
    /// Returns an error if the contribution cannot be serialized.
    pub fn register(
        &self,
        contribution: &bcode_command::CommandContribution,
    ) -> Result<(), serde_json::Error> {
        if let Some(collected) = &self.collected {
            collected
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(contribution.clone());
            return Ok(());
        }
        let payload = serde_json::to_vec(contribution)?;
        if let Some(callback) = self.callback {
            callback(
                payload.as_ptr(),
                payload.len(),
                self.user_data as *mut c_void,
            );
        }
        Ok(())
    }
}

/// Cloneable authentication-provider registrar scoped to plugin activation.
///
/// Registrars cannot leave the activation thread or be shared between threads.
///
/// ```compile_fail
/// fn require_send<T: Send>() {}
/// require_send::<bcode_plugin_sdk::AuthRegistrar>();
/// ```
///
/// ```compile_fail
/// fn require_sync<T: Sync>() {}
/// require_sync::<bcode_plugin_sdk::AuthRegistrar>();
/// ```
#[derive(Debug, Clone, Default)]
pub struct AuthRegistrar {
    collected: Option<Arc<Mutex<Vec<bcode_provider_auth_models::AuthProviderContribution>>>>,
    callback: Option<AuthRegistrationCallback>,
    user_data: usize,
    not_send_or_sync: PhantomData<Rc<()>>,
}

impl AuthRegistrar {
    pub(crate) fn collect(
        into: Arc<Mutex<Vec<bcode_provider_auth_models::AuthProviderContribution>>>,
    ) -> Self {
        Self {
            collected: Some(into),
            ..Self::default()
        }
    }

    /// Create a registrar from raw ABI callback parts.
    #[must_use]
    pub fn new(callback: Option<AuthRegistrationCallback>, user_data: *mut c_void) -> Self {
        Self {
            callback,
            user_data: user_data as usize,
            not_send_or_sync: PhantomData,
            collected: None,
        }
    }

    /// Return whether authentication-provider registration is available.
    #[must_use]
    pub fn is_available(&self) -> bool {
        self.callback.is_some() || self.collected.is_some()
    }

    /// Register an authentication provider contribution with the host.
    ///
    /// # Errors
    ///
    /// Returns an error if the contribution cannot be serialized.
    pub fn register(
        &self,
        contribution: &bcode_provider_auth_models::AuthProviderContribution,
    ) -> Result<(), serde_json::Error> {
        if let Some(collected) = &self.collected {
            collected
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(contribution.clone());
            return Ok(());
        }
        let payload = serde_json::to_vec(contribution)?;
        if let Some(callback) = self.callback {
            callback(
                payload.as_ptr(),
                payload.len(),
                self.user_data as *mut c_void,
            );
        }
        Ok(())
    }
}

/// Cloneable event emitter scoped to one service invocation.
///
/// Events flow under the consumer's credit window: [`Self::try_emit`] waits (parking the
/// calling thread) until the consumer holds credit for the next event, so a slow consumer
/// suspends the producer instead of queueing without a bound, and nothing is dropped.
#[derive(Clone, Default)]
pub struct ServiceEventEmitter {
    callback: Option<ServiceEventCallback>,
    user_data: usize,
    readiness: Option<EventReadiness>,
    shared: Option<(
        bmux_plugin_sdk::PluginInvocationId,
        bmux_plugin_sdk::ServiceEventSinkHandle,
    )>,
    // The typed `invoke_tool` event sink a generated provider receives.
    tool_events:
        Option<bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink<bcode_tool::ToolEvent>>,
}

impl std::fmt::Debug for ServiceEventEmitter {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ServiceEventEmitter")
            .field("callback", &self.callback.is_some())
            .field("credit", &self.readiness.is_some())
            .field("shared", &self.shared)
            .field("tool_events", &self.tool_events.is_some())
            .finish_non_exhaustive()
    }
}

/// Wakes a thread parked waiting for event credit.
struct ParkedThread(std::thread::Thread);

impl std::task::Wake for ParkedThread {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

/// Park the calling thread until `poll` is ready.
pub(crate) fn park_until_ready<T>(
    mut poll: impl FnMut(&mut std::task::Context<'_>) -> std::task::Poll<T>,
) -> T {
    let waker = std::task::Waker::from(Arc::new(ParkedThread(std::thread::current())));
    let mut cx = std::task::Context::from_waker(&waker);
    loop {
        match poll(&mut cx) {
            std::task::Poll::Ready(value) => return value,
            // A spurious unpark only polls again.
            std::task::Poll::Pending => std::thread::park(),
        }
    }
}

impl ServiceEventEmitter {
    /// Create an emitter from raw ABI callback parts.
    #[must_use]
    pub fn new(callback: Option<ServiceEventCallback>, user_data: *mut c_void) -> Self {
        Self {
            callback,
            user_data: user_data as usize,
            readiness: None,
            shared: None,
            tool_events: None,
        }
    }

    /// Emit through the typed `invoke_tool` event sink a generated tool provider receives.
    /// Payloads are the contract's event frames ([`bcode_tool::encode_tool_event`]); the
    /// sink's credit window bounds emission.
    #[must_use]
    pub fn from_tool_events(
        sink: bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink<bcode_tool::ToolEvent>,
    ) -> Self {
        Self {
            tool_events: Some(sink),
            ..Self::default()
        }
    }

    /// Bound a callback emitter by its consumer's credit window.
    #[must_use]
    pub fn with_readiness(mut self, readiness: EventReadiness) -> Self {
        self.readiness = Some(readiness);
        self
    }

    /// Retain an invocation-scoped event sink without pointer-backed identity.
    ///
    /// The sink's own readiness is the credit window.
    #[must_use]
    pub fn from_shared(
        invocation: bmux_plugin_sdk::PluginInvocationId,
        sink: bmux_plugin_sdk::ServiceEventSinkHandle,
    ) -> Self {
        Self {
            shared: Some((invocation, sink)),
            ..Self::default()
        }
    }

    /// Return whether this invocation supports incremental events.
    #[must_use]
    pub fn is_available(&self) -> bool {
        self.callback.is_some() || self.shared.is_some() || self.tool_events.is_some()
    }

    /// Whether the consumer holds credit for the next event.
    ///
    /// # Errors
    /// Returns an error once the stream ended (a consumer that finished or went away).
    pub fn poll_ready(
        &self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), String>> {
        if let Some((_, sink)) = &self.shared {
            return sink
                .poll_ready(cx)
                .map_err(|_| "invocation event stream ended".to_owned());
        }
        if let Some(sink) = &self.tool_events {
            return sink
                .poll_ready(cx)
                .map_err(|_| "invocation event stream ended".to_owned());
        }
        self.readiness
            .as_ref()
            .map_or(std::task::Poll::Ready(Ok(())), |ready| ready(cx))
    }

    /// Park the calling thread until the consumer holds credit for the next event.
    fn wait_ready(&self) -> Result<(), String> {
        park_until_ready(|cx| self.poll_ready(cx))
    }

    /// Emit an incremental service event payload.
    ///
    /// This is the low-level escape hatch for advanced service event schemas. Tool execution
    /// progress should normally use [`TransientProgressPublisher`], which fixes transient
    /// persistence and progress placement while enforcing host limits.
    pub fn emit(&self, payload: &[u8]) {
        // Compatibility entrypoint cannot expose sink rejection. New callers
        // and publishers use try_emit so rejected commits do not advance state.
        let _ = self.try_emit(payload);
    }

    /// Emit once the consumer holds credit, surfacing rejection by the invocation sink.
    ///
    /// # Errors
    /// Returns an error when unavailable, when the stream ended while waiting, or when the
    /// shared host rejects the event.
    pub fn try_emit(&self, payload: &[u8]) -> Result<(), String> {
        if !self.is_available() {
            return Err("invocation event sink is unavailable".to_owned());
        }
        self.wait_ready()?;
        self.emit_now(payload)
    }

    /// Deliver one event without waiting for credit: the hand-off of an adapter whose caller
    /// already waited (see [`Self::poll_ready`]).
    ///
    /// # Errors
    /// Returns an error when unavailable or when the shared host rejects the event.
    pub fn emit_now(&self, payload: &[u8]) -> Result<(), String> {
        if let Some(sink) = &self.tool_events {
            let event = bmux_plugin_sdk::decode_service_message::<
                bcode_tool::contract::client::InvokeToolEvent,
            >(payload)
            .map_err(|_| "invocation event is not a tool event frame".to_owned())?;
            return sink
                .try_emit(event)
                .map_err(|_| "invocation event was rejected".to_owned());
        }
        if let Some((invocation_id, sink)) = &self.shared {
            return sink
                .emit_event(bmux_plugin_sdk::ServiceEvent {
                    invocation_id: invocation_id.clone(),
                    payload: payload.to_vec(),
                })
                .map_err(|_| "invocation event was rejected".to_owned());
        }
        self.callback.map_or_else(
            || Err("invocation event sink is unavailable".to_owned()),
            |callback| {
                callback(
                    payload.as_ptr(),
                    payload.len(),
                    self.user_data as *mut c_void,
                );
                Ok(())
            },
        )
    }
}

unsafe impl Send for ServiceEventEmitter {}
unsafe impl Sync for ServiceEventEmitter {}

/// Default maximum encoded transient progress envelope accepted by the host.
pub const DEFAULT_TRANSIENT_PROGRESS_MAX_ENCODED_BYTES: usize = 256 * 1024;
/// Default producer cadence for replaceable transient progress snapshots.
pub const DEFAULT_TRANSIENT_PROGRESS_MIN_INTERVAL_MS: u64 = 50;

/// Host-advertised bounds for transient plugin progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransientProgressLimits {
    /// Maximum encoded contribution envelope size.
    pub max_encoded_bytes: usize,
    /// Minimum interval between non-terminal producer updates.
    pub min_interval_ms: u64,
}

impl Default for TransientProgressLimits {
    fn default() -> Self {
        Self {
            max_encoded_bytes: DEFAULT_TRANSIENT_PROGRESS_MAX_ENCODED_BYTES,
            min_interval_ms: DEFAULT_TRANSIENT_PROGRESS_MIN_INTERVAL_MS,
        }
    }
}

/// Failure returned while publishing an invocation-owned presentation update.
#[derive(Debug)]
pub enum PresentationUpdateError {
    /// The host rejected the event; no presentation revision was committed.
    EventRejected(String),
    /// The host did not provide an incremental event callback.
    Unavailable,
    /// The invocation was cancelled before publication.
    Cancelled,
    /// No later monotonic revision can be represented.
    RevisionExhausted,
    /// Typed payload or update serialization failed.
    Encode(serde_json::Error),
    /// The encoded update exceeded the host-advertised bound.
    TooLarge { actual: usize, maximum: usize },
}

impl std::fmt::Display for PresentationUpdateError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EventRejected(message) => formatter.write_str(message),
            Self::Unavailable => formatter.write_str("presentation updates are unavailable"),
            Self::Cancelled => formatter.write_str("presentation update was cancelled"),
            Self::RevisionExhausted => formatter.write_str("presentation revision exhausted"),
            Self::Encode(error) => {
                write!(formatter, "presentation update encoding failed: {error}")
            }
            Self::TooLarge { actual, maximum } => write!(
                formatter,
                "encoded presentation update contains {actual} bytes but maximum is {maximum}"
            ),
        }
    }
}

impl std::error::Error for PresentationUpdateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Encode(error) => Some(error),
            Self::EventRejected(_)
            | Self::Unavailable
            | Self::Cancelled
            | Self::RevisionExhausted
            | Self::TooLarge { .. } => None,
        }
    }
}

impl From<serde_json::Error> for PresentationUpdateError {
    fn from(error: serde_json::Error) -> Self {
        Self::Encode(error)
    }
}

/// `event` as the `invoke_tool` operation's typed event frame.
fn tool_event_frame(event: &bcode_tool::TypedToolEvent) -> Result<Vec<u8>, serde_json::Error> {
    bcode_tool::encode_tool_event(event).map_err(<serde_json::Error as serde::ser::Error>::custom)
}

/// Small replace-oriented publisher for one invocation-owned primary presentation.
///
/// Every successful call emits one monotonic replacement. Invocation lifecycle closure is owned
/// by the host; plugin code does not remove or promote this presentation at completion.
#[derive(Debug, Clone)]
pub struct PrimaryPresentationPublisher {
    events: ServiceEventEmitter,
    invocation_id: String,
    producer_id: String,
    generation: u64,
    revision: u64,
    schema: String,
    schema_version: u32,
    retention: bcode_tool::ToolPresentationRetention,
    limits: TransientProgressLimits,
    cancellation: ServiceCancellation,
    last_emitted_at: Option<Instant>,
}

impl PrimaryPresentationPublisher {
    /// Create a primary presentation publisher using host limits and cancellation.
    #[must_use]
    #[allow(clippy::too_many_arguments)] // Identity, schema, and host policy are explicit.
    pub fn with_limits_and_cancellation(
        events: ServiceEventEmitter,
        invocation_id: impl Into<String>,
        producer_id: impl Into<String>,
        schema: impl Into<String>,
        schema_version: u32,
        retention: bcode_tool::ToolPresentationRetention,
        limits: TransientProgressLimits,
        cancellation: ServiceCancellation,
    ) -> Self {
        Self {
            events,
            invocation_id: invocation_id.into(),
            producer_id: producer_id.into(),
            generation: 0,
            revision: 0,
            schema: schema.into(),
            schema_version,
            retention,
            limits,
            cancellation,
            last_emitted_at: None,
        }
    }

    /// Return whether the producer cadence permits another replacement now.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.events.is_available()
            && !self.cancellation.is_cancelled()
            && self.last_emitted_at.is_none_or(|emitted_at| {
                emitted_at.elapsed() >= Duration::from_millis(self.limits.min_interval_ms)
            })
    }

    /// Replace the current primary payload while changing its producer-owned visual schema.
    ///
    /// This keeps primary identity and revision continuity while allowing one invocation to move
    /// from a compact request visual to a richer result visual.
    ///
    /// # Errors
    ///
    /// Returns an error when updates are unavailable, cancelled, oversized, exhausted, or cannot
    /// be encoded.
    pub fn replace_as<T: Serialize + ?Sized>(
        &mut self,
        schema: impl Into<String>,
        schema_version: u32,
        payload: &T,
    ) -> Result<u64, PresentationUpdateError> {
        self.replace_value_as(
            serde_json::to_value(payload)?,
            None,
            schema.into(),
            schema_version,
        )
    }

    /// Replace the current primary payload and artifact while changing its visual schema.
    ///
    /// # Errors
    ///
    /// Returns an error when updates are unavailable, cancelled, oversized, exhausted, or cannot
    /// be encoded.
    pub fn replace_with_artifact_as<T: Serialize + ?Sized>(
        &mut self,
        schema: impl Into<String>,
        schema_version: u32,
        payload: &T,
        artifact: bcode_tool::ToolContributionArtifact,
    ) -> Result<u64, PresentationUpdateError> {
        self.replace_value_as(
            serde_json::to_value(payload)?,
            Some(artifact),
            schema.into(),
            schema_version,
        )
    }

    /// Replace the current primary payload and artifact under another schema when cadence permits.
    /// Finalized artifacts bypass cadence.
    ///
    /// # Errors
    ///
    /// Returns an error when updates are unavailable, cancelled, oversized, exhausted, or cannot
    /// be encoded.
    pub fn replace_with_artifact_as_if_ready<T: Serialize + ?Sized>(
        &mut self,
        schema: impl Into<String>,
        schema_version: u32,
        payload: &T,
        artifact: bcode_tool::ToolContributionArtifact,
    ) -> Result<Option<u64>, PresentationUpdateError> {
        let schema = schema.into();
        if artifact.finalized {
            return self
                .replace_with_artifact_as(schema, schema_version, payload, artifact)
                .map(Some);
        }
        if !self.is_ready() {
            if self.cancellation.is_cancelled() {
                return Err(PresentationUpdateError::Cancelled);
            }
            if !self.events.is_available() {
                return Err(PresentationUpdateError::Unavailable);
            }
            return Ok(None);
        }
        self.replace_with_artifact_as(schema, schema_version, payload, artifact)
            .map(Some)
    }

    /// Replace the current primary payload and return its revision.
    ///
    /// # Errors
    ///
    /// Returns an error when updates are unavailable, cancelled, oversized, exhausted, or cannot
    /// be encoded.
    pub fn replace<T: Serialize + ?Sized>(
        &mut self,
        payload: &T,
    ) -> Result<u64, PresentationUpdateError> {
        self.replace_value(serde_json::to_value(payload)?, None)
    }

    /// Replace the current primary payload with an artifact revision.
    ///
    /// # Errors
    ///
    /// Returns an error when updates are unavailable, cancelled, oversized, exhausted, or cannot
    /// be encoded.
    pub fn replace_with_artifact<T: Serialize + ?Sized>(
        &mut self,
        payload: &T,
        artifact: bcode_tool::ToolContributionArtifact,
    ) -> Result<u64, PresentationUpdateError> {
        self.replace_value(serde_json::to_value(payload)?, Some(artifact))
    }

    /// Replace the current primary payload only when the cadence permits it.
    ///
    /// Returns `Ok(None)` without serializing when an update is intentionally coalesced.
    ///
    /// # Errors
    ///
    /// Returns an error when updates are unavailable, cancelled, oversized, exhausted, or cannot
    /// be encoded.
    pub fn replace_if_ready<T: Serialize + ?Sized>(
        &mut self,
        payload: &T,
    ) -> Result<Option<u64>, PresentationUpdateError> {
        if !self.is_ready() {
            if self.cancellation.is_cancelled() {
                return Err(PresentationUpdateError::Cancelled);
            }
            if !self.events.is_available() {
                return Err(PresentationUpdateError::Unavailable);
            }
            return Ok(None);
        }
        self.replace(payload).map(Some)
    }

    /// Replace the current primary payload and artifact only when cadence permits it.
    ///
    /// Finalized artifacts bypass cadence so the last complete checkpoint is emitted before the
    /// invocation returns. Returns `Ok(None)` without serializing other coalesced updates.
    ///
    /// # Errors
    ///
    /// Returns an error when updates are unavailable, cancelled, oversized, exhausted, or cannot
    /// be encoded.
    pub fn replace_with_artifact_if_ready<T: Serialize + ?Sized>(
        &mut self,
        payload: &T,
        artifact: bcode_tool::ToolContributionArtifact,
    ) -> Result<Option<u64>, PresentationUpdateError> {
        if artifact.finalized {
            return self.replace_with_artifact(payload, artifact).map(Some);
        }
        if !self.is_ready() {
            if self.cancellation.is_cancelled() {
                return Err(PresentationUpdateError::Cancelled);
            }
            if !self.events.is_available() {
                return Err(PresentationUpdateError::Unavailable);
            }
            return Ok(None);
        }
        self.replace_with_artifact(payload, artifact).map(Some)
    }

    /// Return the last successfully emitted revision.
    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    fn replace_value(
        &mut self,
        payload: serde_json::Value,
        artifact: Option<bcode_tool::ToolContributionArtifact>,
    ) -> Result<u64, PresentationUpdateError> {
        self.replace_value_as(payload, artifact, self.schema.clone(), self.schema_version)
    }

    fn replace_value_as(
        &mut self,
        payload: serde_json::Value,
        artifact: Option<bcode_tool::ToolContributionArtifact>,
        schema: String,
        schema_version: u32,
    ) -> Result<u64, PresentationUpdateError> {
        if self.cancellation.is_cancelled() {
            return Err(PresentationUpdateError::Cancelled);
        }
        if !self.events.is_available() {
            return Err(PresentationUpdateError::Unavailable);
        }
        let revision = self
            .revision
            .checked_add(1)
            .ok_or(PresentationUpdateError::RevisionExhausted)?;
        let update = bcode_tool::ToolPresentationUpdate {
            invocation_id: self.invocation_id.clone(),
            producer_id: self.producer_id.clone(),
            generation: self.generation,
            revision,
            identity: bcode_tool::ToolPresentationIdentity::Primary,
            retention: self.retention,
            schema: schema.clone(),
            schema_version,
            artifact,
            payload,
        };
        let encoded = tool_event_frame(&bcode_tool::TypedToolEvent::Presentation(update))?;
        if encoded.len() > self.limits.max_encoded_bytes {
            return Err(PresentationUpdateError::TooLarge {
                actual: encoded.len(),
                maximum: self.limits.max_encoded_bytes,
            });
        }
        self.events
            .try_emit(&encoded)
            .map_err(PresentationUpdateError::EventRejected)?;
        self.schema = schema;
        self.schema_version = schema_version;
        self.revision = revision;
        self.last_emitted_at = Some(Instant::now());
        Ok(revision)
    }
}

/// Failure returned while publishing transient plugin progress.
#[derive(Debug)]
pub enum TransientProgressError {
    /// The host rejected the event; no progress sequence was committed.
    EventRejected(String),
    /// The host did not provide an incremental event callback.
    Unavailable,
    /// The invocation was cancelled before publication.
    Cancelled,
    /// The progress scope has already emitted terminal cleanup.
    Finished,
    /// No later monotonic sequence can be represented.
    SequenceExhausted,
    /// Typed payload or envelope serialization failed.
    Encode(serde_json::Error),
    /// The encoded envelope exceeded the host-advertised bound.
    TooLarge { actual: usize, maximum: usize },
}

impl std::fmt::Display for TransientProgressError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EventRejected(message) => formatter.write_str(message),
            Self::Unavailable => formatter.write_str("transient progress events are unavailable"),
            Self::Cancelled => formatter.write_str("transient progress invocation was cancelled"),
            Self::Finished => formatter.write_str("transient progress scope is already finished"),
            Self::SequenceExhausted => {
                formatter.write_str("transient progress sequence is exhausted")
            }
            Self::Encode(error) => write!(formatter, "transient progress encoding failed: {error}"),
            Self::TooLarge { actual, maximum } => write!(
                formatter,
                "transient progress envelope contains {actual} bytes but maximum is {maximum}"
            ),
        }
    }
}

impl std::error::Error for TransientProgressError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Encode(error) => Some(error),
            Self::EventRejected(_)
            | Self::Unavailable
            | Self::Cancelled
            | Self::Finished
            | Self::SequenceExhausted
            | Self::TooLarge { .. } => None,
        }
    }
}

impl From<serde_json::Error> for TransientProgressError {
    fn from(error: serde_json::Error) -> Self {
        Self::Encode(error)
    }
}

/// Scoped producer for one replaceable live tool progress contribution.
///
/// The publisher fixes progress placement and transient persistence so plugin authors cannot
/// accidentally make intermediate state durable. Each successful mutation receives the next
/// monotonic sequence number. Host-advertised byte and cadence limits are enforced before the
/// payload crosses the plugin ABI. Call [`Self::finish`] at every terminal boundary; the host also
/// clears remaining transient state when the invocation terminates unexpectedly.
#[derive(Debug, Clone)]
pub struct TransientProgressPublisher {
    events: ServiceEventEmitter,
    invocation_id: String,
    contribution_id: String,
    producer_id: String,
    schema: String,
    schema_version: u32,
    sequence: u64,
    finished: bool,
    limits: TransientProgressLimits,
    cancellation: ServiceCancellation,
    last_emitted_at: Option<Instant>,
}

impl TransientProgressPublisher {
    /// Create a scoped transient progress publisher.
    #[must_use]
    pub fn new(
        events: ServiceEventEmitter,
        invocation_id: impl Into<String>,
        contribution_id: impl Into<String>,
        producer_id: impl Into<String>,
        schema: impl Into<String>,
        schema_version: u32,
    ) -> Self {
        Self {
            events,
            invocation_id: invocation_id.into(),
            contribution_id: contribution_id.into(),
            producer_id: producer_id.into(),
            schema: schema.into(),
            schema_version,
            sequence: 0,
            finished: false,
            limits: TransientProgressLimits::default(),
            cancellation: ServiceCancellation::default(),
            last_emitted_at: None,
        }
    }

    /// Create a scoped publisher using host-advertised progress limits.
    #[must_use]
    pub fn with_limits(
        events: ServiceEventEmitter,
        invocation_id: impl Into<String>,
        contribution_id: impl Into<String>,
        producer_id: impl Into<String>,
        schema: impl Into<String>,
        schema_version: u32,
        limits: TransientProgressLimits,
    ) -> Self {
        Self::with_limits_and_cancellation(
            events,
            invocation_id,
            contribution_id,
            producer_id,
            schema,
            schema_version,
            limits,
            ServiceCancellation::default(),
        )
    }

    /// Create a scoped publisher using host limits and invocation cancellation.
    #[must_use]
    #[allow(clippy::too_many_arguments)] // Identity and host policy remain explicit at construction.
    pub fn with_limits_and_cancellation(
        events: ServiceEventEmitter,
        invocation_id: impl Into<String>,
        contribution_id: impl Into<String>,
        producer_id: impl Into<String>,
        schema: impl Into<String>,
        schema_version: u32,
        limits: TransientProgressLimits,
        cancellation: ServiceCancellation,
    ) -> Self {
        Self {
            events,
            invocation_id: invocation_id.into(),
            contribution_id: contribution_id.into(),
            producer_id: producer_id.into(),
            schema: schema.into(),
            schema_version,
            sequence: 0,
            finished: false,
            limits,
            cancellation,
            last_emitted_at: None,
        }
    }

    /// Return the host-advertised bounds applied by this publisher.
    #[must_use]
    pub const fn limits(&self) -> TransientProgressLimits {
        self.limits
    }

    /// Return whether a non-terminal snapshot can be emitted at the configured cadence.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        !self.finished
            && !self.cancellation.is_cancelled()
            && self.events.is_available()
            && self.last_emitted_at.is_none_or(|emitted_at| {
                emitted_at.elapsed() >= Duration::from_millis(self.limits.min_interval_ms)
            })
    }

    /// Publish a replacement snapshot and return its sequence.
    ///
    /// # Errors
    ///
    /// Returns an error when progress is unavailable, finished, oversized, exhausted, or cannot
    /// be encoded.
    pub fn upsert<T: Serialize + ?Sized>(
        &mut self,
        payload: &T,
    ) -> Result<u64, TransientProgressError> {
        let payload = serde_json::to_value(payload)?;
        self.emit(bcode_tool::ToolContributionOperation::Upsert, payload, None)
    }

    /// Publish a replacement snapshot carrying one host-readable live artifact reference.
    ///
    /// # Errors
    ///
    /// Returns an error when progress is unavailable, finished, oversized, exhausted, or cannot
    /// be encoded.
    pub fn upsert_with_artifact<T: Serialize + ?Sized>(
        &mut self,
        payload: &T,
        artifact: bcode_tool::ToolContributionArtifact,
    ) -> Result<u64, TransientProgressError> {
        let payload = serde_json::to_value(payload)?;
        self.emit(
            bcode_tool::ToolContributionOperation::Upsert,
            payload,
            Some(artifact),
        )
    }

    /// Append one producer-defined bounded payload batch and return its sequence.
    ///
    /// High-rate append schemas must remain latest-state materializable by the host; this API does
    /// not make append history durable.
    ///
    /// # Errors
    ///
    /// Returns an error when progress is unavailable, finished, oversized, exhausted, or cannot
    /// be encoded.
    pub fn append<T: Serialize + ?Sized>(
        &mut self,
        payload: &T,
    ) -> Result<u64, TransientProgressError> {
        let payload = serde_json::to_value(payload)?;
        self.emit(bcode_tool::ToolContributionOperation::Append, payload, None)
    }

    /// Publish a replacement snapshot only when the configured producer cadence permits it.
    ///
    /// Returns `Ok(None)` when an update is intentionally skipped before serialization.
    ///
    /// # Errors
    ///
    /// Returns an error when progress is unavailable, finished, oversized, exhausted, or cannot
    /// be encoded.
    pub fn upsert_if_ready<T: Serialize + ?Sized>(
        &mut self,
        payload: &T,
    ) -> Result<Option<u64>, TransientProgressError> {
        if !self.is_ready() {
            if self.finished {
                return Err(TransientProgressError::Finished);
            }
            if self.cancellation.is_cancelled() {
                return Err(TransientProgressError::Cancelled);
            }
            if !self.events.is_available() {
                return Err(TransientProgressError::Unavailable);
            }
            return Ok(None);
        }
        self.upsert(payload).map(Some)
    }

    /// Publish a live artifact snapshot only when the configured producer cadence permits it.
    ///
    /// Returns `Ok(None)` when an update is intentionally skipped before serialization.
    ///
    /// # Errors
    ///
    /// Returns an error when progress is unavailable, cancelled, finished, oversized, exhausted,
    /// or cannot be encoded.
    pub fn upsert_with_artifact_if_ready<T: Serialize + ?Sized>(
        &mut self,
        payload: &T,
        artifact: bcode_tool::ToolContributionArtifact,
    ) -> Result<Option<u64>, TransientProgressError> {
        if artifact.finalized {
            return self.upsert_with_artifact(payload, artifact).map(Some);
        }
        if !self.is_ready() {
            if self.finished {
                return Err(TransientProgressError::Finished);
            }
            if self.cancellation.is_cancelled() {
                return Err(TransientProgressError::Cancelled);
            }
            if !self.events.is_available() {
                return Err(TransientProgressError::Unavailable);
            }
            return Ok(None);
        }
        self.upsert_with_artifact(payload, artifact).map(Some)
    }

    /// Remove the active progress contribution and return its terminal sequence.
    ///
    /// Repeated calls are idempotent and return the last emitted sequence.
    ///
    /// # Errors
    ///
    /// Returns an error when progress is unavailable, oversized, exhausted, or the removal
    /// envelope cannot be encoded.
    pub fn finish(&mut self) -> Result<u64, TransientProgressError> {
        if self.finished {
            return Ok(self.sequence);
        }
        let sequence = self.emit(
            bcode_tool::ToolContributionOperation::Remove,
            serde_json::Value::Null,
            None,
        )?;
        self.finished = true;
        Ok(sequence)
    }

    /// Return the last successfully emitted sequence.
    #[must_use]
    pub const fn sequence(&self) -> u64 {
        self.sequence
    }

    fn emit(
        &mut self,
        operation: bcode_tool::ToolContributionOperation,
        payload: serde_json::Value,
        artifact: Option<bcode_tool::ToolContributionArtifact>,
    ) -> Result<u64, TransientProgressError> {
        if self.finished {
            return Err(TransientProgressError::Finished);
        }
        if self.cancellation.is_cancelled()
            && operation != bcode_tool::ToolContributionOperation::Remove
        {
            return Err(TransientProgressError::Cancelled);
        }
        if !self.events.is_available() {
            return Err(TransientProgressError::Unavailable);
        }
        let sequence = self
            .sequence
            .checked_add(1)
            .ok_or(TransientProgressError::SequenceExhausted)?;
        let event = bcode_tool::ToolContributionEvent {
            invocation_id: self.invocation_id.clone(),
            contribution_id: self.contribution_id.clone(),
            sequence,
            producer_id: self.producer_id.clone(),
            schema: self.schema.clone(),
            schema_version: self.schema_version,
            operation,
            persistence: bcode_tool::ToolContributionPersistence::Transient,
            artifact,
            payload,
        };
        let envelope = bcode_tool::ToolContributionEnvelope::new(
            bcode_tool::ToolContributionPlacement::Progress,
            event,
        );
        let encoded =
            tool_event_frame(&bcode_tool::TypedToolEvent::ContributionEnvelope(envelope))?;
        if encoded.len() > self.limits.max_encoded_bytes {
            return Err(TransientProgressError::TooLarge {
                actual: encoded.len(),
                maximum: self.limits.max_encoded_bytes,
            });
        }
        self.events
            .try_emit(&encoded)
            .map_err(TransientProgressError::EventRejected)?;
        self.sequence = sequence;
        self.last_emitted_at = Some(Instant::now());
        Ok(sequence)
    }
}

/// Renderer- and transport-neutral request routed through the native invocation bridge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ServiceBridgeRequest {
    /// Request a correlated external exchange.
    Exchange(bcode_tool::ToolExchangeRequest),
    /// Wait for the next unsolicited invocation input.
    ReceiveInput {
        invocation_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
    /// Invoke a nested host service.
    InvokeService(bcode_tool::ToolInvocationServiceRequest),
    /// Write one bounded host artifact.
    WriteArtifact(bcode_tool::ToolArtifactWriteRequest),
}

impl ServiceBridgeRequest {
    /// Largest encoding of this request the host accepts.
    #[must_use]
    pub const fn max_encoded_bytes(&self) -> usize {
        match self {
            Self::WriteArtifact(_) => SERVICE_BRIDGE_MAX_ARTIFACT_REQUEST_BYTES,
            Self::Exchange(_) | Self::ReceiveInput { .. } | Self::InvokeService(_) => {
                SERVICE_BRIDGE_MAX_REQUEST_BYTES
            }
        }
    }
}

/// Renderer- and transport-neutral response returned through the native invocation bridge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ServiceBridgeResponse {
    /// Resolution of an exchange request.
    Exchange(bcode_tool::ToolExchangeResolution),
    /// Resolution of an input wait.
    Input(bcode_tool::ToolInvocationInputResolution),
    /// Resolution of a nested service request.
    Service(bcode_tool::ToolInvocationServiceResolution),
    /// Resolution of an artifact write.
    Artifact(bcode_tool::ToolArtifactWriteResolution),
}

/// Error returned by a native invocation bridge request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceBridgeError {
    /// This invocation has no host bridge.
    Unavailable,
    /// The invocation was cancelled before or during the bridge operation.
    Cancelled,
    /// Request encoding failed.
    Encode(String),
    /// Request exceeded the ABI bound.
    RequestTooLarge { actual: usize, maximum: usize },
    /// Host bridge failed.
    Host { status: i32 },
    /// Host returned a response for a different bridge operation family.
    UnexpectedResponse {
        expected: &'static str,
        actual: &'static str,
    },
    /// Response exceeded the ABI bound.
    ResponseTooLarge { required: usize, maximum: usize },
    /// Response decoding failed.
    Decode(String),
}

impl std::fmt::Display for ServiceBridgeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable => formatter.write_str("invocation bridge is unavailable"),
            Self::Cancelled => formatter.write_str("invocation bridge request was cancelled"),
            Self::Encode(error) => write!(formatter, "bridge request encoding failed: {error}"),
            Self::RequestTooLarge { actual, maximum } => write!(
                formatter,
                "bridge request contains {actual} bytes but maximum is {maximum}"
            ),
            Self::Host { status } => write!(formatter, "host bridge failed with status {status}"),
            Self::UnexpectedResponse { expected, actual } => write!(
                formatter,
                "host bridge returned {actual} response for {expected} request"
            ),
            Self::ResponseTooLarge { required, maximum } => write!(
                formatter,
                "bridge response requires {required} bytes but maximum is {maximum}"
            ),
            Self::Decode(error) => write!(formatter, "bridge response decoding failed: {error}"),
        }
    }
}

impl std::error::Error for ServiceBridgeError {}

type AsyncBridgeFuture = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<ServiceBridgeResponse, ServiceBridgeError>> + Send>,
>;

/// Owned, in-process asynchronous request/reply bridge.
///
/// This Rust contract requires a matching SDK build; it is not a native ABI v4 extension.
/// Each request owns its correlation scope. Handlers must cooperate with cancellation and
/// retain any separately spawned work until cleanup is acknowledged. No executor is selected.
#[derive(Clone)]
pub struct AsyncServiceBridge {
    handler:
        Arc<dyn Fn(ServiceBridgeRequest, ServiceCancellation) -> AsyncBridgeFuture + Send + Sync>,
}

impl std::fmt::Debug for AsyncServiceBridge {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AsyncServiceBridge")
            .finish_non_exhaustive()
    }
}

// Count encoded bytes without allocating a second copy of an untrusted payload.
// Stop serialization at the limit; an oversized result is a lower bound, not an exact size.
fn bounded_bridge_size(
    value: &impl Serialize,
    maximum: usize,
) -> Result<usize, ServiceBridgeError> {
    struct Counter {
        bytes: usize,
        maximum: usize,
    }
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.bytes = self.bytes.saturating_add(bytes.len()).min(self.maximum + 1);
            if self.bytes > self.maximum {
                return Err(std::io::Error::other("bridge size limit exceeded"));
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter { bytes: 0, maximum };
    let result = serde_json::to_writer(&mut counter, value);
    if counter.bytes > maximum {
        return Ok(counter.bytes);
    }
    result.map_err(|error| ServiceBridgeError::Encode(error.to_string()))?;
    Ok(counter.bytes)
}

#[cfg(test)]
mod bridge_size_tests {
    #[test]
    fn encoded_size_respects_exact_limits_and_escaping() {
        for value in ["", "hello", "\"\\\n", "界🙂"] {
            let expected = serde_json::to_vec(value).unwrap().len();
            assert_eq!(
                super::bounded_bridge_size(&value, expected).unwrap(),
                expected
            );
            assert_eq!(
                super::bounded_bridge_size(&value, expected - 1).unwrap(),
                expected
            );
            assert_eq!(super::bounded_bridge_size(&value, 0).unwrap(), 1);
        }
        assert_eq!(
            super::bounded_bridge_size(&"x".repeat(100_000), 16).unwrap(),
            17
        );
    }
}

struct AbandonedAsyncBridgeRequest(Option<ServiceCancellation>);

impl Drop for AbandonedAsyncBridgeRequest {
    fn drop(&mut self) {
        if let Some(cancellation) = &self.0 {
            cancellation.cancel();
        }
    }
}

impl AsyncServiceBridge {
    /// Create a bridge from an owned asynchronous handler.
    #[must_use]
    pub fn new<F, Fut>(handler: F) -> Self
    where
        F: Fn(ServiceBridgeRequest, ServiceCancellation) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<ServiceBridgeResponse, ServiceBridgeError>>
            + Send
            + 'static,
    {
        Self {
            handler: Arc::new(move |request, cancellation| {
                Box::pin(handler(request, cancellation))
            }),
        }
    }

    /// Await a bounded, correlated reply without a synchronous fallback.
    ///
    /// Cancellation is checked before handler admission and after completion; the handler
    /// receives the same cancellation signal to wake its own pending work. Dropping an admitted
    /// request before its handler returns cancels that signal, including other work sharing it.
    /// This requests cleanup; it does not acknowledge release of separately spawned work.
    /// Size validation stops at the limit without allocating encoded payloads; oversized
    /// error sizes are lower bounds rather than exact encoded lengths.
    ///
    /// # Errors
    ///
    /// Returns an error for cancellation, encoding failure, oversized payloads, handler failure,
    /// or a reply from a different operation family.
    pub async fn request(
        &self,
        request: ServiceBridgeRequest,
        cancellation: ServiceCancellation,
    ) -> Result<ServiceBridgeResponse, ServiceBridgeError> {
        if cancellation.is_cancelled() {
            return Err(ServiceBridgeError::Cancelled);
        }
        let maximum = request.max_encoded_bytes();
        let actual = bounded_bridge_size(&request, maximum)?;
        if actual > maximum {
            return Err(ServiceBridgeError::RequestTooLarge { actual, maximum });
        }
        let mut abandonment = AbandonedAsyncBridgeRequest(Some(cancellation.clone()));
        let response = (self.handler)(request.clone(), cancellation.clone()).await;
        abandonment.0 = None;
        if cancellation.is_cancelled() {
            return Err(ServiceBridgeError::Cancelled);
        }
        let response = response?;
        let required = bounded_bridge_size(&response, SERVICE_BRIDGE_MAX_RESPONSE_BYTES)?;
        if required > SERVICE_BRIDGE_MAX_RESPONSE_BYTES {
            return Err(ServiceBridgeError::ResponseTooLarge {
                required,
                maximum: SERVICE_BRIDGE_MAX_RESPONSE_BYTES,
            });
        }
        validate_bridge_response_kind(&request, response)
    }
}

/// Host-owned product operation port.
///
/// Implementations preserve the same policy,
/// authorization, workspace grants and operation correlation as the dynamic path.
/// No raw pointer or Rust layout is transported over the ABI.
pub trait ProductHostBridge: std::fmt::Debug + Send + Sync {
    /// Execute one invocation-scoped operation.
    ///
    /// # Errors
    /// Returns policy, cancellation, host availability or protocol failures.
    fn request(
        &self,
        request: &ServiceBridgeRequest,
    ) -> Result<ServiceBridgeResponse, ServiceBridgeError>;

    /// Read the exact host-admitted credential `selection` names for this invocation.
    ///
    /// # Errors
    /// Fails closed: a host without credential delivery, a denied or exhausted selection,
    /// cancellation or malformed material are all [`PluginCredentialError::Unavailable`].
    fn credential(
        &self,
        selection: &PluginCredentialSelection,
    ) -> Result<SensitiveCredential, PluginCredentialError> {
        let _ = selection;
        Err(PluginCredentialError::Unavailable)
    }
}

/// Cloneable bounded request/reply bridge scoped to one native service invocation.
#[derive(Debug, Clone, Default)]
pub struct ServiceBridge {
    owned: Option<Arc<dyn ProductHostBridge>>,
    callback: Option<ServiceBridgeCallback>,
    user_data: usize,
    cancellation: ServiceCancellation,
}

impl ServiceBridge {
    /// Create a bridge from raw ABI callback parts.
    #[must_use]
    pub fn new(
        callback: Option<ServiceBridgeCallback>,
        user_data: *mut c_void,
        cancellation: ServiceCancellation,
    ) -> Self {
        Self {
            owned: None,
            callback,
            user_data: user_data as usize,
            cancellation,
        }
    }

    /// Create a retained Rust-native bridge. This capability is not serialized.
    #[must_use]
    pub fn from_owned(
        bridge: Arc<dyn ProductHostBridge>,
        cancellation: ServiceCancellation,
    ) -> Self {
        Self {
            owned: Some(bridge),
            cancellation,
            ..Self::default()
        }
    }

    /// Return whether this invocation provides a request/reply bridge.
    #[must_use]
    pub fn is_available(&self) -> bool {
        self.callback.is_some() || self.owned.is_some()
    }

    /// Execute one bounded request/reply bridge operation.
    ///
    /// Each call is its own correlation scope: the callback must return exactly one matching
    /// response synchronously. Encoded requests and responses are each limited to one MiB, and a
    /// response from a different operation family is rejected.
    ///
    /// # Errors
    ///
    /// Returns an error when no bridge exists, cancellation wins, encoding/decoding fails, the
    /// host reports failure, or the response exceeds the fixed ABI bound.
    pub fn request(
        &self,
        request: &ServiceBridgeRequest,
    ) -> Result<ServiceBridgeResponse, ServiceBridgeError> {
        if self.cancellation.is_cancelled() {
            return Err(ServiceBridgeError::Cancelled);
        }
        if let Some(owned) = &self.owned {
            let maximum = request.max_encoded_bytes();
            let request_bytes = bounded_bridge_size(request, maximum)?;
            if request_bytes > maximum {
                return Err(ServiceBridgeError::RequestTooLarge {
                    actual: request_bytes,
                    maximum,
                });
            }
            // Exactly one call, even if the result exceeds the response bound.
            let response = owned.request(request);
            if self.cancellation.is_cancelled() {
                return Err(ServiceBridgeError::Cancelled);
            }
            let response = response?;
            let required = bounded_bridge_size(&response, SERVICE_BRIDGE_MAX_RESPONSE_BYTES)?;
            if required > SERVICE_BRIDGE_MAX_RESPONSE_BYTES {
                return Err(ServiceBridgeError::ResponseTooLarge {
                    required,
                    maximum: SERVICE_BRIDGE_MAX_RESPONSE_BYTES,
                });
            }
            return validate_bridge_response_kind(request, response);
        }
        let callback = self.callback.ok_or(ServiceBridgeError::Unavailable)?;
        let encoded = serde_json::to_vec(request)
            .map_err(|error| ServiceBridgeError::Encode(error.to_string()))?;
        if encoded.len() > request.max_encoded_bytes() {
            return Err(ServiceBridgeError::RequestTooLarge {
                actual: encoded.len(),
                maximum: request.max_encoded_bytes(),
            });
        }
        let mut output = vec![0; SERVICE_BRIDGE_MAX_RESPONSE_BYTES];
        let mut output_len = 0;
        let status = callback(
            encoded.as_ptr(),
            encoded.len(),
            output.as_mut_ptr(),
            output.len(),
            &raw mut output_len,
            self.user_data as *mut c_void,
        );
        if self.cancellation.is_cancelled() || status == SERVICE_BRIDGE_STATUS_CANCELLED {
            return Err(ServiceBridgeError::Cancelled);
        }
        if status == SERVICE_BRIDGE_STATUS_RESPONSE_TOO_LARGE
            || output_len > SERVICE_BRIDGE_MAX_RESPONSE_BYTES
        {
            return Err(ServiceBridgeError::ResponseTooLarge {
                required: output_len,
                maximum: SERVICE_BRIDGE_MAX_RESPONSE_BYTES,
            });
        }
        if status != SERVICE_BRIDGE_STATUS_OK {
            return Err(ServiceBridgeError::Host { status });
        }
        output.truncate(output_len);
        let response = serde_json::from_slice(&output)
            .map_err(|error| ServiceBridgeError::Decode(error.to_string()))?;
        validate_bridge_response_kind(request, response)
    }
}

fn validate_bridge_response_kind(
    request: &ServiceBridgeRequest,
    response: ServiceBridgeResponse,
) -> Result<ServiceBridgeResponse, ServiceBridgeError> {
    let valid = matches!(
        (request, &response),
        (
            ServiceBridgeRequest::Exchange(_),
            ServiceBridgeResponse::Exchange(_)
        ) | (
            ServiceBridgeRequest::ReceiveInput { .. },
            ServiceBridgeResponse::Input(_)
        ) | (
            ServiceBridgeRequest::InvokeService(_),
            ServiceBridgeResponse::Service(_)
        ) | (
            ServiceBridgeRequest::WriteArtifact(_),
            ServiceBridgeResponse::Artifact(_)
        )
    );
    if valid {
        return Ok(response);
    }
    let expected = match request {
        ServiceBridgeRequest::Exchange(_) => "exchange",
        ServiceBridgeRequest::ReceiveInput { .. } => "input",
        ServiceBridgeRequest::InvokeService(_) => "service",
        ServiceBridgeRequest::WriteArtifact(_) => "artifact",
    };
    let actual = match response {
        ServiceBridgeResponse::Exchange(_) => "exchange",
        ServiceBridgeResponse::Input(_) => "input",
        ServiceBridgeResponse::Service(_) => "service",
        ServiceBridgeResponse::Artifact(_) => "artifact",
    };
    Err(ServiceBridgeError::UnexpectedResponse { expected, actual })
}

unsafe impl Send for ServiceBridge {}
unsafe impl Sync for ServiceBridge {}

/// Current stable native plugin ABI version.
pub const CURRENT_PLUGIN_ABI_VERSION: u16 = 5;

/// Lifecycle hook failed.
pub const EXIT_ERROR: i32 = 1;

/// Error type returned by native plugin lifecycle hooks.
#[derive(Debug, Clone)]
pub struct PluginError {
    code: i32,
    message: String,
}

impl PluginError {
    /// Create an error with a specific exit code and message.
    #[must_use]
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// Create a generic plugin failure.
    #[must_use]
    pub fn failed(message: impl Into<String>) -> Self {
        Self::new(EXIT_ERROR, message)
    }

    /// Return the process-style exit code associated with this error.
    #[must_use]
    pub const fn code(&self) -> i32 {
        self.code
    }

    /// Return the human-readable error message.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for PluginError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for PluginError {}

impl From<String> for PluginError {
    fn from(message: String) -> Self {
        Self::failed(message)
    }
}

impl From<&str> for PluginError {
    fn from(message: &str) -> Self {
        Self::failed(message)
    }
}

/// Host request delivered to a native plugin service.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeServiceContext {
    pub plugin_id: String,
    pub request: ServiceRequest,
    #[serde(default)]
    pub config: PluginConfigContext,
    #[serde(skip)]
    pub events: ServiceEventEmitter,
    #[serde(skip)]
    pub cancellation: ServiceCancellation,
    #[serde(skip)]
    pub bridge: ServiceBridge,
    /// Host-advertised limits for transient progress produced by this invocation.
    #[serde(default)]
    pub transient_progress_limits: TransientProgressLimits,
}

/// Semantic credentials delivered by the host for the current plugin invocation.
///
/// Credential lookup is scoped to the plugin identity already bound by the host. Plugin code names
/// only the provider and canonical credential; it never constructs host storage keys or supplies a
/// plugin owner.
#[derive(Debug, Clone, Copy)]
pub struct PluginCredentials<'a> {
    plugin_id: &'a str,
    secrets: &'a BTreeMap<String, String>,
}

impl<'a> PluginCredentials<'a> {
    /// Return one host-delivered semantic credential.
    #[must_use]
    pub fn get(&self, provider_id: &str, credential_id: &str) -> Option<&'a str> {
        semantic_credential_id(provider_id, "provider_id").ok()?;
        semantic_credential_id(credential_id, "credential_id").ok()?;
        self.secrets
            .get(&format!("{}/{provider_id}/{credential_id}", self.plugin_id))
            .map(String::as_str)
    }

    /// Require one host-delivered semantic credential.
    ///
    /// # Errors
    ///
    /// Returns a secret-safe error when either identifier is invalid or the credential was not
    /// delivered for this invocation.
    pub fn require(
        &self,
        provider_id: &str,
        credential_id: &str,
    ) -> Result<&'a str, PluginCredentialError> {
        semantic_credential_id(provider_id, "provider_id")?;
        semantic_credential_id(credential_id, "credential_id")?;
        self.get(provider_id, credential_id)
            .ok_or(PluginCredentialError::Unavailable)
    }
}

/// Secret-safe semantic credential lookup failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginCredentialError {
    InvalidIdentifier { field: &'static str },
    Unavailable,
}

impl std::fmt::Display for PluginCredentialError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidIdentifier { field } => {
                write!(formatter, "invalid semantic credential identifier: {field}")
            }
            Self::Unavailable => {
                formatter.write_str("credential is unavailable for this plugin invocation")
            }
        }
    }
}

impl std::error::Error for PluginCredentialError {}

fn semantic_credential_id(value: &str, field: &'static str) -> Result<(), PluginCredentialError> {
    let valid = !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'));
    if valid {
        Ok(())
    } else {
        Err(PluginCredentialError::InvalidIdentifier { field })
    }
}

/// Resolved plugin configuration delivered by the host.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginConfigContext {
    #[serde(default)]
    pub config: serde_json::Value,
    #[serde(default)]
    pub redacted_config: serde_json::Value,
    #[serde(default)]
    pub secrets: BTreeMap<String, String>,
    /// Host-authorized root for disposable plugin-owned state.
    ///
    /// The host does not create this path. Plugins remain responsible for
    /// confinement checks before opening or deleting state beneath it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_root: Option<std::path::PathBuf>,
    /// Optional host-authorized durable plugin storage; absent hosts cannot persist registrations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub durable_state_root: Option<std::path::PathBuf>,
}

impl PluginConfigContext {
    /// Return semantic credentials scoped to the host-bound plugin identity.
    #[must_use]
    const fn credentials<'a>(&'a self, plugin_id: &'a str) -> PluginCredentials<'a> {
        PluginCredentials {
            plugin_id,
            secrets: &self.secrets,
        }
    }

    /// Decode the resolved plugin config into a typed value.
    ///
    /// # Errors
    ///
    /// Returns an error when the config cannot deserialize into `T`.
    pub fn typed<T: DeserializeOwned>(&self) -> Result<T, serde_json::Error> {
        serde_json::from_value(self.config.clone())
    }

    /// Decode the resolved plugin config into a typed value, falling back to
    /// `T::default()` when the host did not provide config.
    ///
    /// # Errors
    ///
    /// Returns an error when non-empty config cannot deserialize into `T`.
    pub fn typed_or_default<T>(&self) -> Result<T, serde_json::Error>
    where
        T: Default + DeserializeOwned,
    {
        if self.config.is_null() {
            Ok(T::default())
        } else {
            self.typed()
        }
    }
}

/// Independently versioned sensitive callback envelope. Old loaders reject this prefix.
pub const SENSITIVE_CREDENTIAL_PREFIX: &[u8] = b"bcode-sensitive-credential/v1\n";
/// Exact non-secret selection; possession of these fields grants no access.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginCredentialSelection {
    pub instance_id: String,
    pub provider_id: String,
    pub profile: String,
    pub credential_namespace: String,
    pub custody: bcode_provider_auth_models::managed::AuthCustodyMode,
    pub credential_id: String,
}
impl PluginCredentialSelection {
    /// Validate only bounds and identifiers, never authorization.
    /// # Errors
    /// Rejects malformed identifiers or an empty, excessive or control-bearing namespace.
    pub fn validate(&self) -> Result<(), PluginCredentialError> {
        for (value, field) in [
            (&self.instance_id, "instance_id"),
            (&self.provider_id, "provider_id"),
            (&self.profile, "profile"),
            (&self.credential_id, "credential_id"),
        ] {
            semantic_credential_id(value, field)?;
        }
        if self.credential_namespace.trim().is_empty()
            || self.credential_namespace.len() > 4096
            || self.credential_namespace.chars().any(char::is_control)
        {
            return Err(PluginCredentialError::Unavailable);
        }
        Ok(())
    }
}
/// Secret bytes never implement serde and never appear in Debug.
pub struct SensitiveCredential(String);
impl std::fmt::Debug for SensitiveCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SensitiveCredential([REDACTED])")
    }
}
impl Drop for SensitiveCredential {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.0);
    }
}
impl SensitiveCredential {
    /// Construct bounded UTF-8 credential material. Errors contain no input.
    /// # Errors
    /// Rejects empty, excessive or NUL-containing material.
    pub fn new(value: String) -> Result<Self, PluginCredentialError> {
        if value.trim().is_empty() || value.len() > 16_384 || value.contains('\0') {
            return Err(PluginCredentialError::Unavailable);
        }
        Ok(Self(value))
    }
    /// Borrow only for the selected process environment or sensitive transport.
    #[must_use]
    pub const fn expose(&self) -> &str {
        self.0.as_str()
    }
}

impl NativeServiceContext {
    /// Fetch exact host-admitted credentials without ordinary bridge serialization.
    /// Missing, old, denied or cancelled hosts fail closed.
    /// # Errors
    /// Rejects invalid selection, missing admission, cancellation or malformed callback output.
    pub fn credential(
        &self,
        selection: &PluginCredentialSelection,
    ) -> Result<SensitiveCredential, PluginCredentialError> {
        selection.validate()?;
        if self.cancellation.is_cancelled() || self.bridge.cancellation.is_cancelled() {
            return Err(PluginCredentialError::Unavailable);
        }
        if let Some(owned) = &self.bridge.owned {
            let credential = owned.credential(selection);
            if self.cancellation.is_cancelled() || self.bridge.cancellation.is_cancelled() {
                return Err(PluginCredentialError::Unavailable);
            }
            return credential;
        }
        let callback = self
            .bridge
            .callback
            .ok_or(PluginCredentialError::Unavailable)?;
        let mut request = SENSITIVE_CREDENTIAL_PREFIX.to_vec();
        request
            .extend(serde_json::to_vec(selection).map_err(|_| PluginCredentialError::Unavailable)?);
        if request.len() > 8192 {
            return Err(PluginCredentialError::Unavailable);
        }
        let mut output = vec![0_u8; 16_384];
        let mut length = 0;
        let status = callback(
            request.as_ptr(),
            request.len(),
            output.as_mut_ptr(),
            output.len(),
            &raw mut length,
            self.bridge.user_data as *mut c_void,
        );
        if status != SERVICE_BRIDGE_STATUS_OK
            || length > output.len()
            || self.cancellation.is_cancelled()
            || self.bridge.cancellation.is_cancelled()
        {
            output.fill(0);
            return Err(PluginCredentialError::Unavailable);
        }
        output.truncate(length);
        let value = String::from_utf8(output).map_err(|_| PluginCredentialError::Unavailable)?;
        SensitiveCredential::new(value)
    }

    /// Return semantic credentials scoped to this host-bound plugin invocation.
    #[must_use]
    pub fn credentials(&self) -> PluginCredentials<'_> {
        self.config.credentials(&self.plugin_id)
    }

    /// Decode the resolved plugin config into a typed value.
    ///
    /// # Errors
    ///
    /// Returns an error when the config cannot deserialize into `T`.
    pub fn config<T: DeserializeOwned>(&self) -> Result<T, serde_json::Error> {
        self.config.typed()
    }

    /// Decode the resolved plugin config into a typed value, falling back to
    /// `T::default()` when the host did not provide config.
    ///
    /// # Errors
    ///
    /// Returns an error when non-empty config cannot deserialize into `T`.
    pub fn config_or_default<T>(&self) -> Result<T, serde_json::Error>
    where
        T: Default + DeserializeOwned,
    {
        self.config.typed_or_default()
    }

    /// Create a scoped primary presentation publisher using host-advertised limits.
    #[must_use]
    pub fn primary_presentation(
        &self,
        invocation_id: impl Into<String>,
        schema: impl Into<String>,
        schema_version: u32,
    ) -> PrimaryPresentationPublisher {
        self.primary_presentation_with_retention(
            invocation_id,
            schema,
            schema_version,
            bcode_tool::ToolPresentationRetention::RetainLatest,
        )
    }

    /// Create a scoped primary presentation publisher with an explicit retention policy.
    #[must_use]
    pub fn primary_presentation_with_retention(
        &self,
        invocation_id: impl Into<String>,
        schema: impl Into<String>,
        schema_version: u32,
        retention: bcode_tool::ToolPresentationRetention,
    ) -> PrimaryPresentationPublisher {
        PrimaryPresentationPublisher::with_limits_and_cancellation(
            self.events.clone(),
            invocation_id,
            self.plugin_id.clone(),
            schema,
            schema_version,
            retention,
            self.transient_progress_limits,
            self.cancellation.clone(),
        )
    }

    /// Create a scoped transient progress publisher using host-advertised limits.
    #[must_use]
    pub fn transient_progress(
        &self,
        invocation_id: impl Into<String>,
        contribution_id: impl Into<String>,
        schema: impl Into<String>,
        schema_version: u32,
    ) -> TransientProgressPublisher {
        TransientProgressPublisher::with_limits_and_cancellation(
            self.events.clone(),
            invocation_id,
            contribution_id,
            self.plugin_id.clone(),
            schema,
            schema_version,
            self.transient_progress_limits,
            self.cancellation.clone(),
        )
    }
}

/// Host event delivered to a native plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeEventContext {
    pub plugin_id: String,
    pub event: PluginEvent,
}

/// Plugin event payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginEvent {
    pub topic: String,
    pub payload: Vec<u8>,
}

impl PluginEvent {
    /// Decode the event payload from JSON.
    ///
    /// # Errors
    ///
    /// Returns an error when the payload is not valid JSON for the requested type.
    pub fn payload_json<T: DeserializeOwned>(&self) -> Result<T, serde_json::Error> {
        serde_json::from_slice(&self.payload)
    }

    /// Return the event payload as UTF-8 text.
    ///
    /// # Errors
    ///
    /// Returns an error when the payload is not valid UTF-8.
    pub fn payload_text(&self) -> Result<&str, std::str::Utf8Error> {
        std::str::from_utf8(&self.payload)
    }
}

/// Versioned service request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceRequest {
    pub interface_id: String,
    pub operation: String,
    pub payload: Vec<u8>,
}

impl ServiceRequest {
    /// Decode the request payload from JSON.
    ///
    /// # Errors
    ///
    /// Returns an error when the payload is not valid JSON for the requested type.
    pub fn payload_json<T: DeserializeOwned>(&self) -> Result<T, serde_json::Error> {
        serde_json::from_slice(&self.payload)
    }

    /// Return the request payload as UTF-8 text.
    ///
    /// # Errors
    ///
    /// Returns an error when the payload is not valid UTF-8.
    pub fn payload_text(&self) -> Result<&str, std::str::Utf8Error> {
        std::str::from_utf8(&self.payload)
    }
}

/// Prepare a plugin-owned tool from its current definitions.
///
/// # Errors
///
/// Returns an error when the tool is unknown or the owner's policy refuses the request.
pub fn prepare_tool_from_definitions(
    preparation: &bcode_tool::ToolPreparationRequest,
    definitions: impl IntoIterator<Item = bcode_tool::ToolDefinition>,
    prepare_policy: impl FnOnce(
        &bcode_tool::ToolPreparationRequest,
        &bcode_tool::ToolDefinition,
    ) -> Result<ToolPolicyPreparation, String>,
) -> Result<bcode_tool::ToolPreparationResponse, String> {
    let definition = definitions
        .into_iter()
        .find(|definition| definition.name == preparation.invocation.tool_name)
        .ok_or_else(|| {
            format!(
                "tool not found during preparation: {}",
                preparation.invocation.tool_name
            )
        })?;
    let policy = prepare_policy(preparation, &definition)?;
    bcode_agent_profile::prepare_tool_policy(preparation, &definition, policy)
}

/// Prepare a plugin-owned tool, answering a refusal as the call's error.
///
/// # Errors
///
/// Returns the `invalid_preparation` response when preparation fails.
pub fn prepare_tool(
    preparation: &bcode_tool::ToolPreparationRequest,
    definitions: impl IntoIterator<Item = bcode_tool::ToolDefinition>,
    prepare_policy: impl FnOnce(
        &bcode_tool::ToolPreparationRequest,
        &bcode_tool::ToolDefinition,
    ) -> Result<ToolPolicyPreparation, String>,
) -> Result<bcode_tool::ToolPreparationResponse, ServiceResponse> {
    prepare_tool_from_definitions(preparation, definitions, prepare_policy)
        .map_err(|message| ServiceResponse::error("invalid_preparation", message))
}

/// Service response returned by plugins.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceResponse {
    pub payload: Vec<u8>,
    pub error: Option<ServiceError>,
}

/// A refusal response as the author error a generated provider answers with.
impl From<ServiceResponse> for bmux_plugin_sdk::author::Error {
    fn from(response: ServiceResponse) -> Self {
        response.error.map_or_else(
            || Self::failed("refused without an error"),
            |error| Self::service(error.code, error.message),
        )
    }
}

impl ServiceResponse {
    /// Create a successful service response.
    #[must_use]
    pub const fn ok(payload: Vec<u8>) -> Self {
        Self {
            payload,
            error: None,
        }
    }

    /// Create a successful UTF-8 text service response.
    #[must_use]
    pub fn text(text: impl Into<String>) -> Self {
        Self::ok(text.into().into_bytes())
    }

    /// Create a successful JSON service response.
    ///
    /// # Errors
    ///
    /// Returns an error when the value cannot be encoded as JSON.
    pub fn json<T: Serialize>(value: &T) -> Result<Self, serde_json::Error> {
        serde_json::to_vec(value).map(Self::ok)
    }

    /// Create an empty successful service response.
    #[must_use]
    pub const fn empty() -> Self {
        Self::ok(Vec::new())
    }

    /// Decode a successful response payload from JSON.
    ///
    /// # Errors
    ///
    /// Returns an error when the response payload is not valid JSON for the requested type.
    pub fn payload_json<T: DeserializeOwned>(&self) -> Result<T, serde_json::Error> {
        serde_json::from_slice(&self.payload)
    }

    /// Return a successful response payload as UTF-8 text.
    ///
    /// # Errors
    ///
    /// Returns an error when the response payload is not valid UTF-8.
    pub fn payload_text(&self) -> Result<&str, std::str::Utf8Error> {
        std::str::from_utf8(&self.payload)
    }

    /// Create an error service response.
    #[must_use]
    pub fn error(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            payload: Vec::new(),
            error: Some(ServiceError {
                code: code.into(),
                message: message.into(),
            }),
        }
    }
}

/// Serve one product invocation through a BPDL-generated provider adapter.
///
/// The request carries the generated client's frame for one operation of the
/// adapter's interface; the response carries the generated response frame.
/// Product providers are synchronous, so the operation must complete when first
/// polled: a provider that suspends is reported as `provider_pending`, never
/// waited on inside the invocation.
#[must_use]
pub fn serve_generated(
    provider: &dyn bmux_plugin_sdk::typed_dispatch::PortableServiceProvider,
    request: &ServiceRequest,
) -> ServiceResponse {
    if request.interface_id != provider.descriptor().interface_id.as_str() {
        return ServiceResponse::error("unsupported_interface", "unsupported service interface");
    }
    let mut dispatch = provider.dispatch_checked(&request.operation, &request.payload, None);
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    match dispatch.as_mut().poll(&mut context) {
        std::task::Poll::Ready(Ok(payload)) => ServiceResponse::ok(payload),
        std::task::Poll::Ready(Err(_)) => {
            ServiceResponse::error("invalid_request", "invalid service request")
        }
        std::task::Poll::Pending => ServiceResponse::error(
            "provider_pending",
            "service provider did not finish synchronously",
        ),
    }
}

/// Decode a product invocation as one operation of a BPDL-generated contract.
///
/// The request must name `E`'s interface and operation and carry its checked
/// frame (the contract identity the generated client binds).
///
/// # Errors
///
/// Returns the `unsupported_interface`, `unsupported_operation` or
/// `invalid_request` response to answer with.
pub fn decode_endpoint_request<E: bmux_plugin_sdk::TypedServiceEndpoint>(
    request: &ServiceRequest,
) -> Result<E::Request, ServiceResponse>
where
    E::Request: DeserializeOwned,
{
    if request.interface_id != E::INTERFACE_ID.as_str() {
        return Err(ServiceResponse::error(
            "unsupported_interface",
            "unsupported service interface",
        ));
    }
    if request.operation != E::OPERATION.as_str() {
        return Err(ServiceResponse::error(
            "unsupported_operation",
            "unsupported service operation",
        ));
    }
    decode_endpoint_request_payload::<E>(&request.payload)
        .map_err(|_| ServiceResponse::error("invalid_request", "invalid service request"))
}

/// Decode `E`'s checked request frame, for a host that already matched the
/// interface and operation it was addressed to.
///
/// # Errors
///
/// Returns an error when `payload` is not `E`'s request frame.
pub fn decode_endpoint_request_payload<E: bmux_plugin_sdk::TypedServiceEndpoint>(
    payload: &[u8],
) -> bmux_plugin_sdk::Result<E::Request>
where
    E::Request: DeserializeOwned,
{
    bmux_plugin_sdk::service_contract::decode_for(
        E::INTERFACE_ID.as_str(),
        E::SERVICE_CONTRACT,
        payload,
    )
    .and_then(bmux_plugin_sdk::decode_service_message)
}

/// `E`'s checked request frame carrying `request`.
///
/// # Errors
///
/// Returns an error when the request cannot be encoded.
pub fn endpoint_request_payload<E: bmux_plugin_sdk::TypedServiceEndpoint>(
    request: &E::Request,
) -> bmux_plugin_sdk::Result<Vec<u8>> {
    let payload = bmux_plugin_sdk::encode_service_message(request)?;
    bmux_plugin_sdk::service_contract::encode(
        E::INTERFACE_ID.as_str(),
        E::SERVICE_CONTRACT,
        &payload,
    )
}

/// Decode `E`'s checked response frame.
///
/// # Errors
///
/// Returns an error when `payload` is not a response frame carrying `E`'s response.
pub fn decode_endpoint_response_payload<E: bmux_plugin_sdk::TypedServiceEndpoint>(
    payload: &[u8],
) -> bmux_plugin_sdk::Result<E::Response> {
    bmux_plugin_sdk::service_contract::decode_response(payload)
        .and_then(bmux_plugin_sdk::decode_service_message)
}

/// Answer one operation of a BPDL-generated contract with its checked response frame.
#[must_use]
pub fn endpoint_response<E: bmux_plugin_sdk::TypedServiceEndpoint>(
    response: &E::Response,
) -> ServiceResponse
where
    E::Response: Serialize,
{
    bmux_plugin_sdk::encode_service_message(response).map_or_else(
        |_| ServiceResponse::error("encode_failed", "service response could not be encoded"),
        |payload| ServiceResponse::ok(bmux_plugin_sdk::service_contract::encode_response(&payload)),
    )
}

/// The product invocation a generated client sends for one operation of a
/// BPDL-generated contract: its checked request frame.
///
/// # Errors
///
/// Returns an error when the request cannot be encoded.
pub fn endpoint_request<E: bmux_plugin_sdk::TypedServiceEndpoint>(
    request: &E::Request,
) -> bmux_plugin_sdk::Result<ServiceRequest> {
    Ok(ServiceRequest {
        interface_id: E::INTERFACE_ID.as_str().to_owned(),
        operation: E::OPERATION.as_str().to_owned(),
        payload: endpoint_request_payload::<E>(request)?,
    })
}

/// Decode the checked response frame of one operation of a BPDL-generated contract.
///
/// # Errors
///
/// Returns the response's service error, or `invalid_response` when the payload is
/// not `E`'s response frame.
pub fn decode_endpoint_response<E: bmux_plugin_sdk::TypedServiceEndpoint>(
    response: &ServiceResponse,
) -> Result<E::Response, ServiceError> {
    if let Some(error) = &response.error {
        return Err(error.clone());
    }
    decode_endpoint_response_payload::<E>(&response.payload).map_err(|error| ServiceError {
        code: "invalid_response".to_owned(),
        message: error.to_string(),
    })
}

/// Call one operation of a BPDL-generated contract through a product service call.
///
/// `call` performs one product service invocation (a loaded plugin's service,
/// the daemon's plugin service application, or an invocation bridge) and maps
/// its own failures to a [`ServiceResponse`] error. The request and response
/// cross as the generated client's frames.
///
/// # Errors
///
/// Returns the call's own service error, or `invalid_response` when the request
/// or response does not match the endpoint's contract.
pub async fn call_endpoint<E, F, Fut>(
    call: F,
    request: &E::Request,
) -> Result<E::Response, ServiceError>
where
    E: bmux_plugin_sdk::TypedServiceEndpoint,
    F: FnMut(ServiceRequest) -> Fut + Send,
    Fut: std::future::Future<Output = ServiceResponse> + Send,
{
    let mut transport = ProductServiceTransport {
        call,
        failure: None,
    };
    let result = bmux_plugin_sdk::invoke_typed_service::<_, E>(&mut transport, request).await;
    result.map_err(|error| {
        transport.failure.take().unwrap_or_else(|| ServiceError {
            code: "invalid_response".to_owned(),
            message: error.to_string(),
        })
    })
}

/// Typed dispatch over one product service call, keeping the call's own error.
struct ProductServiceTransport<F> {
    call: F,
    failure: Option<ServiceError>,
}

impl<F, Fut> bmux_plugin_sdk::TypedDispatchClient for ProductServiceTransport<F>
where
    F: FnMut(ServiceRequest) -> Fut + Send,
    Fut: std::future::Future<Output = ServiceResponse> + Send,
{
    // Generated providers accept only checked frames, which bind the contract identity.
    fn requires_service_contracts(&self) -> bool {
        true
    }

    fn invoke_service_raw(
        &mut self,
        _capability: &str,
        _kind: bmux_ipc::InvokeServiceKind,
        interface_id: &str,
        operation: &str,
        payload: Vec<u8>,
    ) -> impl std::future::Future<Output = bmux_plugin_sdk::TypedDispatchClientResult<Vec<u8>>> + Send
    {
        let interface = interface_id.to_owned();
        let operation = operation.to_owned();
        let call = (self.call)(ServiceRequest {
            interface_id: interface.clone(),
            operation: operation.clone(),
            payload,
        });
        async move {
            let response = call.await;
            match response.error {
                None => Ok(response.payload),
                Some(error) => {
                    let details = error.message.clone();
                    self.failure = Some(error);
                    Err(bmux_plugin_sdk::TypedDispatchClientError::transport(
                        interface, operation, details,
                    ))
                }
            }
        }
    }
}

/// Structured service error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceError {
    pub code: String,
    pub message: String,
}

/// Whether a service error code says the plugin does not serve the called operation.
///
/// Optional interfaces and operations are discovered by calling them.
#[must_use]
pub fn is_unsupported_service_code(code: &str) -> bool {
    matches!(
        code,
        "unsupported_operation"
            | "unsupported_service"
            | "unsupported_interface"
            | "unsupported_service_interface"
    )
}

/// Trait implemented by native Rust plugins.
pub trait RustPlugin: Default + Send + 'static {
    /// Declare actual component-local factories for both packaging modes.
    /// This hook is inert: do not activate, access credentials or mutate host state.
    /// Manifest-form `define_plugin!` uses it unless registrations are supplied.
    #[must_use]
    fn component_registrations() -> definition::ProductRegistrations {
        definition::ProductRegistrations::default()
    }
    /// Called when the host activates the plugin.
    ///
    /// # Errors
    ///
    /// Returns an error when activation fails.
    fn activate(&mut self) -> Result<(), PluginError> {
        Ok(())
    }

    /// Called when the host provides activation-time command registration.
    ///
    /// # Errors
    ///
    /// Returns an error when command registration fails.
    fn register_commands(&mut self, _registrar: CommandRegistrar) -> Result<(), PluginError> {
        Ok(())
    }

    /// Called when the host provides activation-time authentication-provider registration.
    ///
    /// # Errors
    ///
    /// Returns an error when authentication-provider registration fails.
    fn register_auth_providers(&mut self, _registrar: AuthRegistrar) -> Result<(), PluginError> {
        Ok(())
    }

    /// Called when the host deactivates the plugin.
    ///
    /// # Errors
    ///
    /// Returns an error when deactivation fails.
    fn deactivate(&mut self) -> Result<(), PluginError> {
        Ok(())
    }

    /// Invoke a plugin-provided service operation.
    fn invoke_service(&mut self, context: NativeServiceContext) -> ServiceResponse {
        ServiceResponse::error(
            "unsupported_service",
            format!(
                "plugin '{}' does not support service '{}:{}'",
                context.plugin_id, context.request.interface_id, context.request.operation
            ),
        )
    }

    /// Handle a subscribed host event.
    ///
    /// # Errors
    ///
    /// Returns an error when event handling fails.
    fn handle_event(&mut self, _context: NativeEventContext) -> Result<(), PluginError> {
        Ok(())
    }
}

/// Trait implemented by native Rust plugins that can handle service calls without holding the
/// SDK-managed plugin instance mutex for the duration of the call.
pub trait ConcurrentRustPlugin: RustPlugin + Sync {
    /// Called when the host activates the plugin using shared plugin state.
    ///
    /// # Errors
    ///
    /// Returns an error when activation fails.
    fn activate_concurrent(&self) -> Result<(), PluginError> {
        Ok(())
    }

    /// Called when the host provides authentication-provider registration to shared plugin state.
    ///
    /// # Errors
    ///
    /// Returns an error when authentication-provider registration fails.
    fn register_auth_providers_concurrent(
        &self,
        _registrar: AuthRegistrar,
    ) -> Result<(), PluginError> {
        Ok(())
    }

    /// Called when the host deactivates the plugin using shared plugin state.
    ///
    /// # Errors
    ///
    /// Returns an error when deactivation fails.
    fn deactivate_concurrent(&self) -> Result<(), PluginError> {
        Ok(())
    }

    /// Register host command contributions using shared plugin state.
    ///
    /// # Errors
    /// Returns registration failures. Override when the concurrent plugin owns commands.
    fn register_commands_concurrent(
        &self,
        _registrar: CommandRegistrar,
    ) -> Result<(), PluginError> {
        Ok(())
    }

    /// Handle a subscribed host event with shared plugin state.
    ///
    /// Like [`RustPlugin::handle_event`], the default acknowledges the event
    /// without plugin-side processing.
    ///
    /// # Errors
    /// Returns an error when event processing fails.
    fn handle_event_concurrent(&self, _context: NativeEventContext) -> Result<(), PluginError> {
        Ok(())
    }

    /// Invoke a plugin-provided service operation with shared plugin state.
    fn invoke_service_concurrent(&self, context: NativeServiceContext) -> ServiceResponse {
        ServiceResponse::error(
            "unsupported_service",
            format!(
                "plugin '{}' does not support service '{}:{}'",
                context.plugin_id, context.request.interface_id, context.request.operation
            ),
        )
    }
}

use std::future::Future;
use std::pin::Pin;

/// Host action requested after a statically linked plugin CLI handler completes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StaticCliHostAction {
    /// Launch the host TUI and open a plugin-owned surface.
    OpenTuiSurface {
        /// Plugin surface kind.
        surface_kind: String,
        /// Repository path used as surface context.
        repo_path: Option<std::path::PathBuf>,
        /// Plugin-defined string options for the surface.
        options: std::collections::BTreeMap<String, String>,
    },
    /// Attach the host terminal to a session selected by the plugin.
    AttachSession {
        /// Session to attach.
        session_id: bcode_session_models::SessionId,
    },
    /// Open a session selected by the plugin in the host TUI, under the launch's execution
    /// mode.
    OpenSessionTui {
        /// Session to open.
        session_id: bcode_session_models::SessionId,
    },
}

/// Result of a statically linked plugin CLI invocation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaticCliOutcome {
    /// Optional action for the CLI host to perform.
    pub host_action: Option<StaticCliHostAction>,
}

/// Future returned by a statically linked plugin CLI handler.
pub type StaticCliFuture =
    Pin<Box<dyn Future<Output = Result<StaticCliOutcome, String>> + Send + 'static>>;

/// Rust-native CLI contribution from a statically linked plugin.
///
/// This API deliberately uses Clap directly. It is not part of the dynamic-library ABI.
/// Hosts and static plugins compile against the same SDK contract; changes to these
/// Rust function signatures require rebuilding both, not a dynamic ABI version change.
#[derive(Clone, Copy)]
pub struct StaticCliRegistration {
    /// Build the plugin-owned top-level command.
    pub command: fn() -> clap::Command,
    /// Classify whether the host must ensure its daemon before this invocation.
    ///
    /// Receives the plugin's top-level command matches, not the composed root matches.
    /// This must be a side-effect-free classification of parsed arguments: it must not
    /// connect to a daemon, read credentials, or execute the command. Returning false
    /// defers daemon startup; it does not grant execution authority or promise that a
    /// returned host action will never need a daemon later.
    pub requires_daemon: fn(&clap::ArgMatches) -> bool,
    /// Invoke the plugin command using matches from the composed root parser.
    pub invoke: fn(clap::ArgMatches) -> StaticCliFuture,
    /// Invoke the plugin command under the launch's execution mode
    /// (`--dangerously-bypass-all-permissions` or `--disable-all-tools`), for commands that
    /// admit agent turns. `None` rejects those flags for the command.
    pub invoke_with_execution: Option<fn(clap::ArgMatches, StaticCliExecution) -> StaticCliFuture>,
}

/// The execution mode a CLI launch asked for, handed to plugin commands that admit agent turns.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StaticCliExecution {
    /// Permission authorization for the turns the command admits.
    pub permission_mode: bcode_session_models::TurnPermissionMode,
    /// Tool availability for the turns the command admits.
    pub tool_policy: bcode_session_models::TurnToolPolicy,
}

impl StaticCliExecution {
    /// Whether the launch bypasses permission policy.
    #[must_use]
    pub fn bypasses_permissions(self) -> bool {
        self.permission_mode == bcode_session_models::TurnPermissionMode::Bypass
    }

    /// Whether the launch disables agent tools.
    #[must_use]
    pub fn disables_tools(self) -> bool {
        self.tool_policy == bcode_session_models::TurnToolPolicy::Disabled
    }
}

impl std::fmt::Debug for StaticCliRegistration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StaticCliRegistration")
            .finish_non_exhaustive()
    }
}

/// Common imports for plugin authors.
pub mod prelude {
    /// Return registered shared-runtime migration adapters.
    pub use crate::definition::{
        BcodePluginService, PluginDefinition, PluginMetadata, ProductComponentExtension,
        ProductInvocationContext, ProductInvocationHost, ProductRegistrations,
        SharedInvocationHost, SharedProductHostBridge, concurrent_plugin_definition,
        concurrent_plugin_definition_with_host, concurrent_plugin_definition_with_registrations,
        rust_plugin_definition, rust_plugin_definition_with_host,
        rust_plugin_definition_with_registrations,
    };
    #[cfg(feature = "tui")]
    pub use crate::tui::{
        PluginSessionViewSubscription, PluginSessionViewSubscriptionRequest,
        PluginSessionViewUpdate, PluginTuiAction, PluginTuiHost, PluginTuiHostError,
        PluginTuiRegistry, PluginTuiSurface, PluginTuiSurfaceFactory, PluginTuiSurfaceOpenRequest,
        TokioPluginTuiHost,
    };
    pub use crate::workspace_access::{
        WorkspaceAccessGrant, WorkspaceAccessRequest, WorkspaceContext, WorkspaceResourceGrant,
        WorkspaceResourceRequest,
    };
    pub use crate::{
        AuthRegistrar, CURRENT_PLUGIN_ABI_VERSION, CommandRegistrar, ConcurrentRustPlugin,
        DEFAULT_TRANSIENT_PROGRESS_MAX_ENCODED_BYTES, DEFAULT_TRANSIENT_PROGRESS_MIN_INTERVAL_MS,
        EXIT_ERROR, NativeEventContext, NativeServiceContext, PluginError, PluginEvent,
        PresentationUpdateError, PrimaryPresentationPublisher, RustPlugin, ServiceBridge,
        ServiceBridgeCallback, ServiceBridgeError, ServiceBridgeRequest, ServiceBridgeResponse,
        ServiceError, ServiceEventCallback, ServiceEventEmitter, ServiceRequest, ServiceResponse,
        TransientProgressError, TransientProgressLimits, TransientProgressPublisher, call_endpoint,
        command_service, decode_endpoint_request, decode_endpoint_request_payload,
        decode_endpoint_response, decode_endpoint_response_payload, endpoint_request,
        endpoint_request_payload, endpoint_response, prepare_tool, prepare_tool_from_definitions,
        serve_generated, tool_service,
    };
    pub use crate::{ProductHostBridge, define_plugin};
}

#[cfg(test)]
mod tests {

    /// The window `emitter_waits_for_credit_and_stops_when_the_stream_ends` controls.
    #[derive(Default)]
    struct TestWindow {
        state: std::sync::Mutex<(bool, bool, Option<std::task::Waker>)>,
    }

    impl TestWindow {
        fn set(&self, ready: bool, closed: bool) {
            let waker = {
                let mut state = self.state.lock().unwrap();
                state.0 = ready;
                state.1 = closed;
                state.2.take()
            };
            if let Some(waker) = waker {
                waker.wake();
            }
        }
    }

    extern "C" fn count_event(_: *const u8, _: usize, user_data: *mut c_void) {
        // SAFETY: the test keeps the counter alive for every emit.
        unsafe { &*user_data.cast::<std::sync::atomic::AtomicUsize>() }
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    #[test]
    fn emitter_waits_for_credit_and_stops_when_the_stream_ends() {
        let window = Arc::new(TestWindow::default());
        let readiness: super::EventReadiness = {
            let window = Arc::clone(&window);
            Arc::new(move |cx| {
                let mut state = window.state.lock().unwrap();
                if state.1 {
                    std::task::Poll::Ready(Err("closed".to_owned()))
                } else if state.0 {
                    std::task::Poll::Ready(Ok(()))
                } else {
                    state.2 = Some(cx.waker().clone());
                    std::task::Poll::Pending
                }
            })
        };
        let delivered = std::sync::atomic::AtomicUsize::new(0);
        let emitter = ServiceEventEmitter::new(
            Some(count_event),
            std::ptr::from_ref(&delivered).cast_mut().cast(),
        )
        .with_readiness(readiness);
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| emitter.try_emit(b"first"));
            // The emit parks while the window is full.
            while window.state.lock().unwrap().2.is_none() {
                std::thread::yield_now();
            }
            assert_eq!(delivered.load(std::sync::atomic::Ordering::SeqCst), 0);
            window.set(true, false);
            assert_eq!(waiting.join().unwrap(), Ok(()));
        });
        assert_eq!(delivered.load(std::sync::atomic::Ordering::SeqCst), 1);
        window.set(false, true);
        assert!(emitter.try_emit(b"second").is_err());
        assert_eq!(delivered.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
    use super::{
        PresentationUpdateError, PrimaryPresentationPublisher, SERVICE_BRIDGE_STATUS_OK,
        ServiceBridge, ServiceBridgeRequest, ServiceBridgeResponse, ServiceCancellation,
        ServiceEventEmitter, ServiceRequest, ServiceResponse, TransientProgressError,
        TransientProgressLimits, TransientProgressPublisher,
    };
    use serde::{Deserialize, Serialize};
    use std::collections::BTreeMap;
    use std::ffi::c_void;
    use std::sync::{Arc, Mutex, atomic::AtomicBool};

    #[test]
    fn async_cancellation_wakes_registered_observer_without_a_timer() {
        struct CountWake(std::sync::atomic::AtomicUsize);
        impl std::task::Wake for CountWake {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let counter = Arc::new(CountWake(std::sync::atomic::AtomicUsize::new(0)));
        let waker = std::task::Waker::from(Arc::clone(&counter));
        let mut context = std::task::Context::from_waker(&waker);
        let cancellation = ServiceCancellation::default();
        let observer = cancellation.clone();
        let mut cancelled = std::pin::pin!(observer.cancelled());
        assert!(cancelled.as_mut().poll(&mut context).is_pending());
        assert!(cancelled.as_mut().poll(&mut context).is_pending());
        assert_eq!(counter.0.load(std::sync::atomic::Ordering::SeqCst), 0);
        cancellation.cancel();
        assert_eq!(counter.0.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(cancelled.as_mut().poll(&mut context).is_ready());
        let mut again = std::pin::pin!(cancellation.cancelled());
        assert!(again.as_mut().poll(&mut context).is_ready());
    }

    #[test]
    fn cancellation_racing_with_wait_registration_wakes_all_waiters() {
        for _ in 0..64 {
            let cancellation = ServiceCancellation::default();
            let barrier = Arc::new(std::sync::Barrier::new(5));
            std::thread::scope(|scope| {
                let mut waiters = Vec::new();
                for _ in 0..4 {
                    let cancellation = cancellation.clone();
                    let barrier = barrier.clone();
                    waiters.push(scope.spawn(move || {
                        barrier.wait();
                        let started = std::time::Instant::now();
                        assert!(cancellation.wait_cancelled(std::time::Duration::from_secs(5)));
                        assert!(started.elapsed() < std::time::Duration::from_secs(2));
                    }));
                }
                barrier.wait();
                cancellation.cancel();
                cancellation.cancel();
                for waiter in waiters {
                    waiter.join().expect("waiter wakes promptly");
                }
            });
            assert!(cancellation.wait_cancelled(std::time::Duration::ZERO));
        }
    }

    #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
    struct ExamplePayload {
        value: String,
    }

    extern "C" fn collect_progress_event(
        payload: *const u8,
        payload_len: usize,
        user_data: *mut c_void,
    ) {
        let events = unsafe { &*(user_data.cast::<Mutex<Vec<Vec<u8>>>>()) };
        let payload = unsafe { std::slice::from_raw_parts(payload, payload_len) };
        events
            .lock()
            .expect("event collector")
            .push(payload.to_vec());
    }

    #[test]
    fn primary_presentation_publisher_replaces_without_terminal_cleanup() {
        let events: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());
        let emitter = ServiceEventEmitter::new(
            Some(collect_progress_event),
            std::ptr::from_ref(&events).cast_mut().cast(),
        );
        let mut presentation = PrimaryPresentationPublisher::with_limits_and_cancellation(
            emitter,
            "call-1",
            "example.plugin",
            "example.presentation",
            1,
            bcode_tool::ToolPresentationRetention::RetainLatest,
            TransientProgressLimits {
                max_encoded_bytes: 1024,
                min_interval_ms: 0,
            },
            ServiceCancellation::default(),
        );

        assert_eq!(
            presentation
                .replace(&serde_json::json!({"step": 1}))
                .expect("first replacement"),
            1
        );
        assert_eq!(
            presentation
                .replace(&serde_json::json!({"step": 2}))
                .expect("second replacement"),
            2
        );
        assert_eq!(
            presentation
                .replace_with_artifact_if_ready(
                    &serde_json::json!({"step": 3}),
                    bcode_tool::ToolContributionArtifact {
                        artifact_id: "artifact-1".to_owned(),
                        reference_key: "bytes".to_owned(),
                        content_type: None,
                        storage_uri: "file:///tmp/artifact".to_owned(),
                        committed_bytes: 3,
                        revision: 3,
                        finalized: true,
                        availability: Some("complete".to_owned()),
                    },
                )
                .expect("finalized replacement"),
            Some(3)
        );

        let decoded = events
            .lock()
            .expect("event collector")
            .iter()
            .map(|payload| {
                bcode_tool::decode_presentation_update(payload).expect("presentation update")
            })
            .collect::<Vec<_>>();
        assert_eq!(decoded.len(), 3);
        assert!(decoded.iter().all(|update| {
            update.invocation_id == "call-1"
                && update.producer_id == "example.plugin"
                && update.identity == bcode_tool::ToolPresentationIdentity::Primary
                && update.retention == bcode_tool::ToolPresentationRetention::RetainLatest
        }));
        assert_eq!(decoded[0].revision, 1);
        assert_eq!(decoded[1].revision, 2);
        assert_eq!(decoded[1].payload, serde_json::json!({"step": 2}));
        assert_eq!(decoded[2].revision, 3);
        assert!(
            decoded[2]
                .artifact
                .as_ref()
                .is_some_and(|artifact| artifact.finalized)
        );
        assert_eq!(
            presentation
                .replace_as(
                    "example.presentation.final",
                    2,
                    &serde_json::json!({"step": 4}),
                )
                .expect("schema replacement"),
            4
        );
        let final_update = events
            .lock()
            .expect("event collector")
            .last()
            .map(|payload| {
                bcode_tool::decode_presentation_update(payload).expect("schema presentation update")
            })
            .expect("final presentation update");
        assert_eq!(final_update.schema, "example.presentation.final");
        assert_eq!(final_update.schema_version, 2);
    }

    #[test]
    fn primary_presentation_publisher_enforces_limits_and_cancellation() {
        let events: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());
        let emitter = ServiceEventEmitter::new(
            Some(collect_progress_event),
            std::ptr::from_ref(&events).cast_mut().cast(),
        );
        let mut oversized = PrimaryPresentationPublisher::with_limits_and_cancellation(
            emitter.clone(),
            "call-1",
            "example.plugin",
            "example.presentation",
            1,
            bcode_tool::ToolPresentationRetention::ActiveOnly,
            TransientProgressLimits {
                max_encoded_bytes: 1,
                min_interval_ms: 0,
            },
            ServiceCancellation::default(),
        );
        assert!(matches!(
            oversized.replace(&serde_json::json!({"value": "large"})),
            Err(PresentationUpdateError::TooLarge { maximum: 1, .. })
        ));
        assert_eq!(oversized.revision(), 0);

        let cancellation = ServiceCancellation::default();
        let mut cancelled = PrimaryPresentationPublisher::with_limits_and_cancellation(
            emitter,
            "call-2",
            "example.plugin",
            "example.presentation",
            1,
            bcode_tool::ToolPresentationRetention::RetainLatest,
            TransientProgressLimits::default(),
            cancellation.clone(),
        );
        cancellation.cancel();
        assert!(matches!(
            cancelled.replace(&serde_json::json!({"step": 1})),
            Err(PresentationUpdateError::Cancelled)
        ));
    }

    #[test]
    fn transient_progress_publisher_owns_safe_envelope_defaults_and_cleanup() {
        let events: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());
        let emitter = ServiceEventEmitter::new(
            Some(collect_progress_event),
            std::ptr::from_ref(&events).cast_mut().cast(),
        );
        let mut progress = TransientProgressPublisher::new(
            emitter,
            "call-1",
            "preview",
            "example.plugin",
            "example.progress",
            1,
        );

        assert_eq!(
            progress
                .upsert(&serde_json::json!({"step": 1}))
                .expect("first progress"),
            1
        );
        assert_eq!(
            progress
                .upsert(&serde_json::json!({"step": 2}))
                .expect("second progress"),
            2
        );
        assert_eq!(
            progress
                .append(&serde_json::json!({"lines": ["next"]}))
                .expect("append progress"),
            3
        );
        assert_eq!(progress.finish().expect("finish progress"), 4);
        assert_eq!(progress.finish().expect("repeat finish"), 4);

        let decoded = events
            .lock()
            .expect("event collector")
            .iter()
            .map(|payload| {
                bcode_tool::decode_contribution_envelope(payload).expect("progress envelope")
            })
            .collect::<Vec<_>>();
        assert_eq!(decoded.len(), 4);
        assert!(decoded.iter().all(|envelope| {
            envelope.placement == bcode_tool::ToolContributionPlacement::Progress
                && envelope.contribution.persistence
                    == bcode_tool::ToolContributionPersistence::Transient
        }));
        assert_eq!(decoded[0].contribution.sequence, 1);
        assert_eq!(decoded[1].contribution.sequence, 2);
        assert_eq!(decoded[2].contribution.sequence, 3);
        assert_eq!(
            decoded[2].contribution.operation,
            bcode_tool::ToolContributionOperation::Append
        );
        assert_eq!(decoded[3].contribution.sequence, 4);
        assert_eq!(
            decoded[3].contribution.operation,
            bcode_tool::ToolContributionOperation::Remove
        );
        assert_eq!(decoded[3].contribution.payload, serde_json::Value::Null);
    }

    #[test]
    fn semantic_credentials_are_owner_scoped_borrowed_and_secret_safe() {
        let secret = "semantic-test-secret";
        let context = super::PluginConfigContext {
            secrets: BTreeMap::from([
                ("example.plugin/exa/api_key".to_owned(), secret.to_owned()),
                (
                    "other.plugin/exa/api_key".to_owned(),
                    "other-secret".to_owned(),
                ),
            ]),
            ..super::PluginConfigContext::default()
        };
        let credentials = context.credentials("example.plugin");
        let value = credentials
            .require("exa", "api_key")
            .expect("owned semantic credential");
        assert_eq!(value, secret);
        assert_eq!(
            value.as_ptr(),
            context.secrets["example.plugin/exa/api_key"].as_ptr()
        );
        assert_eq!(credentials.get("missing", "api_key"), None);
        assert_eq!(credentials.get("exa/other", "api_key"), None);
        assert_eq!(
            credentials.require("exa", "missing"),
            Err(super::PluginCredentialError::Unavailable)
        );
        let error = credentials
            .require("exa/other", "api_key")
            .expect_err("invalid provider identifier");
        assert_eq!(
            error,
            super::PluginCredentialError::InvalidIdentifier {
                field: "provider_id"
            }
        );
        let encoded = format!("{error:?} {error}");
        assert!(!encoded.contains(secret));
        assert!(!encoded.contains("other-secret"));
    }

    #[test]
    fn native_service_context_credentials_use_host_bound_plugin_id() {
        let context = super::NativeServiceContext {
            plugin_id: "example.plugin".to_owned(),
            request: ServiceRequest {
                interface_id: "example/v1".to_owned(),
                operation: "run".to_owned(),
                payload: Vec::new(),
            },
            config: super::PluginConfigContext {
                secrets: BTreeMap::from([
                    ("example.plugin/exa/api_key".to_owned(), "owned".to_owned()),
                    ("other.plugin/exa/api_key".to_owned(), "other".to_owned()),
                ]),
                ..super::PluginConfigContext::default()
            },
            events: ServiceEventEmitter::default(),
            cancellation: ServiceCancellation::default(),
            bridge: ServiceBridge::default(),
            transient_progress_limits: TransientProgressLimits::default(),
        };
        assert_eq!(context.credentials().get("exa", "api_key"), Some("owned"));
        assert_ne!(context.credentials().get("exa", "api_key"), Some("other"));
    }

    #[test]
    fn plugin_config_context_round_trips_optional_state_root_and_defaults_compatibly() {
        let context = super::PluginConfigContext {
            config: serde_json::json!({"enabled": true}),
            redacted_config: serde_json::json!({"enabled": true}),
            secrets: BTreeMap::new(),
            state_root: Some(std::path::PathBuf::from("/state/plugins/example")),
            durable_state_root: None,
        };
        let encoded = serde_json::to_value(&context).expect("config context encodes");
        let decoded: super::PluginConfigContext =
            serde_json::from_value(encoded).expect("config context decodes");
        assert_eq!(decoded, context);

        let legacy: super::PluginConfigContext = serde_json::from_value(serde_json::json!({
            "config": null,
            "redacted_config": null,
            "secrets": {}
        }))
        .expect("legacy config context decodes");
        assert!(legacy.state_root.is_none());
    }

    #[test]
    fn native_service_context_progress_helper_uses_host_identity_and_limits() {
        let events: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());
        let context = super::NativeServiceContext {
            plugin_id: "example.plugin".to_owned(),
            request: ServiceRequest {
                interface_id: "example/v1".to_owned(),
                operation: "run".to_owned(),
                payload: Vec::new(),
            },
            config: super::PluginConfigContext::default(),
            events: ServiceEventEmitter::new(
                Some(collect_progress_event),
                std::ptr::from_ref(&events).cast_mut().cast(),
            ),
            cancellation: ServiceCancellation::default(),
            bridge: ServiceBridge::default(),
            transient_progress_limits: TransientProgressLimits {
                max_encoded_bytes: 1024,
                min_interval_ms: 7,
            },
        };
        let mut progress = context.transient_progress("call-1", "preview", "example.progress", 1);
        assert_eq!(progress.limits(), context.transient_progress_limits);
        progress
            .upsert(&serde_json::json!({"step": 1}))
            .expect("context progress");
        let envelope: bcode_tool::ToolContributionEnvelope = {
            let encoded = events.lock().expect("event collector");
            bcode_tool::decode_tool_event_value(&encoded[0]).expect("progress envelope")
        };
        assert_eq!(envelope.contribution.producer_id, context.plugin_id);
    }

    #[test]
    fn transient_progress_publisher_enforces_availability_bounds_and_cadence() {
        let mut unavailable = TransientProgressPublisher::new(
            ServiceEventEmitter::default(),
            "call-1",
            "preview",
            "example.plugin",
            "example.progress",
            1,
        );
        assert!(matches!(
            unavailable.upsert(&serde_json::json!({"step": 1})),
            Err(TransientProgressError::Unavailable)
        ));
        assert_eq!(unavailable.sequence(), 0);

        let events: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());
        let emitter = ServiceEventEmitter::new(
            Some(collect_progress_event),
            std::ptr::from_ref(&events).cast_mut().cast(),
        );
        let mut bounded = TransientProgressPublisher::with_limits(
            emitter.clone(),
            "call-1",
            "preview",
            "example.plugin",
            "example.progress",
            1,
            TransientProgressLimits {
                max_encoded_bytes: 1,
                min_interval_ms: 0,
            },
        );
        assert!(matches!(
            bounded.upsert(&serde_json::json!({"step": 1})),
            Err(TransientProgressError::TooLarge { maximum: 1, .. })
        ));
        assert_eq!(bounded.sequence(), 0);
        assert!(events.lock().expect("event collector").is_empty());

        let mut cadence = TransientProgressPublisher::with_limits(
            emitter.clone(),
            "call-1",
            "preview",
            "example.plugin",
            "example.progress",
            1,
            TransientProgressLimits {
                max_encoded_bytes: 1024,
                min_interval_ms: 60_000,
            },
        );
        assert_eq!(
            cadence
                .upsert_if_ready(&serde_json::json!({"step": 1}))
                .expect("first snapshot"),
            Some(1)
        );
        assert_eq!(
            cadence
                .upsert_if_ready(&serde_json::json!({"step": 2}))
                .expect("coalesced snapshot"),
            None
        );
        assert_eq!(cadence.finish().expect("terminal cleanup"), 2);
        assert!(matches!(
            cadence.upsert(&serde_json::json!({"step": 3})),
            Err(TransientProgressError::Finished)
        ));
        assert_eq!(cadence.finish().expect("idempotent cleanup"), 2);

        let cancelled = ServiceCancellation::default();
        let mut cancelled_progress = TransientProgressPublisher::with_limits_and_cancellation(
            emitter,
            "call-cancelled",
            "preview",
            "example.plugin",
            "example.progress",
            1,
            TransientProgressLimits {
                max_encoded_bytes: 1024,
                min_interval_ms: 0,
            },
            cancelled.clone(),
        );
        cancelled.cancel();
        assert!(matches!(
            cancelled_progress.upsert(&serde_json::json!({"step": 1})),
            Err(TransientProgressError::Cancelled)
        ));
        assert_eq!(cancelled_progress.finish().expect("cancelled cleanup"), 1);
    }

    #[test]
    fn transient_progress_publisher_reports_serialization_failure() {
        struct BrokenPayload;
        impl Serialize for BrokenPayload {
            fn serialize<S>(&self, _serializer: S) -> Result<S::Ok, S::Error>
            where
                S: serde::Serializer,
            {
                Err(serde::ser::Error::custom("broken payload"))
            }
        }

        let events: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());
        let emitter = ServiceEventEmitter::new(
            Some(collect_progress_event),
            std::ptr::from_ref(&events).cast_mut().cast(),
        );
        let mut progress = TransientProgressPublisher::new(
            emitter,
            "call-1",
            "preview",
            "example.plugin",
            "example.progress",
            1,
        );
        assert!(matches!(
            progress.upsert(&BrokenPayload),
            Err(TransientProgressError::Encode(_))
        ));
        assert_eq!(progress.sequence(), 0);
        assert!(events.lock().expect("event collector").is_empty());
    }

    #[test]
    fn transient_progress_publisher_rejects_exhausted_sequence() {
        let events: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());
        let emitter = ServiceEventEmitter::new(
            Some(collect_progress_event),
            std::ptr::from_ref(&events).cast_mut().cast(),
        );
        let mut progress = TransientProgressPublisher::new(
            emitter,
            "call-1",
            "preview",
            "example.plugin",
            "example.progress",
            1,
        );
        progress.sequence = u64::MAX;
        assert!(matches!(
            progress.upsert(&serde_json::json!({"step": 1})),
            Err(TransientProgressError::SequenceExhausted)
        ));
        assert!(events.lock().expect("event collector").is_empty());
    }

    #[test]
    fn service_request_decodes_json_payload() {
        let request = ServiceRequest {
            interface_id: "example/v1".to_string(),
            operation: "read".to_string(),
            payload: br#"{"value":"hello"}"#.to_vec(),
        };

        let payload = request
            .payload_json::<ExamplePayload>()
            .expect("payload should decode");
        assert_eq!(
            payload,
            ExamplePayload {
                value: "hello".to_string()
            }
        );
    }

    #[test]
    fn service_response_encodes_json_payload() {
        let response = ServiceResponse::json(&ExamplePayload {
            value: "hello".to_string(),
        })
        .expect("payload should encode");

        let payload = response
            .payload_json::<ExamplePayload>()
            .expect("payload should decode");
        assert_eq!(
            payload,
            ExamplePayload {
                value: "hello".to_string()
            }
        );
    }

    extern "C" fn bridge_callback(
        request_ptr: *const u8,
        request_len: usize,
        output_ptr: *mut u8,
        output_capacity: usize,
        output_len: *mut usize,
        user_data: *mut c_void,
    ) -> i32 {
        let request = unsafe { std::slice::from_raw_parts(request_ptr, request_len) };
        let request = serde_json::from_slice::<ServiceBridgeRequest>(request)
            .expect("bridge request should decode");
        let requests = unsafe { &*user_data.cast::<Mutex<Vec<ServiceBridgeRequest>>>() };
        requests
            .lock()
            .expect("request lock should not be poisoned")
            .push(request.clone());
        let response =
            match &request {
                ServiceBridgeRequest::Exchange(_) => {
                    ServiceBridgeResponse::Exchange(bcode_tool::ToolExchangeResolution::Responded {
                        payload: serde_json::json!({"answer": true}),
                    })
                }
                ServiceBridgeRequest::ReceiveInput { .. } => {
                    ServiceBridgeResponse::Input(bcode_tool::ToolInvocationInputResolution::Closed)
                }
                ServiceBridgeRequest::InvokeService(_) => ServiceBridgeResponse::Service(
                    bcode_tool::ToolInvocationServiceResolution::Unsupported,
                ),
                ServiceBridgeRequest::WriteArtifact(_) => ServiceBridgeResponse::Artifact(
                    bcode_tool::ToolArtifactWriteResolution::TooLarge { max_bytes: 42 },
                ),
            };
        let encoded = serde_json::to_vec(&response).expect("response should encode");
        assert!(encoded.len() <= output_capacity);
        unsafe {
            *output_len = encoded.len();
            std::ptr::copy_nonoverlapping(encoded.as_ptr(), output_ptr, encoded.len());
        }
        SERVICE_BRIDGE_STATUS_OK
    }

    #[test]
    fn service_bridge_round_trips_neutral_exchange_payload() {
        let requests = Mutex::new(Vec::<ServiceBridgeRequest>::new());
        let bridge = ServiceBridge::new(
            Some(bridge_callback),
            (&raw const requests).cast_mut().cast::<c_void>(),
            ServiceCancellation::default(),
        );
        let request = ServiceBridgeRequest::Exchange(bcode_tool::ToolExchangeRequest {
            invocation_id: "invoke".to_string(),
            exchange_id: "exchange".to_string(),
            producer_id: "producer".to_string(),
            schema: "example.exchange".to_string(),
            schema_version: 1,
            payload: serde_json::Value::Null,
            response_policy: bcode_tool::ToolExchangeResponsePolicy::Required,
        });

        let response = bridge.request(&request).expect("bridge should respond");

        assert!(matches!(
            response,
            ServiceBridgeResponse::Exchange(bcode_tool::ToolExchangeResolution::Responded { .. })
        ));
        assert_eq!(
            requests
                .lock()
                .expect("request lock should not be poisoned")
                .as_slice(),
            &[request]
        );
    }

    #[test]
    fn service_bridge_supports_all_request_families() {
        let requests = Mutex::new(Vec::<ServiceBridgeRequest>::new());
        let bridge = ServiceBridge::new(
            Some(bridge_callback),
            (&raw const requests).cast_mut().cast::<c_void>(),
            ServiceCancellation::default(),
        );
        let input = ServiceBridgeRequest::ReceiveInput {
            invocation_id: "invoke".to_string(),
            timeout_ms: None,
        };
        let service =
            ServiceBridgeRequest::InvokeService(bcode_tool::ToolInvocationServiceRequest {
                invocation_id: "invoke".to_string(),
                request_id: "service".to_string(),
                route_id: None,
                interface_id: "example/v1".to_string(),
                operation: "run".to_string(),
                payload: serde_json::Value::Null,
            });
        let artifact = ServiceBridgeRequest::WriteArtifact(bcode_tool::ToolArtifactWriteRequest {
            invocation_id: "invoke".to_string(),
            artifact_id: "artifact".to_string(),
            content_type: "text/plain".to_string(),
            bytes: b"hello".to_vec(),
            metadata: serde_json::Value::Null,
        });

        assert!(matches!(
            bridge.request(&input),
            Ok(ServiceBridgeResponse::Input(_))
        ));
        assert!(matches!(
            bridge.request(&service),
            Ok(ServiceBridgeResponse::Service(_))
        ));
        assert!(matches!(
            bridge.request(&artifact),
            Ok(ServiceBridgeResponse::Artifact(_))
        ));
    }

    #[test]
    fn service_bridge_rejects_cancelled_invocation_before_callback() {
        let requests = Mutex::new(Vec::<ServiceBridgeRequest>::new());
        let cancelled = Arc::new(AtomicBool::new(true));
        let bridge = ServiceBridge::new(
            Some(bridge_callback),
            (&raw const requests).cast_mut().cast::<c_void>(),
            ServiceCancellation::new(cancelled),
        );
        let request = ServiceBridgeRequest::ReceiveInput {
            invocation_id: "invoke".to_string(),
            timeout_ms: None,
        };

        assert_eq!(
            bridge.request(&request),
            Err(super::ServiceBridgeError::Cancelled)
        );
        assert!(
            requests
                .lock()
                .expect("request lock should not be poisoned")
                .is_empty()
        );
    }

    extern "C" fn mismatched_bridge_callback(
        _request_ptr: *const u8,
        _request_len: usize,
        output_ptr: *mut u8,
        output_capacity: usize,
        output_len: *mut usize,
        _user_data: *mut c_void,
    ) -> i32 {
        let response =
            ServiceBridgeResponse::Exchange(bcode_tool::ToolExchangeResolution::Cancelled);
        let encoded = serde_json::to_vec(&response).expect("response should encode");
        assert!(encoded.len() <= output_capacity);
        unsafe {
            *output_len = encoded.len();
            std::ptr::copy_nonoverlapping(encoded.as_ptr(), output_ptr, encoded.len());
        }
        SERVICE_BRIDGE_STATUS_OK
    }

    #[test]
    fn async_bridge_abandonment_cancels_only_admitted_pending_requests() {
        use std::future::Future as _;
        let bridge = super::AsyncServiceBridge::new(|_, _| std::future::pending());
        let request = || ServiceBridgeRequest::ReceiveInput {
            invocation_id: "invocation".into(),
            timeout_ms: None,
        };
        let cancellation = ServiceCancellation::default();
        drop(bridge.request(request(), cancellation.clone()));
        assert!(!cancellation.is_cancelled());
        let mut pending = Box::pin(bridge.request(request(), cancellation.clone()));
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(pending.as_mut().poll(&mut context).is_pending());
        drop(pending);
        assert!(cancellation.is_cancelled());

        let completed = super::AsyncServiceBridge::new(|_, _| async {
            Err(super::ServiceBridgeError::Cancelled)
        });
        let cancellation = ServiceCancellation::default();
        let mut ready = Box::pin(completed.request(request(), cancellation.clone()));
        assert!(ready.as_mut().poll(&mut context).is_ready());
        drop(ready);
        assert!(!cancellation.is_cancelled());
    }

    #[test]
    fn service_bridge_rejects_response_from_wrong_operation_family() {
        let requests = Mutex::new(Vec::<ServiceBridgeRequest>::new());
        let bridge = ServiceBridge::new(
            Some(mismatched_bridge_callback),
            (&raw const requests).cast_mut().cast::<c_void>(),
            ServiceCancellation::default(),
        );
        let request = ServiceBridgeRequest::ReceiveInput {
            invocation_id: "invoke".to_string(),
            timeout_ms: None,
        };

        assert_eq!(
            bridge.request(&request),
            Err(super::ServiceBridgeError::UnexpectedResponse {
                expected: "input",
                actual: "exchange",
            })
        );
    }

    #[test]
    fn service_bridge_rejects_request_over_fixed_bound() {
        let requests = Mutex::new(Vec::<ServiceBridgeRequest>::new());
        let bridge = ServiceBridge::new(
            Some(bridge_callback),
            (&raw const requests).cast_mut().cast::<c_void>(),
            ServiceCancellation::default(),
        );
        let request = ServiceBridgeRequest::ReceiveInput {
            invocation_id: "x".repeat(super::SERVICE_BRIDGE_MAX_REQUEST_BYTES),
            timeout_ms: None,
        };

        assert!(matches!(
            bridge.request(&request),
            Err(super::ServiceBridgeError::RequestTooLarge { .. })
        ));
        assert!(
            requests
                .lock()
                .expect("request lock should not be poisoned")
                .is_empty()
        );
    }

    #[test]
    fn service_response_round_trips_text_payload() {
        let response = ServiceResponse::text("hello");
        assert_eq!(
            response.payload_text().expect("text should decode"),
            "hello"
        );
    }
}

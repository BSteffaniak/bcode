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
mod library_runtime;
pub mod loop_advisory;
pub mod managed_session;
pub mod milestones;
pub mod model_provider_service;
pub mod notifications;
pub mod prompt_contribution;
pub mod read_admission;
pub mod session_derivation;
pub mod settled_turn;
pub mod tool_events;
pub mod tool_service;
/// Human-friendly path presentation helpers.
pub use bcode_path_display as path;
/// Portable contributor-owned action declarations.
pub use bcode_plugin_models::keymap;
pub use bcode_plugin_models::partial_json;
pub mod process_state;
#[cfg(feature = "tui")]
pub mod tui;
pub mod tui_visual;
pub mod workspace_access;
pub mod worktree_host;
pub use definition::nested_service::{NestedCall, NestedServiceError, ServiceOutcome};
pub use definition::{InvocationHost, InvocationHostPort, ProductInvocationContext};
pub use tool_events::{
    DEFAULT_TRANSIENT_PROGRESS_MAX_ENCODED_BYTES, DEFAULT_TRANSIENT_PROGRESS_MIN_INTERVAL_MS,
    PresentationUpdateError, PrimaryPresentationPublisher, ToolEventSink, TransientProgressError,
    TransientProgressLimits, TransientProgressPublisher,
};
pub use workspace_access::WorkspaceContext;

/// The shared SDK, for macro expansions in plugin crates (`declared_plugin!`).
#[doc(hidden)]
pub use bmux_plugin_sdk as __shared;

/// The endpoint trait every BPDL-generated client endpoint implements, which
/// [`decode_endpoint_request`] and [`endpoint_response`] serve.
pub use bmux_plugin_sdk::TypedServiceEndpoint;

pub use bcode_agent_profile::{ToolPolicyIdentity, ToolPolicyOperation, ToolPolicyPreparation};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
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
    /// Commands, each attributed to its owning plugin.
    #[serde(default)]
    pub commands: Vec<bcode_plugin_models::PluginOwnedCommandContribution>,
    /// Renderer-neutral command contributions.
    #[serde(default)]
    pub command_contributions: Vec<bcode_command::CommandContribution>,
    /// Plugin extensions to the configuration.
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

/// Largest encoded request of one service or extension call between a host and a plugin.
pub const MAX_SERVICE_REQUEST_BYTES: usize = 1024 * 1024;
/// Largest encoded response of one service or extension call between a host and a plugin.
pub const MAX_SERVICE_RESPONSE_BYTES: usize = 1024 * 1024;

/// Whether `payload` fits one extension operation of an installed plugin, as its request or as
/// its outcome.
///
/// BMUX encodes an operation as JSON, each byte of a payload as a number, and bounds the
/// encoding. An operation past the bound ends the instance, so either side has to refuse the
/// payload before.
#[must_use]
pub fn fits_one_operation(payload: &[u8]) -> bool {
    /// More than what stands beside the payload.
    const ENVELOPE: usize = 1024;
    let digits = |byte: &u8| match byte {
        0..=9 => 1,
        10..=99 => 2,
        100..=255 => 3,
    };
    let encoded = payload.iter().map(|byte| digits(byte) + 1).sum::<usize>();
    encoded + ENVELOPE <= bmux_plugin_sdk::abi::MAX_BUFFER_BYTES
}
/// Cloneable cancellation state scoped to one service invocation.
#[derive(Debug, Clone)]
pub struct ServiceCancellation {
    state: Arc<ServiceCancellationState>,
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
    ///
    /// Storing into the flag directly wakes no waiter; use [`Self::cancel`] for that.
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
            shared: None,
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
    /// `cancel` on this handle or any clone wakes the future. A shared runtime token exposes no
    /// wake, so its state is observed whenever the future is polled.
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
    }

    /// Block until cancellation is requested or `timeout` elapses.
    ///
    /// Returns `true` when cancellation was requested.
    ///
    /// # Panics
    ///
    /// Panics if cancellation is not yet requested and `timeout` is too
    /// large to add to the current [`Instant`].
    #[must_use]
    pub fn wait_cancelled(&self, timeout: Duration) -> bool {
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

/// Wait on the calling thread for `future` to finish.
///
/// For a producer with a thread of its own, such as one reading a process's output, that sends
/// events under the consumer's credit. Code on an async executor awaits instead.
pub fn on_this_thread<T>(future: impl Future<Output = T>) -> T {
    /// Wakes the thread waiting for the future.
    struct Parked(std::thread::Thread);
    impl std::task::Wake for Parked {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = std::task::Waker::from(Arc::new(Parked(std::thread::current())));
    let mut cx = std::task::Context::from_waker(&waker);
    let mut future = std::pin::pin!(future);
    loop {
        match future.as_mut().poll(&mut cx) {
            std::task::Poll::Ready(value) => return value,
            // A spurious unpark only polls again.
            std::task::Poll::Pending => std::thread::park(),
        }
    }
}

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

/// Secret-safe semantic credential lookup failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginCredentialError {
    /// An identifier is empty, longer than 128 bytes, or has characters other than ASCII
    /// alphanumerics, `.`, `-` and `_`.
    InvalidIdentifier {
        /// Which part of the name.
        field: &'static str,
    },
    /// The host delivers no such credential to this invocation.
    Unavailable,
    /// A secret reference of the plugin's configuration did not resolve.
    Unresolved {
        /// Which reference and why, without secret material.
        message: String,
    },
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
            Self::Unresolved { message } => {
                write!(
                    formatter,
                    "configured credential did not resolve: {message}"
                )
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
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginConfigContext {
    /// Resolved plugin config; null when the host provided none.
    #[serde(default)]
    pub config: serde_json::Value,
    /// Counterpart of `config` with credential-looking values redacted.
    ///
    /// Only values whose key contains `key`, `secret` or `token` are; a secret under another
    /// name, such as `password`, is still in it.
    #[serde(default)]
    pub redacted_config: serde_json::Value,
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

/// Leaves out both forms of the configuration, since either can hold a credential.
impl std::fmt::Debug for PluginConfigContext {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PluginConfigContext")
            .field("state_root", &self.state_root)
            .field("durable_state_root", &self.durable_state_root)
            .finish_non_exhaustive()
    }
}

impl PluginConfigContext {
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
    /// Returns an error when non-null config cannot deserialize into `T`.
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

/// Exact non-secret selection of one credential; possession of it grants no access.
pub use definition::invocation_host::credential_contract::CredentialSelection as PluginCredentialSelection;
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
impl definition::invocation_services::ConfiguredName {
    /// Validate only the identifiers, never authorization.
    /// # Errors
    /// Rejects malformed identifiers.
    pub fn validate(&self) -> Result<(), PluginCredentialError> {
        semantic_credential_id(&self.provider_id, "provider_id")?;
        semantic_credential_id(&self.credential_id, "credential_id")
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

use std::future::Future;
use std::pin::Pin;

/// Host action requested after a plugin CLI handler completes.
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

/// Result of a plugin CLI invocation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaticCliOutcome {
    /// Optional action for the CLI host to perform.
    pub host_action: Option<StaticCliHostAction>,
    /// Process exit status of a command that worked and reports a result other than success.
    ///
    /// The command prints its own explanation, and Bcode adds nothing to it: it also passes on the status
    /// of another program. One that could not do its work returns an error, which Bcode prints.
    #[serde(default)]
    pub exit_code: u8,
}

/// Future returned by a plugin CLI handler. It runs on a Tokio runtime in either packaging.
pub type StaticCliFuture =
    Pin<Box<dyn Future<Output = Result<StaticCliOutcome, String>> + Send + 'static>>;

/// A command of the `bcode` command line that a plugin has.
///
/// The one registration of it, in the plugin's
/// [`ProductRegistrations`](definition::ProductRegistrations), serves both packagings. Built into
/// the program, it is called directly. Installed as a library, it runs in the same process, with
/// the same streams and terminal, behind the contracts of [`cli_extension`].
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
    /// Invoke the plugin command with the matches of its top-level command, as parsed by the
    /// composed root parser.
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
    pub use crate::definition::{
        BcodePluginService, PluginDefinition, PluginMetadata, ProductComponentExtension,
        ProductInvocationContext, ProductRegistrations, product_invocation,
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
        CURRENT_PLUGIN_ABI_VERSION, DEFAULT_TRANSIENT_PROGRESS_MAX_ENCODED_BYTES,
        DEFAULT_TRANSIENT_PROGRESS_MIN_INTERVAL_MS, EXIT_ERROR, PluginError, PluginEvent,
        PresentationUpdateError, PrimaryPresentationPublisher, ServiceError, ServiceRequest,
        ServiceResponse, ToolEventSink, TransientProgressError, TransientProgressLimits,
        TransientProgressPublisher, call_endpoint, command_service, decode_endpoint_request,
        decode_endpoint_request_payload, decode_endpoint_response,
        decode_endpoint_response_payload, endpoint_request, endpoint_request_payload,
        endpoint_response, on_this_thread, prepare_tool, prepare_tool_from_definitions,
        tool_events, tool_service,
    };
}

#[cfg(test)]
mod tests {

    use super::{ServiceCancellation, ServiceRequest, ServiceResponse};
    use serde::{Deserialize, Serialize};
    use std::sync::Arc;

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

    #[test]
    fn plugin_config_context_round_trips_optional_state_root_and_defaults_compatibly() {
        let context = super::PluginConfigContext {
            config: serde_json::json!({"enabled": true}),
            redacted_config: serde_json::json!({"enabled": true}),
            state_root: Some(std::path::PathBuf::from("/state/plugins/example")),
            durable_state_root: None,
        };
        let encoded = serde_json::to_value(&context).expect("config context encodes");
        let decoded: super::PluginConfigContext =
            serde_json::from_value(encoded).expect("config context decodes");
        assert_eq!(decoded, context);

        let legacy: super::PluginConfigContext = serde_json::from_value(serde_json::json!({
            "config": null,
            "redacted_config": null
        }))
        .expect("legacy config context decodes");
        assert!(legacy.state_root.is_none());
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

    #[test]
    fn service_response_round_trips_text_payload() {
        let response = ServiceResponse::text("hello");
        assert_eq!(
            response.payload_text().expect("text should decode"),
            "hello"
        );
    }
}

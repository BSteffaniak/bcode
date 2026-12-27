//! The boundary between the review UI and whatever hosts it.
//!
//! The UI reaches everything outside its own state through [`ReviewHost`]: the theme, Bcode
//! sessions, plugin services (review-source providers and publishers), the clipboard, task
//! spawning, redraw requests, and opening external targets. Repository reads and stored review
//! state are not host capabilities; the UI calls the `bcode_code_review` data layer directly.
//!
//! The standalone app uses [`StandaloneHost`]. Another host (for example the bcode chat
//! interface embedding the review) implements the same trait without changing the UI.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use bcode_code_review::provider::{ProviderCallError, ProviderTransport};
use bcode_session_models::{ProjectionWindowRequest, SessionId};
use bcode_session_view::follow::{SessionViewFollow, SessionViewFollowUpdate, follow_session_view};
use bcode_session_view_models::ReasoningPresentationPolicy;
use tokio::sync::mpsc;

use crate::theme::HostTheme;

/// Error code of host failures that have no more specific code.
pub const HOST_ERROR_FAILED: &str = "host_failed";

/// Callback that asks the run loop for a frame.
pub type Redraw = Arc<dyn Fn() + Send + Sync>;

/// Updates buffered per followed session before the follower waits for the UI.
const FOLLOW_BUFFER: usize = 16;

/// A failed host operation: a stable error code and a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostError {
    /// Stable error code (the service error code for plugin service failures).
    pub code: String,
    /// Human-readable message.
    pub message: String,
}

impl HostError {
    /// A failure with code [`HOST_ERROR_FAILED`].
    #[must_use]
    pub fn failed(message: impl Into<String>) -> Self {
        Self {
            code: HOST_ERROR_FAILED.to_owned(),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for HostError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for HostError {}

impl From<HostError> for ProviderCallError {
    fn from(error: HostError) -> Self {
        Self {
            code: error.code,
            message: error.message,
        }
    }
}

/// Owned future returned by asynchronous host operations.
pub type HostFuture<T> = Pin<Box<dyn Future<Output = Result<T, HostError>> + Send>>;

/// A detached task handed to [`ReviewHost::spawn`].
pub type HostTask = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Blocking work handed to [`ReviewHost::spawn_blocking`].
pub type BlockingTask = Box<dyn FnOnce() + Send + 'static>;

/// A program to run in the terminal, which the app hands over while it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalCommand {
    /// Program to run.
    pub program: String,
    /// Its arguments.
    pub args: Vec<String>,
}

/// Application id recorded as the origin of every session the review creates.
pub const REVIEW_SESSION_APP_ID: &str = "bcode.code-review";
/// Picker label of review sessions.
pub const REVIEW_SESSION_DISPLAY_NAME: &str = "Code review";

/// What a review session is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewSessionPurpose {
    /// An inline question about a place in the diff.
    Question,
    /// The review assistant dock's conversation.
    Assistant,
    /// A guide writer the review started (a guided review written by one agent).
    Guide,
}

impl ReviewSessionPurpose {
    /// Stable origin context value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Question => "question",
            Self::Assistant => "assistant",
            Self::Guide => "guide",
        }
    }
}

/// Origin context key of a review session's purpose.
pub const ORIGIN_PURPOSE: &str = "purpose";
/// Origin context key of the review workspace a session started in.
pub const ORIGIN_WORKSPACE: &str = "workspace";
/// Origin context key of the stack layer (`#<number>`) that was current when a session started.
pub const ORIGIN_LAYER: &str = "layer";

/// Origin recorded on a review session.
///
/// It names the review app, the session's purpose, the review workspace it started in (none on
/// the reviews home or in the wizard) and the stack layer that was current then. An entry is
/// left out when it would exceed the origin bounds.
#[must_use]
pub fn review_session_origin(
    purpose: ReviewSessionPurpose,
    workspace_id: Option<&str>,
    layer: Option<u64>,
) -> bcode_session_models::SessionOrigin {
    let mut origin = bcode_session_models::SessionOrigin::new(REVIEW_SESSION_APP_ID)
        .with_display_name(REVIEW_SESSION_DISPLAY_NAME)
        .with_context(ORIGIN_PURPOSE, purpose.as_str());
    let entries = [
        workspace_id
            .filter(|id| !id.is_empty())
            .map(|id| (ORIGIN_WORKSPACE, id.to_owned())),
        layer.map(|number| (ORIGIN_LAYER, format!("#{number}"))),
    ];
    for (key, value) in entries.into_iter().flatten() {
        let with = origin.clone().with_context(key, value);
        if with.validate().is_ok() {
            origin = with;
        }
    }
    origin
}

/// One block of turn context sent with a message ([`ReviewHost::submit_turn`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextBlock {
    /// Block label (1-64 bytes).
    pub label: String,
    /// Block text (never empty).
    pub text: String,
    /// Whether only this turn reads the block (it is not stored with the message).
    pub request_only: bool,
}

/// A message to a session: its text, the context blocks it carries, and the agent profile its
/// turn runs with.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TurnRequest {
    /// The message itself: what the user typed, or a prompt the app wrote.
    pub text: String,
    /// Context blocks, stored or request-only.
    pub context: Vec<ContextBlock>,
    /// Agent profile of the turn; the session's agent when `None`.
    pub agent: Option<String>,
    /// Exact tool names the turn may be offered (intersected with the profile by Bcode); every
    /// tool of the profile when `None`.
    pub tool_allowlist: Option<Vec<String>>,
    /// Names the app's own work the message belongs to, such as a guide's fan-out. `None` for
    /// what the reviewer asked: Bcode starts skills only for a person's words.
    pub correlation_id: Option<String>,
}

impl TurnRequest {
    /// The message's text and the metadata its turn is admitted with.
    fn into_admission(self) -> (String, bcode_session_models::TurnAdmissionMetadata) {
        let mut context = bcode_session_models::TurnContext::default();
        for block in self.context {
            let target = if block.request_only {
                &mut context.request_only
            } else {
                &mut context.blocks
            };
            target.push(bcode_session_models::TurnContextBlock::new(
                block.label,
                block.text,
            ));
        }
        let origin = self
            .correlation_id
            .map(|correlation_id| bcode_session_models::TurnOrigin {
                producer: REVIEW_SESSION_APP_ID.to_owned(),
                correlation_id: Some(correlation_id),
                display_label: Some(REVIEW_SESSION_DISPLAY_NAME.to_owned()),
            });
        let admission = bcode_session_models::TurnAdmissionMetadata {
            origin,
            execution: bcode_session_models::TurnExecutionOptions {
                agent_profile: self.agent,
                tool_allowlist: self.tool_allowlist,
                ..bcode_session_models::TurnExecutionOptions::default()
            },
            context,
            ..bcode_session_models::TurnAdmissionMetadata::default()
        };
        (self.text, admission)
    }
}

/// A model Bcode offers, as the review app lists it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ModelOption {
    /// Exact account from daemon discovery or session status. None means ordinary routing.
    pub account_reference: Option<String>,
    /// Model-provider plugin serving it; Bcode's default provider when `None`.
    pub provider: Option<String>,
    /// Display name of the provider, when known.
    pub provider_name: Option<String>,
    /// Model id.
    pub model_id: String,
    /// Display name.
    pub display_name: String,
    /// Context window in tokens, when known.
    pub context_window: Option<u32>,
    /// Input and output prices per million tokens, formatted with their currency, when known.
    pub price: Option<(String, String)>,
    /// Reasoning effort values the model accepts, in order.
    pub effort_values: Vec<String>,
    /// The model's default effort, when known.
    pub default_effort: Option<String>,
}

impl ModelOption {
    /// Compare normalized identities, never display labels or an implicit provider wildcard.
    #[must_use]
    pub fn same_target(&self, other: &Self) -> bool {
        self.provider == other.provider
            && self.account_reference == other.account_reference
            && self.model_id == other.model_id
    }
}

/// One model provider's models, or why they could not be listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderModels {
    /// Model-provider plugin id; empty on the entry reporting that provider accounts could not
    /// be listed.
    pub provider: String,
    /// Display name.
    pub name: String,
    /// Its models, or the reason listing them failed.
    pub models: Result<Vec<ModelOption>, String>,
}

/// The models Bcode offers: its default model and each model provider's models.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ModelCatalog {
    /// Bcode's default model, or why it is unknown.
    pub default: Option<Result<ModelOption, String>>,
    /// Each model provider's models, in Bcode's order.
    pub providers: Vec<ProviderModels>,
}

impl ModelCatalog {
    /// The option for `provider`'s `model_id` without an account, as [`Self::find_account`]
    /// finds it.
    #[must_use]
    pub fn find(&self, provider: Option<&str>, model_id: &str) -> Option<&ModelOption> {
        self.find_account(provider, model_id, None)
    }

    /// Look up display metadata only for the exact normalized target. Never infer a
    /// provider from catalog order when a saved choice follows the application default.
    #[expect(
        clippy::must_use_candidate,
        reason = "Option already signals absence to callers"
    )]
    pub fn find_account(
        &self,
        provider: Option<&str>,
        model_id: &str,
        account: Option<&str>,
    ) -> Option<&ModelOption> {
        let matches = |option: &ModelOption| {
            option.provider.as_deref() == provider
                && option.model_id == model_id
                && option.account_reference.as_deref() == account
        };
        let mut options = self
            .providers
            .iter()
            .filter_map(|listed| listed.models.as_ref().ok())
            .flatten()
            .filter(|option| matches(option));
        let first = options.next();
        if options.next().is_some() {
            return None;
        }
        first.or_else(|| {
            self.default
                .as_ref()?
                .as_ref()
                .ok()
                .filter(|option| matches(option))
        })
    }
}

/// A session's model and reasoning effort, as Bcode reports them.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SessionModel {
    /// The session's model, as a listed option would describe it (effort values included).
    pub model: ModelOption,
    /// The selected effort; the model's default when `None`.
    pub effort: Option<String>,
    /// The model id the session asked for, before Bcode resolved aliases (it can differ from
    /// the model's id without anything being wrong).
    pub requested: Option<String>,
}

/// Error code of a turn whose request-only context the daemon no longer holds.
pub const REQUEST_ONLY_CONTEXT_UNAVAILABLE: &str = "request_only_context_unavailable";

/// A Bcode session as the review app lists it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AppSession {
    /// Session id.
    pub id: String,
    /// Display title, when it has one.
    pub title: Option<String>,
    /// Creation time, in milliseconds since the Unix epoch.
    pub created_at_ms: u64,
    /// Last activity, in milliseconds since the Unix epoch.
    pub updated_at_ms: u64,
    /// Origin app id, when the session has an origin.
    pub origin_app: Option<String>,
    /// Origin context entries.
    pub origin_context: std::collections::BTreeMap<String, String>,
}

impl AppSession {
    /// From a Bcode session summary.
    #[must_use]
    pub fn from_summary(summary: &bcode_session_models::SessionSummary) -> Self {
        Self {
            id: summary.id.to_string(),
            title: summary.title().map(str::to_owned),
            created_at_ms: summary.created_at_ms,
            updated_at_ms: summary.updated_at_ms,
            origin_app: summary.origin.as_ref().map(|origin| origin.app_id.clone()),
            origin_context: summary
                .origin
                .as_ref()
                .map_or_default(|origin| origin.context.clone()),
        }
    }
}

/// One bounded page of the review app's sessions.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AppSessionPage {
    /// Sessions of the page, newest activity first.
    pub sessions: Vec<AppSession>,
    /// Cursor of the next page, when there is one.
    pub next_cursor: Option<String>,
    /// Whether Bcode's catalog was still loading or incomplete.
    pub degraded: bool,
}

/// A permission request waiting for an answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingPermission {
    /// Session that asks.
    pub session_id: String,
    /// Request id.
    pub permission_id: String,
    /// Tool that asks.
    pub tool: String,
}

/// User messages of one bounded history page of a session, newest first.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UserMessagePage {
    /// The page's user messages, newest first.
    pub texts: Vec<String>,
    /// Where the next older page starts, when there is one.
    pub older: Option<bcode_session_models::SessionHistoryCursor>,
}

/// User messages counted in a session's newest history page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TurnCount {
    /// Counted user messages.
    pub turns: usize,
    /// Whether older history was not read (the count is a lower bound).
    pub more: bool,
}

/// A call of one of the app's own tools, sent by Bcode after the call passed its permission
/// rules.
#[derive(Debug)]
pub struct ClientToolCall {
    /// Session that called.
    pub session_id: String,
    /// Tool name.
    pub tool: String,
    /// JSON arguments.
    pub arguments: String,
    /// Where the answer goes.
    pub reply: tokio::sync::oneshot::Sender<ClientToolReply>,
}

/// The app's answer to a [`ClientToolCall`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientToolReply {
    /// The tool ran: the model-visible result.
    Completed(String),
    /// The tool failed or refused.
    Failed {
        /// Stable error code.
        code: String,
        /// Model-visible message.
        message: String,
    },
}

/// Whether the app's tools and profile are registered with Bcode.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ToolLinkState {
    /// Connecting for the first time.
    #[default]
    Connecting,
    /// Registered; sessions claimed are offered the tools.
    Ready,
    /// Registration failed or the connection closed, with why (retried later).
    Failed(String),
}

/// The app's connection that provides its tools and agent profile.
///
/// Sessions are created, claimed and released on it with [`ReviewHost::create_tool_session`],
/// [`ReviewHost::claim_tool_session`] and [`ReviewHost::release_tool_session`].
/// [`StandaloneHost`] claims only the newest 32 claimed sessions again after a reconnect.
#[derive(Debug)]
pub struct ClientToolLink {
    /// Calls of the app's tools, oldest first.
    pub calls: mpsc::Receiver<ClientToolCall>,
    /// Registration state.
    pub state: Arc<Mutex<ToolLinkState>>,
}

/// A session request sent to the tool connection.
enum ToolSessionRequest {
    Create {
        title: String,
        working_directory: PathBuf,
        origin: bcode_session_models::SessionOrigin,
        reply: tokio::sync::oneshot::Sender<Result<String, HostError>>,
    },
    Claim {
        session: SessionId,
        reply: tokio::sync::oneshot::Sender<Result<(), HostError>>,
    },
    Release {
        session: SessionId,
    },
}

/// Sessions listed per catalog page at most.
pub const MAX_APP_SESSION_PAGE: usize = 200;
/// History events read to count a session's turns.
const TURN_COUNT_EVENTS: usize = 200;

/// Session view updates of a followed session. Dropping it stops following.
#[derive(Debug)]
pub struct SessionFollow {
    /// Snapshots and disconnection notices, oldest first.
    pub updates: mpsc::Receiver<SessionViewFollowUpdate>,
}

/// Capabilities the review UI needs from its host.
pub trait ReviewHost: Send + Sync {
    /// The current theme.
    fn theme(&self) -> HostTheme;

    /// Counter that changes whenever [`Self::theme`] does, so the UI can restyle without
    /// comparing themes on every frame.
    fn theme_generation(&self) -> u64;

    /// Create a Bcode session named `title` working in `working_directory` and record `origin`
    /// as the application that created it; returns its id.
    fn create_session(
        &self,
        title: String,
        working_directory: PathBuf,
        origin: bcode_session_models::SessionOrigin,
    ) -> HostFuture<String>;

    /// Create a Bcode session named `title` working in `working_directory` as a child of
    /// `parent` (it shows in Bcode's child monitor and opens like any session); returns its id.
    /// A child starts with fresh context: nothing of the parent's conversation is copied.
    fn create_child_session(
        &self,
        parent: String,
        title: String,
        working_directory: PathBuf,
    ) -> HostFuture<String> {
        let _ = (parent, title, working_directory);
        Box::pin(async { Err(HostError::failed("this host cannot create child sessions")) })
    }

    /// Send `text` to `session_id` as a user message.
    fn send_message(&self, session_id: String, text: String) -> HostFuture<()>;

    /// Submit `request` to `session_id` as a user message with its context blocks and agent
    /// profile.
    ///
    /// The default sends the text alone, for hosts without turn context.
    fn submit_turn(&self, session_id: String, request: TurnRequest) -> HostFuture<()> {
        self.send_message(session_id, request.text)
    }

    /// One bounded page (at most [`MAX_APP_SESSION_PAGE`]) of the sessions the review app
    /// created in `working_directory`, newest activity first.
    fn list_app_sessions(
        &self,
        working_directory: PathBuf,
        cursor: Option<String>,
        limit: usize,
    ) -> HostFuture<AppSessionPage> {
        let _ = (working_directory, cursor, limit);
        Box::pin(async { Err(HostError::failed("this host cannot list sessions")) })
    }

    /// The summaries of `session_ids`, in order; `None` for a session Bcode does not have.
    fn session_summaries(&self, session_ids: Vec<String>) -> HostFuture<Vec<Option<AppSession>>> {
        let _ = session_ids;
        Box::pin(async { Err(HostError::failed("this host cannot read sessions")) })
    }

    /// Give `session_id` the explicit name `name`.
    fn rename_session(&self, session_id: String, name: String) -> HostFuture<()> {
        let _ = (session_id, name);
        Box::pin(async { Err(HostError::failed("this host cannot rename sessions")) })
    }

    /// Delete `session_id` from Bcode.
    fn delete_session(&self, session_id: String) -> HostFuture<()> {
        let _ = session_id;
        Box::pin(async { Err(HostError::failed("this host cannot delete sessions")) })
    }

    /// The models Bcode offers: its default model and each model provider's models, each
    /// listing bounded in time.
    fn model_catalog(&self) -> HostFuture<ModelCatalog> {
        Box::pin(async { Err(HostError::failed("this host cannot list models")) })
    }

    /// The model and reasoning effort of `session_id`.
    fn session_model(&self, session_id: String) -> HostFuture<SessionModel> {
        let _ = session_id;
        Box::pin(async { Err(HostError::failed("this host cannot read session models")) })
    }

    /// Run `session_id`'s turns with `provider`'s `model_id` from its next turn on.
    fn set_session_model(
        &self,
        session_id: String,
        provider: Option<String>,
        model_id: String,
        account_reference: Option<String>,
    ) -> HostFuture<()> {
        let _ = (session_id, provider, model_id, account_reference);
        Box::pin(async { Err(HostError::failed("this host cannot choose models")) })
    }

    /// Run `session_id`'s turns with reasoning `effort` (the model's default when `None`) from
    /// its next turn on.
    fn set_session_reasoning(&self, session_id: String, effort: Option<String>) -> HostFuture<()> {
        let _ = (session_id, effort);
        Box::pin(async {
            Err(HostError::failed(
                "this host cannot choose reasoning effort",
            ))
        })
    }

    /// `session_id`'s runtime permission mode: what its turns run with from now on.
    fn session_permission_mode(
        &self,
        session_id: String,
    ) -> HostFuture<bcode_session_models::TurnPermissionMode> {
        let _ = session_id;
        Box::pin(async {
            Err(HostError::failed(
                "this host cannot change permission modes",
            ))
        })
    }

    /// Step `session_id` into or out of permission bypass; returns the mode now in effect.
    fn set_session_permission_mode(
        &self,
        session_id: String,
        mode: bcode_session_models::TurnPermissionMode,
    ) -> HostFuture<bcode_session_models::TurnPermissionMode> {
        let _ = (session_id, mode);
        Box::pin(async {
            Err(HostError::failed(
                "this host cannot change permission modes",
            ))
        })
    }

    /// Permission requests waiting for an answer, in every session.
    fn pending_permissions(&self) -> HostFuture<Vec<PendingPermission>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// Provide `tools` and agent `profiles` under the review app's provider id, until the
    /// returned link is dropped; registering again after Bcode restarts.
    ///
    /// # Errors
    ///
    /// * [`HostError`] when this host cannot provide tools.
    fn serve_client_tools(
        &self,
        tools: Vec<bcode_tool_models::client_tool::ClientToolDescriptor>,
        profiles: Vec<bcode_agent_profile::client_profile::ClientAgentProfile>,
    ) -> Result<ClientToolLink, HostError> {
        let _ = (tools, profiles);
        Err(HostError::failed("this host cannot provide tools"))
    }

    /// Create a session on the tool connection (see [`Self::serve_client_tools`]), claimed for
    /// the app's tools before it is returned, so its first turn already offers them.
    fn create_tool_session(
        &self,
        title: String,
        working_directory: PathBuf,
        origin: bcode_session_models::SessionOrigin,
    ) -> HostFuture<String> {
        let _ = (title, working_directory, origin);
        Box::pin(async { Err(HostError::failed("this host cannot provide tools")) })
    }

    /// Claim `session_id` for the app's tools; resolves once Bcode offers them from its next
    /// turn on.
    fn claim_tool_session(&self, session_id: String) -> HostFuture<()> {
        let _ = session_id;
        Box::pin(async { Err(HostError::failed("this host cannot provide tools")) })
    }

    /// Stop offering the app's tools to `session_id` from its next turn on.
    fn release_tool_session(&self, session_id: String) -> HostFuture<()> {
        let _ = session_id;
        Box::pin(async { Ok(()) })
    }

    /// Whether Bcode observes `session_id` idle: `Some(true)` when no turn runs and nothing is
    /// queued or waiting for an answer, `Some(false)` when something is, `None` when that cannot
    /// be verified (never read as idle). Reading never changes or attaches the session.
    fn session_idle(&self, session_id: String) -> HostFuture<Option<bool>> {
        let _ = session_id;
        Box::pin(async { Ok(None) })
    }

    /// User messages in the newest history page of `session_id`.
    fn count_turns(&self, session_id: String) -> HostFuture<TurnCount> {
        let _ = session_id;
        Box::pin(async { Err(HostError::failed("this host cannot read history")) })
    }

    /// The user messages of one bounded history page of `session_id`: the newest page, or the
    /// page before `older` (a cursor an earlier page returned). Reading never changes the
    /// session.
    fn user_messages(
        &self,
        session_id: String,
        older: Option<bcode_session_models::SessionHistoryCursor>,
    ) -> HostFuture<UserMessagePage> {
        let _ = (session_id, older);
        Box::pin(async { Err(HostError::failed("this host cannot read history")) })
    }

    /// Answer the pending permission request `permission_id`: allow it (`approved`) or decline
    /// it, once or remembered as a rule (`remember`); with `remember_scope`, allow it with the
    /// remember choice its permission policy proposed for that scope (the permission owner
    /// stores the choice's rules).
    fn resolve_permission(
        &self,
        permission_id: String,
        approved: bool,
        remember: bool,
        remember_scope: Option<bcode_session_models::PermissionRememberScope>,
    ) -> HostFuture<()>;

    /// Stop the running turn of `session_id`.
    fn cancel_turn(&self, session_id: String) -> HostFuture<()>;

    /// Follow a session's live semantic view until the returned receiver is dropped.
    ///
    /// # Errors
    ///
    /// * [`HostError`] when the host cannot follow sessions.
    fn follow_session(
        &self,
        session_id: SessionId,
        projection: ProjectionWindowRequest,
        reasoning_policy: ReasoningPresentationPolicy,
    ) -> Result<SessionFollow, HostError>;

    /// The command that opens `session_id` in Bcode, run while the app hands over the terminal;
    /// `None` when this host cannot open sessions.
    fn open_session_command(&self, session_id: &str) -> Option<ExternalCommand>;

    /// Ids of enabled plugins serving `interface_id`.
    fn plugins_serving(&self, interface_id: String) -> HostFuture<Vec<String>>;

    /// Invoke `operation` of `interface_id` on one plugin and return the response payload.
    fn invoke_plugin(
        &self,
        plugin_id: String,
        interface_id: String,
        operation: String,
        payload: Vec<u8>,
    ) -> HostFuture<Vec<u8>>;

    /// Copy `text` to the system clipboard.
    ///
    /// # Errors
    ///
    /// * [`HostError`] when no clipboard is available or copying fails.
    fn copy_to_clipboard(&self, text: &str) -> Result<(), HostError>;

    /// Open a web address (such as a pull request) without suspending the UI.
    ///
    /// # Errors
    ///
    /// * [`HostError`] when `url` is not an `http` or `https` address, or the opener cannot be
    ///   started.
    fn open_external(&self, url: &str) -> Result<(), HostError>;

    /// Open a file this app wrote with its default program, without suspending the UI.
    ///
    /// # Errors
    ///
    /// * [`HostError`] when the opener cannot be started.
    fn open_file(&self, path: &std::path::Path) -> Result<(), HostError>;

    /// Run `task` in the background and ask for a frame when it finishes, so the UI collects
    /// its result.
    fn spawn(&self, task: HostTask);

    /// Run blocking `task` off the UI thread and ask for a frame when it finishes.
    fn spawn_blocking(&self, task: BlockingTask);

    /// Ask for a new frame; repeated requests before the frame coalesce.
    fn request_redraw(&self);

    /// Ask for a new frame once `delay` has passed (the next frame of an animation).
    fn request_redraw_after(&self, delay: Duration);

    /// Route [`Self::request_redraw`] (and the frames requested when spawned work finishes) to
    /// `redraw`, the wake-up of the loop that drives the UI. The app's own run loop connects it
    /// once it starts; a host that drives the UI from its own loop wakes that loop instead and
    /// can ignore it.
    fn connect_redraw(&self, redraw: Redraw) {
        let _ = redraw;
    }
}

/// [`ProviderTransport`] over a host's plugin services, for review-source provider routing.
pub struct HostTransport<'a>(pub &'a dyn ReviewHost);

impl ProviderTransport for HostTransport<'_> {
    fn plugins_serving(
        &self,
        interface_id: &str,
    ) -> impl Future<Output = Result<Vec<String>, ProviderCallError>> + Send {
        let future = self.0.plugins_serving(interface_id.to_owned());
        async move { future.await.map_err(ProviderCallError::from) }
    }

    fn invoke(
        &self,
        plugin_id: &str,
        interface_id: &str,
        operation: &str,
        payload: Vec<u8>,
    ) -> impl Future<Output = Result<Vec<u8>, ProviderCallError>> + Send {
        let future = self.0.invoke_plugin(
            plugin_id.to_owned(),
            interface_id.to_owned(),
            operation.to_owned(),
            payload,
        );
        async move { future.await.map_err(ProviderCallError::from) }
    }
}

/// How the standalone host reaches Bcode.
#[derive(Debug, Clone)]
pub enum BcodeAccess {
    /// The app runs inside the Bcode executable (`bcode review`): `client` reaches its daemon
    /// (and may start it), and sessions open with `program`.
    Running {
        /// Client of the running Bcode's daemon.
        client: Box<bcode_client::BcodeClient>,
        /// The running Bcode executable.
        program: PathBuf,
    },
    /// The app is its own executable (`bcode-review`) using the user's installed Bcode:
    /// `executable` when given, else the one located from `BCODE_BIN` or `PATH`
    /// ([`bcode_client::BcodeClient::for_installed_bcode`]). It is verified, and its daemon
    /// started when needed, on first use.
    Installed {
        /// The Bcode executable the user chose (`--bcode`), if any.
        executable: Option<PathBuf>,
    },
}

/// The Bcode daemon behind the standalone host, connected lazily for [`BcodeAccess::Installed`]
/// and connected again after the daemon goes away.
struct BcodeConnection {
    access: BcodeAccess,
    installed: tokio::sync::Mutex<Option<bcode_client::InstalledBcode>>,
}

impl BcodeConnection {
    async fn client(&self) -> Result<bcode_client::BcodeClient, HostError> {
        if let BcodeAccess::Running { client, .. } = &self.access {
            return Ok((**client).clone());
        }
        let mut installed = self.installed.lock().await;
        if let Some(installed) = installed.as_ref() {
            return Ok(installed.client().clone());
        }
        let start = bcode_client::InstalledDaemonStart::IfNeeded;
        let connected = match &self.access {
            BcodeAccess::Installed {
                executable: Some(executable),
            } => bcode_client::BcodeClient::for_bcode_executable(executable, start).await,
            _ => bcode_client::BcodeClient::for_installed_bcode(start).await,
        }
        .map_err(|error| HostError::failed(error.to_string()))?;
        let client = connected.client().clone();
        *installed = Some(connected);
        drop(installed);
        Ok(client)
    }

    /// Map a failed call, forgetting an installed connection whose daemon is gone or was
    /// replaced so the next call locates and verifies Bcode again.
    fn failure(&self, error: &bcode_client::ClientError) -> HostError {
        let gone = error.is_daemon_unavailable()
            || matches!(error, bcode_client::ClientError::IncompatibleDaemon { .. });
        if gone
            && matches!(self.access, BcodeAccess::Installed { .. })
            && let Ok(mut installed) = self.installed.try_lock()
        {
            *installed = None;
        }
        client_error(error)
    }

    /// The Bcode executable that opens sessions.
    fn program(&self) -> String {
        let program = match &self.access {
            BcodeAccess::Running { program, .. } => Some(program.clone()),
            BcodeAccess::Installed { executable } => self
                .installed
                .try_lock()
                .ok()
                .and_then(|installed| {
                    installed
                        .as_ref()
                        .map(|installed| installed.executable().to_path_buf())
                })
                .or_else(|| executable.clone())
                .or_else(bcode_client::installed_bcode_executable),
        };
        program.map_or_else(
            || "bcode".to_owned(),
            |program| program.to_string_lossy().into_owned(),
        )
    }
}

/// Host of the standalone app: a Bcode daemon for sessions and plugin services, the platform
/// clipboard and opener, and the app's own runtime for tasks and redraws.
pub struct StandaloneHost {
    bcode: Arc<BcodeConnection>,
    runtime: tokio::runtime::Handle,
    theme: Mutex<(HostTheme, u64)>,
    redraw: Arc<OnceLock<Redraw>>,
    /// Session requests for the tool connection, once it was asked for.
    tool_sessions: Mutex<Option<mpsc::UnboundedSender<ToolSessionRequest>>>,
}

impl std::fmt::Debug for StandaloneHost {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StandaloneHost")
            .field("bcode", &self.bcode.access)
            .finish_non_exhaustive()
    }
}

impl StandaloneHost {
    /// Host reaching Bcode through `access` on the current Tokio runtime, presenting `theme`.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    #[must_use]
    pub fn new(access: BcodeAccess, theme: HostTheme) -> Self {
        Self {
            bcode: Arc::new(BcodeConnection {
                access,
                installed: tokio::sync::Mutex::new(None),
            }),
            runtime: tokio::runtime::Handle::current(),
            theme: Mutex::new((theme, 0)),
            redraw: Arc::default(),
            tool_sessions: Mutex::new(None),
        }
    }

    /// Send `request` to the tool connection.
    fn tool_session_request(&self, request: ToolSessionRequest) -> Result<(), HostError> {
        self.tool_sessions
            .lock()
            .ok()
            .and_then(|sender| sender.clone())
            .ok_or_else(|| HostError::failed("the app's tools are not being served"))?
            .send(request)
            .map_err(|_| HostError::failed("the app's tool connection closed"))
    }

    /// Present `theme` from now on and request a redraw.
    ///
    /// # Panics
    ///
    /// Panics when the theme lock is poisoned.
    pub fn set_theme(&self, theme: HostTheme) {
        {
            let mut current = self.theme.lock().expect("theme lock");
            current.0 = theme;
            current.1 = current.1.wrapping_add(1);
        }
        self.request_redraw();
    }
}

/// How long one model listing may take before it is reported as not answering.
const MODEL_LIST_TIMEOUT: Duration = Duration::from_secs(5);

/// Input and output prices per million tokens, formatted with their currency.
fn price_of(pricing: Option<&bcode_model::ModelPricingInfo>) -> Option<(String, String)> {
    let pricing = pricing?;
    let format = |price: Option<bcode_model::ModelTokenPrice>| {
        price.map(|price| {
            let cents = price.micros.div_ceil(10_000);
            let amount = format!("{}.{:02}", cents / 100, cents % 100);
            if pricing.currency == "USD" {
                format!("${amount}")
            } else {
                format!("{amount} {}", pricing.currency)
            }
        })
    };
    Some((format(pricing.input)?, format(pricing.output)?))
}

fn model_option_of_info(
    model: &bcode_model::ModelInfo,
    provider: &str,
    provider_name: &str,
) -> ModelOption {
    ModelOption {
        account_reference: None,
        provider: Some(provider.to_owned()),
        provider_name: Some(provider_name.to_owned()),
        model_id: model.model_id.clone(),
        display_name: model.display_name.clone(),
        context_window: model.context_window,
        price: price_of(model.pricing.as_ref()),
        effort_values: model
            .reasoning
            .as_ref()
            .map_or_default(|reasoning| reasoning.effort_values.clone()),
        default_effort: model
            .reasoning
            .as_ref()
            .and_then(|reasoning| reasoning.default_effort.clone()),
    }
}

fn model_option_of_status(status: &bcode_model::SessionModelStatus) -> ModelOption {
    // What runs: the effective model (a requested id Bcode does not offer falls back).
    let model_id = status
        .effective_model_id
        .clone()
        .or_else(|| status.requested_model_id.clone())
        .or_else(|| status.model_id.clone())
        .unwrap_or_default();
    ModelOption {
        account_reference: status.account_reference.clone(),
        provider: status.provider_plugin_id.clone(),
        provider_name: None,
        display_name: status
            .display_name
            .clone()
            .unwrap_or_else(|| model_id.clone()),
        model_id,
        context_window: status.context_window,
        price: price_of(status.pricing.as_ref()),
        effort_values: status
            .reasoning
            .as_ref()
            .map_or_default(|reasoning| reasoning.effort_values.clone()),
        default_effort: status
            .reasoning
            .as_ref()
            .and_then(|reasoning| reasoning.default_effort.clone()),
    }
}

fn parse_session(session_id: &str) -> Result<SessionId, HostError> {
    session_id
        .parse::<SessionId>()
        .map_err(|error| HostError::failed(error.to_string()))
}

fn client_error(error: &bcode_client::ClientError) -> HostError {
    if matches!(
        error,
        bcode_client::ClientError::DaemonStart(_)
            | bcode_client::ClientError::DaemonStartupTimeout { .. }
    ) {
        // Starting Bcode was attempted and failed; why (a stuck daemon holding the startup
        // lock, a crash on start) is what the user needs, not that it is not running.
        HostError::failed(format!("Bcode could not be started: {error}"))
    } else if error.is_daemon_unavailable() {
        HostError::failed("Bcode is not running; start bcode and try again")
    } else if let bcode_client::ClientError::Server { code, message } = error {
        HostError {
            code: code.clone(),
            message: message.clone(),
        }
    } else {
        HostError::failed(error.to_string())
    }
}

impl ReviewHost for StandaloneHost {
    fn theme(&self) -> HostTheme {
        self.theme.lock().expect("theme lock").0.clone()
    }

    fn theme_generation(&self) -> u64 {
        self.theme.lock().expect("theme lock").1
    }

    fn create_session(
        &self,
        title: String,
        working_directory: PathBuf,
        origin: bcode_session_models::SessionOrigin,
    ) -> HostFuture<String> {
        let bcode = Arc::clone(&self.bcode);
        Box::pin(async move {
            bcode
                .client()
                .await?
                .create_session_with_origin(Some(title), working_directory, Some(origin))
                .await
                .map(|session| session.id.to_string())
                .map_err(|error| bcode.failure(&error))
        })
    }

    fn create_child_session(
        &self,
        parent: String,
        title: String,
        working_directory: PathBuf,
    ) -> HostFuture<String> {
        let bcode = Arc::clone(&self.bcode);
        Box::pin(async move {
            let parent_id = parse_session(&parent)?;
            let request = bcode_session_models::SessionChildCreateRequest {
                child_id: SessionId::new(),
                parent_id,
                name: Some(title),
                working_directory,
            };
            bcode
                .client()
                .await?
                .create_child_session(request)
                .await
                .map(|session| session.id.to_string())
                .map_err(|error| bcode.failure(&error))
        })
    }

    fn send_message(&self, session_id: String, text: String) -> HostFuture<()> {
        let bcode = Arc::clone(&self.bcode);
        Box::pin(async move {
            let id = session_id
                .parse::<SessionId>()
                .map_err(|error| HostError::failed(error.to_string()))?;
            bcode
                .client()
                .await?
                .send_user_message(id, text, bcode_session_models::PromptPlacement::FollowUp)
                .await
                .map(|_| ())
                .map_err(|error| bcode.failure(&error))
        })
    }

    fn submit_turn(&self, session_id: String, request: TurnRequest) -> HostFuture<()> {
        let bcode = Arc::clone(&self.bcode);
        Box::pin(async move {
            let id = parse_session(&session_id)?;
            let (text, admission) = request.into_admission();
            bcode
                .client()
                .await?
                .submit_turn(id, text, admission)
                .await
                .map(drop)
                .map_err(|error| bcode.failure(&error))
        })
    }

    fn list_app_sessions(
        &self,
        working_directory: PathBuf,
        cursor: Option<String>,
        limit: usize,
    ) -> HostFuture<AppSessionPage> {
        let bcode = Arc::clone(&self.bcode);
        Box::pin(async move {
            let cursor = cursor
                .map(|cursor| serde_json::from_str(&cursor))
                .transpose()
                .map_err(|error| HostError::failed(format!("invalid session cursor: {error}")))?;
            let query = bcode_session_models::SessionCatalogQuery {
                text: None,
                origin: Some(bcode_session_models::SessionOriginFilter {
                    app_id: Some(REVIEW_SESSION_APP_ID.to_owned()),
                    context: std::collections::BTreeMap::new(),
                }),
            };
            let page = bcode
                .client()
                .await?
                .list_sessions_page_with_scope(
                    bcode_session_models::SessionDiscoveryScope::WorkingDirectory(
                        working_directory,
                    ),
                    query,
                    cursor,
                    limit.clamp(1, MAX_APP_SESSION_PAGE),
                )
                .await
                .map_err(|error| bcode.failure(&error))?;
            Ok(AppSessionPage {
                sessions: page.sessions.iter().map(AppSession::from_summary).collect(),
                next_cursor: page
                    .next_cursor
                    .and_then(|cursor| serde_json::to_string(&cursor).ok()),
                degraded: !matches!(
                    page.catalog_status,
                    bcode_session_models::SessionCatalogStatus::Loaded
                ),
            })
        })
    }

    fn session_summaries(&self, session_ids: Vec<String>) -> HostFuture<Vec<Option<AppSession>>> {
        let bcode = Arc::clone(&self.bcode);
        Box::pin(async move {
            let client = bcode.client().await?;
            let mut summaries = Vec::with_capacity(session_ids.len());
            for session_id in session_ids {
                let Ok(id) = session_id.parse::<SessionId>() else {
                    summaries.push(None);
                    continue;
                };
                match client.session_summary(id).await {
                    Ok(summary) => summaries.push(Some(AppSession::from_summary(&summary))),
                    Err(error) if error.is_daemon_unavailable() => {
                        return Err(bcode.failure(&error));
                    }
                    // Any other failure: Bcode does not have the session (any more).
                    Err(_) => summaries.push(None),
                }
            }
            Ok(summaries)
        })
    }

    fn rename_session(&self, session_id: String, name: String) -> HostFuture<()> {
        let bcode = Arc::clone(&self.bcode);
        Box::pin(async move {
            let id = parse_session(&session_id)?;
            bcode
                .client()
                .await?
                .rename_session(id, Some(name))
                .await
                .map(drop)
                .map_err(|error| bcode.failure(&error))
        })
    }

    fn delete_session(&self, session_id: String) -> HostFuture<()> {
        let bcode = Arc::clone(&self.bcode);
        Box::pin(async move {
            let id = parse_session(&session_id)?;
            bcode
                .client()
                .await?
                .delete_session(id)
                .await
                .map(drop)
                .map_err(|error| bcode.failure(&error))
        })
    }

    fn model_catalog(&self) -> HostFuture<ModelCatalog> {
        let bcode = Arc::clone(&self.bcode);
        Box::pin(async move {
            let client = bcode.client().await?;
            let default =
                match tokio::time::timeout(MODEL_LIST_TIMEOUT, client.default_model_status()).await
                {
                    Ok(Ok(status)) => Some(Ok(model_option_of_status(&status))),
                    Ok(Err(error)) => Some(Err(bcode.failure(&error).message)),
                    Err(_) => Some(Err("Bcode did not answer in time".to_owned())),
                };
            let services = client
                .plugin_services()
                .await
                .map_err(|error| bcode.failure(&error))?;
            let mut providers: Vec<(String, String)> = Vec::new();
            for service in services {
                if service.interface_id != bcode_model::contract::INTERFACE_ID_STR
                    || providers.iter().any(|(id, _)| *id == service.plugin_id)
                {
                    continue;
                }
                let name = service
                    .name
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or_else(|| service.plugin_id.clone());
                providers.push((service.plugin_id, name));
            }
            let mut listed = Vec::new();
            for (provider, name) in providers {
                let models = match tokio::time::timeout(
                    MODEL_LIST_TIMEOUT,
                    client.session_model_list(Some(provider.clone())),
                )
                .await
                {
                    Ok(Ok(list)) => Ok(list
                        .models
                        .iter()
                        .filter(|model| model.visibility == bcode_model::ModelVisibility::Visible)
                        .map(|model| model_option_of_info(model, &provider, &name))
                        .collect()),
                    Ok(Err(error)) => Err(bcode.failure(&error).message),
                    Err(_) => Err("the provider did not answer in time".to_owned()),
                };
                listed.push(ProviderModels {
                    provider,
                    name,
                    models,
                });
            }
            match tokio::time::timeout(MODEL_LIST_TIMEOUT, client.provider_account_models()).await {
                Ok(Ok(accounts)) => {
                    for account in accounts {
                        let provider = account.provider_plugin_id;
                        let name = account.display_name;
                        let models = account
                            .models
                            .models
                            .iter()
                            .filter(|model| {
                                model.visibility == bcode_model::ModelVisibility::Visible
                            })
                            .map(|info| {
                                let mut option = model_option_of_info(info, &provider, &name);
                                option.account_reference = Some(account.account_reference.clone());
                                option
                            })
                            .collect();
                        listed.push(ProviderModels {
                            provider,
                            name,
                            models: Ok(models),
                        });
                    }
                }
                failure => listed.push(ProviderModels {
                    provider: String::new(),
                    name: "Provider accounts".into(),
                    models: Err(match failure {
                        Ok(Err(error)) => bcode.failure(&error).message,
                        _ => "account discovery timed out".into(),
                    }),
                }),
            }
            Ok(ModelCatalog {
                default,
                providers: listed,
            })
        })
    }

    fn session_model(&self, session_id: String) -> HostFuture<SessionModel> {
        let bcode = Arc::clone(&self.bcode);
        Box::pin(async move {
            let id = parse_session(&session_id)?;
            let status = bcode
                .client()
                .await?
                .session_model_status(id)
                .await
                .map_err(|error| bcode.failure(&error))?;
            Ok(SessionModel {
                model: model_option_of_status(&status),
                effort: status.reasoning_effort,
                requested: status.requested_model_id,
            })
        })
    }

    fn set_session_model(
        &self,
        session_id: String,
        provider: Option<String>,
        model_id: String,
        account_reference: Option<String>,
    ) -> HostFuture<()> {
        let bcode = Arc::clone(&self.bcode);
        Box::pin(async move {
            let id = parse_session(&session_id)?;
            let client = bcode.client().await?;
            match account_reference {
                Some(account) => {
                    client
                        .set_session_model_with_account(id, provider, model_id, account)
                        .await
                }
                None => client.set_session_model(id, provider, model_id).await,
            }
            .map_err(|error| bcode.failure(&error))
        })
    }

    fn set_session_reasoning(&self, session_id: String, effort: Option<String>) -> HostFuture<()> {
        let bcode = Arc::clone(&self.bcode);
        Box::pin(async move {
            let id = parse_session(&session_id)?;
            bcode
                .client()
                .await?
                .set_session_reasoning(id, effort, None)
                .await
                .map_err(|error| bcode.failure(&error))
        })
    }

    fn session_permission_mode(
        &self,
        session_id: String,
    ) -> HostFuture<bcode_session_models::TurnPermissionMode> {
        let bcode = Arc::clone(&self.bcode);
        Box::pin(async move {
            let id = parse_session(&session_id)?;
            bcode
                .client()
                .await?
                .session_permission_mode(id)
                .await
                .map_err(|error| bcode.failure(&error))
        })
    }

    fn set_session_permission_mode(
        &self,
        session_id: String,
        mode: bcode_session_models::TurnPermissionMode,
    ) -> HostFuture<bcode_session_models::TurnPermissionMode> {
        let bcode = Arc::clone(&self.bcode);
        Box::pin(async move {
            let id = parse_session(&session_id)?;
            bcode
                .client()
                .await?
                .set_session_permission_mode(id, mode)
                .await
                .map_err(|error| bcode.failure(&error))
        })
    }

    fn pending_permissions(&self) -> HostFuture<Vec<PendingPermission>> {
        let bcode = Arc::clone(&self.bcode);
        Box::pin(async move {
            let permissions = bcode
                .client()
                .await?
                .list_permissions()
                .await
                .map_err(|error| bcode.failure(&error))?;
            Ok(permissions
                .into_iter()
                .map(|permission| PendingPermission {
                    session_id: permission.session_id.to_string(),
                    permission_id: permission.permission_id,
                    tool: permission.tool_name,
                })
                .collect())
        })
    }

    fn serve_client_tools(
        &self,
        tools: Vec<bcode_tool_models::client_tool::ClientToolDescriptor>,
        profiles: Vec<bcode_agent_profile::client_profile::ClientAgentProfile>,
    ) -> Result<ClientToolLink, HostError> {
        let (call_sender, calls) = mpsc::channel(TOOL_CALL_BUFFER);
        let (sessions, session_receiver) = mpsc::unbounded_channel();
        let state = Arc::new(Mutex::new(ToolLinkState::Connecting));
        let provider = ToolProvider {
            bcode: Arc::clone(&self.bcode),
            tools,
            profiles,
            calls: call_sender,
            sessions: session_receiver,
            state: Arc::clone(&state),
            redraw: Arc::clone(&self.redraw),
        };
        if let Ok(mut current) = self.tool_sessions.lock() {
            *current = Some(sessions);
        }
        drop(self.runtime.spawn(provider.run()));
        Ok(ClientToolLink { calls, state })
    }

    fn create_tool_session(
        &self,
        title: String,
        working_directory: PathBuf,
        origin: bcode_session_models::SessionOrigin,
    ) -> HostFuture<String> {
        let (reply, answer) = tokio::sync::oneshot::channel();
        let sent = self.tool_session_request(ToolSessionRequest::Create {
            title,
            working_directory,
            origin,
            reply,
        });
        Box::pin(async move {
            sent?;
            answer
                .await
                .map_err(|_| HostError::failed("the app's tool connection closed"))?
        })
    }

    fn claim_tool_session(&self, session_id: String) -> HostFuture<()> {
        let session = parse_session(&session_id);
        let (reply, answer) = tokio::sync::oneshot::channel();
        let sent = session.and_then(|session| {
            self.tool_session_request(ToolSessionRequest::Claim { session, reply })
        });
        Box::pin(async move {
            sent?;
            answer
                .await
                .map_err(|_| HostError::failed("the app's tool connection closed"))?
        })
    }

    fn release_tool_session(&self, session_id: String) -> HostFuture<()> {
        let sent = parse_session(&session_id)
            .and_then(|session| self.tool_session_request(ToolSessionRequest::Release { session }));
        Box::pin(async move { sent })
    }

    fn session_idle(&self, session_id: String) -> HostFuture<Option<bool>> {
        let bcode = Arc::clone(&self.bcode);
        Box::pin(async move {
            use bcode_session_models::{
                SessionActivityCoverage, SessionActivityQuery, SessionActivityScope,
                SessionActivityState,
            };
            let id = parse_session(&session_id)?;
            let page = bcode
                .client()
                .await?
                .session_activity(
                    id,
                    SessionActivityQuery {
                        scope: SessionActivityScope::Own,
                        after: None,
                        limit: 1,
                    },
                )
                .await
                .map_err(|error| bcode.failure(&error))?;
            let states = &page.own.states;
            let busy = states.iter().any(|state| {
                matches!(
                    state,
                    SessionActivityState::Running
                        | SessionActivityState::Queued
                        | SessionActivityState::PermissionWait
                        | SessionActivityState::InputWait
                )
            });
            Ok(if busy {
                Some(false)
            } else if page.coverage == SessionActivityCoverage::Complete
                && states.contains(&SessionActivityState::Idle)
            {
                Some(true)
            } else {
                None
            })
        })
    }

    fn count_turns(&self, session_id: String) -> HostFuture<TurnCount> {
        let bcode = Arc::clone(&self.bcode);
        Box::pin(async move {
            let id = parse_session(&session_id)?;
            let page = bcode
                .client()
                .await?
                .session_history_page(
                    id,
                    bcode_session_models::SessionHistoryQuery {
                        cursor: None,
                        limit: TURN_COUNT_EVENTS,
                        direction: bcode_session_models::SessionHistoryDirection::Backward,
                    },
                )
                .await
                .map_err(|error| bcode.failure(&error))?;
            Ok(TurnCount {
                turns: user_turns(&page.events),
                more: page.has_more,
            })
        })
    }

    fn user_messages(
        &self,
        session_id: String,
        older: Option<bcode_session_models::SessionHistoryCursor>,
    ) -> HostFuture<UserMessagePage> {
        let bcode = Arc::clone(&self.bcode);
        Box::pin(async move {
            let id = parse_session(&session_id)?;
            let page = bcode
                .client()
                .await?
                .session_history_page(
                    id,
                    bcode_session_models::SessionHistoryQuery {
                        cursor: older,
                        limit: TURN_COUNT_EVENTS,
                        direction: bcode_session_models::SessionHistoryDirection::Backward,
                    },
                )
                .await
                .map_err(|error| bcode.failure(&error))?;
            Ok(UserMessagePage {
                texts: user_texts(&page.events),
                older: page.next_cursor.filter(|_| page.has_more),
            })
        })
    }

    fn resolve_permission(
        &self,
        permission_id: String,
        approved: bool,
        remember: bool,
        remember_scope: Option<bcode_session_models::PermissionRememberScope>,
    ) -> HostFuture<()> {
        let bcode = Arc::clone(&self.bcode);
        Box::pin(async move {
            let resolved = bcode
                .client()
                .await?
                .resolve_permission_choice(permission_id, approved, remember, remember_scope)
                .await
                .map_err(|error| bcode.failure(&error))?;
            if resolved {
                Ok(())
            } else {
                Err(HostError::failed(
                    "the permission request is no longer pending",
                ))
            }
        })
    }

    fn cancel_turn(&self, session_id: String) -> HostFuture<()> {
        let bcode = Arc::clone(&self.bcode);
        Box::pin(async move {
            let id = session_id
                .parse::<SessionId>()
                .map_err(|error| HostError::failed(error.to_string()))?;
            bcode
                .client()
                .await?
                .cancel_session_turn(id)
                .await
                .map(drop)
                .map_err(|error| bcode.failure(&error))
        })
    }

    fn follow_session(
        &self,
        session_id: SessionId,
        projection: ProjectionWindowRequest,
        reasoning_policy: ReasoningPresentationPolicy,
    ) -> Result<SessionFollow, HostError> {
        let (mut sender, updates) = mpsc::channel(FOLLOW_BUFFER);
        let follow = SessionViewFollow {
            session_id,
            projection,
            reasoning_policy,
            client_name: "bcode-review-session-view".to_owned(),
            interaction_kind: None,
        };
        let bcode = Arc::clone(&self.bcode);
        let redraw = Arc::clone(&self.redraw);
        drop(self.runtime.spawn(async move {
            // Without Bcode the follower ends at once, which the view reports as a closed
            // follow, like a daemon that goes away while following.
            let Ok(client) = bcode.client().await else {
                return;
            };
            let mut sink = RedrawingSink {
                sender: &mut sender,
                redraw,
            };
            Box::pin(follow_session_view(client, follow, &mut sink)).await;
        }));
        Ok(SessionFollow { updates })
    }

    fn open_session_command(&self, session_id: &str) -> Option<ExternalCommand> {
        Some(ExternalCommand {
            program: self.bcode.program(),
            args: vec!["tui".to_owned(), session_id.to_owned()],
        })
    }

    fn plugins_serving(&self, interface_id: String) -> HostFuture<Vec<String>> {
        let bcode = Arc::clone(&self.bcode);
        Box::pin(async move {
            let services = bcode
                .client()
                .await?
                .plugin_services()
                .await
                .map_err(|error| bcode.failure(&error))?;
            Ok(services
                .into_iter()
                .filter(|service| service.interface_id == interface_id)
                .map(|service| service.plugin_id)
                .collect())
        })
    }

    fn invoke_plugin(
        &self,
        plugin_id: String,
        interface_id: String,
        operation: String,
        payload: Vec<u8>,
    ) -> HostFuture<Vec<u8>> {
        let bcode = Arc::clone(&self.bcode);
        Box::pin(async move {
            let response = bcode
                .client()
                .await?
                .invoke_plugin_service(plugin_id, interface_id, operation, payload)
                .await
                .map_err(|error| bcode.failure(&error))?;
            match response.error {
                Some(error) => Err(HostError {
                    code: error.code,
                    message: error.message,
                }),
                None => Ok(response.payload),
            }
        })
    }

    fn copy_to_clipboard(&self, text: &str) -> Result<(), HostError> {
        copy_to_clipboard(text).map_err(HostError::failed)
    }

    fn open_external(&self, url: &str) -> Result<(), HostError> {
        bcode_desktop_open::open_web_url(url).map_err(|error| HostError::failed(error.to_string()))
    }

    fn open_file(&self, path: &std::path::Path) -> Result<(), HostError> {
        bcode_desktop_open::open_file(path).map_err(|error| HostError::failed(error.to_string()))
    }

    fn spawn(&self, task: HostTask) {
        let redraw = Arc::clone(&self.redraw);
        drop(self.runtime.spawn(async move {
            task.await;
            if let Some(redraw) = redraw.get() {
                redraw();
            }
        }));
    }

    fn spawn_blocking(&self, task: BlockingTask) {
        let redraw = Arc::clone(&self.redraw);
        drop(self.runtime.spawn_blocking(move || {
            task();
            if let Some(redraw) = redraw.get() {
                redraw();
            }
        }));
    }

    fn request_redraw(&self) {
        if let Some(redraw) = self.redraw.get() {
            redraw();
        }
    }

    fn request_redraw_after(&self, delay: Duration) {
        let redraw = Arc::clone(&self.redraw);
        drop(self.runtime.spawn(async move {
            tokio::time::sleep(delay).await;
            if let Some(redraw) = redraw.get() {
                redraw();
            }
        }));
    }

    /// Only the first call takes effect.
    fn connect_redraw(&self, redraw: Redraw) {
        let _ = self.redraw.set(redraw);
    }
}

/// Calls of the app's tools buffered before the provider waits for the UI.
const TOOL_CALL_BUFFER: usize = 32;
/// Sessions the tool connection claims again after a reconnect at most (the newest).
const MAX_RECLAIMED: usize = 32;
/// Pause before connecting the tool provider again.
const TOOL_RECONNECT_DELAY: Duration = Duration::from_secs(2);

/// The task that keeps the app's tools registered and forwards their calls to the UI.
struct ToolProvider {
    bcode: Arc<BcodeConnection>,
    tools: Vec<bcode_tool_models::client_tool::ClientToolDescriptor>,
    profiles: Vec<bcode_agent_profile::client_profile::ClientAgentProfile>,
    calls: mpsc::Sender<ClientToolCall>,
    sessions: mpsc::UnboundedReceiver<ToolSessionRequest>,
    state: Arc<Mutex<ToolLinkState>>,
    redraw: Arc<OnceLock<Redraw>>,
}

impl ToolProvider {
    fn set_state(&self, state: ToolLinkState) {
        if let Ok(mut current) = self.state.lock() {
            *current = state;
        }
        if let Some(redraw) = self.redraw.get() {
            redraw();
        }
    }

    /// Connect, register, serve until the connection closes, and connect again, until the
    /// app drops its link.
    async fn run(mut self) {
        let mut claimed: Vec<SessionId> = Vec::new();
        loop {
            match self.serve(&mut claimed).await {
                Ok(()) => return,
                Err(error) => self.set_state(ToolLinkState::Failed(error)),
            }
            if self.calls.is_closed() {
                return;
            }
            tokio::time::sleep(TOOL_RECONNECT_DELAY).await;
        }
    }

    /// One connection; `Ok` when the app dropped its link.
    async fn serve(&mut self, claimed: &mut Vec<SessionId>) -> Result<(), String> {
        use bcode_client::client_tools::ClientToolRequest;
        use bcode_tool_models::client_tool::ClientToolOutcome;
        let client = self.bcode.client().await.map_err(|error| error.message)?;
        let mut provider = client
            .client_tool_provider(REVIEW_SESSION_APP_ID, self.tools.clone())
            .await
            .map_err(|error| client_error(&error).message)?;
        provider
            .register_agent_profiles(self.profiles.clone())
            .await
            .map_err(|error| client_error(&error).message)?;
        let (handle, mut requests) = provider.into_concurrent();
        for session in claimed.iter() {
            let _ = handle.claim_session(*session).await;
        }
        self.set_state(ToolLinkState::Ready);
        loop {
            tokio::select! {
                request = requests.recv() => {
                    let Some(request) = request else {
                        return Err("Bcode closed the tool connection".to_owned());
                    };
                    let ClientToolRequest::Invoke(invocation) = request else {
                        continue;
                    };
                    let (reply, answer) = tokio::sync::oneshot::channel();
                    let call = ClientToolCall {
                        session_id: invocation.session_id.clone(),
                        tool: invocation.tool_name.clone(),
                        arguments: invocation.arguments_json.clone(),
                        reply,
                    };
                    if self.calls.send(call).await.is_err() {
                        return Ok(());
                    }
                    if let Some(redraw) = self.redraw.get() {
                        redraw();
                    }
                    let handle = handle.clone();
                    let invocation_id = invocation.invocation_id;
                    tokio::spawn(async move {
                        let outcome = match answer.await {
                            Ok(ClientToolReply::Completed(content)) => {
                                ClientToolOutcome::Completed { content }
                            }
                            Ok(ClientToolReply::Failed { code, message }) => {
                                ClientToolOutcome::Failed { code, message }
                            }
                            Err(_) => ClientToolOutcome::Failed {
                                code: "client_tool_unavailable".to_owned(),
                                message: "the review app closed".to_owned(),
                            },
                        };
                        let _ = handle.respond(invocation_id, outcome).await;
                    });
                }
                request = self.sessions.recv() => {
                    let Some(request) = request else {
                        return Ok(());
                    };
                    Self::session_request(&handle, claimed, request).await;
                }
            }
        }
    }
}

impl ToolProvider {
    /// Create, claim or release a session on the connection, keeping `claimed` (claimed again
    /// after a reconnect) in step.
    async fn session_request(
        handle: &bcode_client::client_tools::ClientToolHandle,
        claimed: &mut Vec<SessionId>,
        request: ToolSessionRequest,
    ) {
        match request {
            ToolSessionRequest::Create {
                title,
                working_directory,
                origin,
                reply,
            } => {
                let result = match handle
                    .create_session(Some(title), working_directory, Some(origin))
                    .await
                {
                    Ok(session) => {
                        // Bcode claims a session created with the provider's origin; claiming
                        // again makes sure, before the first turn is submitted.
                        let claim = handle.claim_session(session.id).await;
                        remember_claim(claimed, session.id);
                        claim
                            .map(|()| session.id.to_string())
                            .map_err(|error| client_error(&error))
                    }
                    Err(error) => Err(client_error(&error)),
                };
                let _ = reply.send(result);
            }
            ToolSessionRequest::Claim { session, reply } => {
                let result = handle
                    .claim_session(session)
                    .await
                    .map_err(|error| client_error(&error));
                if result.is_ok() {
                    remember_claim(claimed, session);
                }
                let _ = reply.send(result);
            }
            ToolSessionRequest::Release { session } => {
                claimed.retain(|known| *known != session);
                let _ = handle.release_session(session).await;
            }
        }
    }
}

/// Remember `session` as claimed (newest last), keeping at most [`MAX_RECLAIMED`].
fn remember_claim(claimed: &mut Vec<SessionId>, session: SessionId) {
    claimed.retain(|known| *known != session);
    claimed.push(session);
    if claimed.len() > MAX_RECLAIMED {
        claimed.drain(..claimed.len() - MAX_RECLAIMED);
    }
}

/// Forwards follow updates to the UI and requests a frame for each.
struct RedrawingSink<'a> {
    sender: &'a mut mpsc::Sender<SessionViewFollowUpdate>,
    redraw: Arc<OnceLock<Redraw>>,
}

impl bcode_session_view::follow::SessionViewSink for RedrawingSink<'_> {
    async fn deliver(&mut self, update: SessionViewFollowUpdate) -> bool {
        if self.sender.send(update).await.is_err() {
            return false;
        }
        if let Some(redraw) = self.redraw.get() {
            redraw();
        }
        true
    }

    fn is_closed(&self) -> bool {
        self.sender.is_closed()
    }
}

/// Copy `text` with the platform clipboard command.
fn copy_to_clipboard(text: &str) -> Result<(), String> {
    use std::io::Write as _;
    let candidates: &[&[&str]] = if cfg!(target_os = "macos") {
        &[&["pbcopy"]]
    } else if cfg!(windows) {
        &[&["clip"]]
    } else {
        &[
            &["wl-copy"],
            &["xclip", "-selection", "clipboard"],
            &["xsel", "--clipboard", "--input"],
        ]
    };
    for candidate in candidates {
        let Ok(mut child) = std::process::Command::new(candidate[0])
            .args(&candidate[1..])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        else {
            continue;
        };
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(text.as_bytes())
                .map_err(|error| error.to_string())?;
        }
        return child
            .wait()
            .map_err(|error| error.to_string())
            .and_then(|status| {
                if status.success() {
                    Ok(())
                } else {
                    Err(format!("{} failed", candidate[0]))
                }
            });
    }
    Err("no clipboard command found (pbcopy, wl-copy, xclip or xsel)".into())
}

/// The user turns among `events`: each activated submission (how a user message enters a
/// session's history), or a user message recorded directly by older sessions.
fn user_turns(events: &[bcode_session_models::SessionEvent]) -> usize {
    events
        .iter()
        .filter(|event| {
            matches!(
                event.kind,
                bcode_session_models::SessionEventKind::SubmissionActivated { .. }
                    | bcode_session_models::SessionEventKind::UserMessage { .. }
            )
        })
        .count()
}

/// The texts of the user messages among `events`, newest first.
fn user_texts(events: &[bcode_session_models::SessionEvent]) -> Vec<String> {
    let mut texts: Vec<(u64, String)> = events
        .iter()
        .filter_map(|event| match &event.kind {
            bcode_session_models::SessionEventKind::SubmissionActivated { text, .. }
            | bcode_session_models::SessionEventKind::UserMessage { text, .. } => {
                Some((event.sequence, text.clone()))
            }
            _ => None,
        })
        .collect();
    texts.sort_by_key(|(sequence, _)| std::cmp::Reverse(*sequence));
    texts.into_iter().map(|(_, text)| text).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_apps_own_messages_name_an_origin() {
        let origin = |correlation_id: Option<&str>| {
            let request = TurnRequest {
                text: "write your area".to_owned(),
                correlation_id: correlation_id.map(str::to_owned),
                ..TurnRequest::default()
            };
            let (text, admission) = request.into_admission();
            assert_eq!(text, "write your area");
            assert_eq!(admission.validate(), Ok(()));
            admission
                .origin
                .map(|origin| (origin.producer, origin.correlation_id))
        };
        assert_eq!(origin(None), None);
        assert_eq!(
            origin(Some("child")),
            Some((REVIEW_SESSION_APP_ID.to_owned(), Some("child".to_owned())))
        );
    }

    #[test]
    fn turns_count_activated_submissions_and_older_user_messages() {
        let session_id = SessionId::new();
        let client_id = bcode_session_models::ClientId::new();
        let event = |sequence, kind| bcode_session_models::SessionEvent {
            schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence,
            timestamp_ms: 1,
            session_id,
            provenance: None,
            kind,
        };
        let submission = |id: &str| bcode_session_models::PromptSubmission {
            id: bcode_session_models::SubmissionId(id.to_owned()),
            client_id,
            text: "question".to_owned(),
            admission: bcode_session_models::TurnAdmissionMetadata::default(),
            requested_placement: bcode_session_models::SubmissionPlacement::FollowUp,
            target: bcode_session_models::SubmissionTarget::OwnTurn {
                turn_id: bcode_session_models::TurnId(format!("turn-{id}")),
            },
            execution_descriptor: None,
            redirected_from: None,
            steering_refusal: None,
            work: None,
        };
        let activated = |id: &str| bcode_session_models::SessionEventKind::SubmissionActivated {
            submission_id: bcode_session_models::SubmissionId(id.to_owned()),
            turn_id: bcode_session_models::TurnId(format!("turn-{id}")),
            client_id,
            text: "question".to_owned(),
            admission: bcode_session_models::TurnAdmissionMetadata::default(),
        };
        let events = [
            event(
                1,
                bcode_session_models::SessionEventKind::UserMessage {
                    client_id,
                    text: "older".to_owned(),
                    admission: bcode_session_models::TurnAdmissionMetadata::default(),
                },
            ),
            event(
                2,
                bcode_session_models::SessionEventKind::SubmissionAccepted {
                    submission: submission("a"),
                },
            ),
            event(3, activated("a")),
            event(
                4,
                bcode_session_models::SessionEventKind::AssistantMessage {
                    text: "answer".to_owned(),
                },
            ),
            event(
                5,
                bcode_session_models::SessionEventKind::SubmissionAccepted {
                    submission: submission("b"),
                },
            ),
            event(6, activated("b")),
        ];
        assert_eq!(user_turns(&events), 3);
    }

    #[test]
    fn origins_record_the_review_and_layer_or_neither() {
        let review =
            review_session_origin(ReviewSessionPurpose::Assistant, Some("rv-1"), Some(103));
        assert_eq!(
            review.context.get(ORIGIN_PURPOSE).map(String::as_str),
            Some("assistant")
        );
        assert_eq!(
            review.context.get(ORIGIN_WORKSPACE).map(String::as_str),
            Some("rv-1")
        );
        assert_eq!(
            review.context.get(ORIGIN_LAYER).map(String::as_str),
            Some("#103")
        );
        let home = review_session_origin(ReviewSessionPurpose::Assistant, None, None);
        assert!(!home.context.contains_key(ORIGIN_WORKSPACE));
        assert!(!home.context.contains_key(ORIGIN_LAYER));
        // An id beyond the origin bounds is left out rather than failing the session.
        let long = "x".repeat(1_000);
        let bounded = review_session_origin(ReviewSessionPurpose::Question, Some(&long), None);
        assert!(bounded.validate().is_ok());
        assert!(!bounded.context.contains_key(ORIGIN_WORKSPACE));
    }
}

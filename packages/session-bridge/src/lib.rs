#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Use real Bcode sessions from an application built outside the Bcode workspace.
//!
//! [`BridgeClient::spawn_installed`] starts `bcode session-bridge --stdio` from the user's
//! installed Bcode (`BCODE_BIN`, else the first `bcode` on `PATH`) and negotiates the bridge
//! protocol version. The bridge is part of the installed Bcode, so it always matches its daemon;
//! the application only needs a protocol version inside the bridge's window, not the same Bcode
//! build. Sessions created here are ordinary Bcode sessions: `bcode tui` lists, opens and
//! continues them.
//!
//! This crate does not depend on the Bcode runtime: it builds on the bridge's wire
//! [`models`], `serde_json`, thiserror and tokio. Requests are correlated by id, so one client can
//! be shared by many tasks; unsolicited events (observation snapshots, tool invocations) arrive on
//! [`BridgeEvents`].
//!
//! The bridge lives as long as its stdin: [`BridgeClient::close`] (or dropping every clone)
//! ends it, which drops the application's tool registrations. Turns already running keep
//! running.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub use bcode_session_bridge_models as models;
use bcode_session_bridge_models::{
    AgentInfo, AgentProfile, BridgeError, BridgeEvent, BridgeFrame, BridgeRequest, BridgeResponse,
    BridgeResult, ClientFrame, ContextBlock, EventPage, Hello, ModelChoice, ModelInfo, Origin,
    OriginFilter, PendingPermission, SessionPage, SessionSummary, SessionView, ToolDescriptor,
    ToolOutcome, Usage, VersionRange,
};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

/// Environment variable naming the Bcode executable to use instead of `bcode` on `PATH`.
pub const BCODE_BIN_ENV: &str = "BCODE_BIN";

/// Events buffered before the reader waits for the application.
const EVENT_BUFFER: usize = 256;

/// Failure of a bridge operation.
#[derive(Debug, thiserror::Error)]
pub enum BridgeClientError {
    /// No Bcode executable was found.
    #[error("Bcode is not installed: no `bcode` executable on PATH (set BCODE_BIN to choose one)")]
    NotInstalled,
    /// `BCODE_BIN` names something that is not an executable file.
    #[error("BCODE_BIN does not name an executable file: {}", .0.display())]
    InvalidOverride(PathBuf),
    /// The bridge process could not be started.
    #[error("could not start the Bcode session bridge: {0}")]
    Spawn(#[source] std::io::Error),
    /// The bridge closed its output, or the client was closed.
    #[error("the Bcode session bridge closed")]
    Closed,
    /// The bridge rejected the request; its code is stable.
    #[error(transparent)]
    Bridge(#[from] BridgeError),
    /// The bridge answered with a response of another kind, or one this version cannot decode.
    #[error("the Bcode session bridge sent an unexpected response")]
    UnexpectedResponse,
    /// A frame could not be encoded or written.
    #[error("could not write to the Bcode session bridge: {0}")]
    Write(#[source] std::io::Error),
}

impl BridgeClientError {
    /// The bridge's stable error code, when the bridge rejected the request.
    #[must_use]
    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Bridge(error) => Some(&error.code),
            _ => None,
        }
    }
}

type Writer = Box<dyn AsyncWrite + Send + Unpin>;
type Answer = Result<BridgeResult, BridgeClientError>;

/// Where answers go. Closing it and adding a request exclude each other, so no request is left
/// waiting for a reader that already ended.
#[derive(Clone, Default)]
struct Routes(Arc<Mutex<RouteTable>>);

#[derive(Default)]
struct RouteTable {
    waiting: BTreeMap<u64, oneshot::Sender<Answer>>,
    /// The reader ended: nothing will be answered any more.
    closed: bool,
}

impl Routes {
    fn lock(&self) -> std::sync::MutexGuard<'_, RouteTable> {
        self.0.lock().expect("bridge routes poisoned")
    }

    /// Wait for the answer to request `id`; `None` once the reader ended.
    fn add(&self, id: u64) -> Option<oneshot::Receiver<Answer>> {
        let (route, answer) = oneshot::channel();
        let mut table = self.lock();
        if table.closed {
            return None;
        }
        table.waiting.insert(id, route);
        drop(table);
        Some(answer)
    }

    fn remove(&self, id: u64) -> Option<oneshot::Sender<Answer>> {
        self.lock().waiting.remove(&id)
    }

    /// Fail every waiting request, and every later one, as closed.
    fn close(&self) {
        let mut table = self.lock();
        table.closed = true;
        table.waiting.clear();
    }
}

struct Shared {
    writer: tokio::sync::Mutex<Option<Writer>>,
    routes: Routes,
    next_id: AtomicU64,
    reader: tokio::task::JoinHandle<()>,
    child: tokio::sync::Mutex<Option<tokio::process::Child>>,
}

impl std::fmt::Debug for Shared {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Shared")
            .field("next_id", &self.next_id)
            .finish_non_exhaustive()
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

/// A recorded feedback item and how its triage started.
///
/// The item's `triage_dispatch` says where triage stands: `started` with an intake turn,
/// `queued` for a retry the daemon makes on its own, `blocked` until a person asks again, or
/// `skipped`. Bridges that predate durable triage leave it absent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedbackSubmission {
    /// The item, recorded whether or not triage started.
    pub item: models::bcode_feedback_models::FeedbackItem,
    /// The intake turn triaging it, when triage started.
    pub intake: Option<models::FeedbackIntake>,
    /// Why this attempt to start triage failed: `feedback_triage_queued` (it is retried) or
    /// `feedback_triage_blocked`.
    pub triage_error: Option<models::BridgeError>,
}

/// Unsolicited events from the bridge, in arrival order. Ends when the bridge closes.
///
/// Keep receiving, or drop this: once the buffer of unread events is full, the client reads
/// nothing more from the bridge, responses included, until there is room.
#[derive(Debug)]
pub struct BridgeEvents {
    receiver: mpsc::Receiver<BridgeEvent>,
}

impl BridgeEvents {
    /// The next event, or `None` once the bridge closed.
    pub async fn recv(&mut self) -> Option<BridgeEvent> {
        self.receiver.recv().await
    }
}

/// A connected, version-negotiated session bridge. Cloning shares the connection.
///
/// A request newer than the negotiated version (see [`BridgeRequest::min_version`]) is rejected
/// with `unsupported_request`, or with `invalid_request` when the installed Bcode is too old to
/// know it. Compare the version in [`Self::hello`] to tell that from a malformed request.
#[derive(Debug, Clone)]
pub struct BridgeClient {
    shared: Arc<Shared>,
    hello: Hello,
}

/// The installed Bcode executable: `BCODE_BIN` when set, else the first `bcode` on `PATH`.
///
/// The path is absolute (a relative one counts from the current directory), so starting it runs
/// the file found here: not another `bcode` on `PATH`, nor one in the child's directory.
///
/// # Errors
///
/// * [`BridgeClientError::InvalidOverride`] when `BCODE_BIN` is set, and not empty, but is not
///   an executable file.
/// * [`BridgeClientError::NotInstalled`] when `BCODE_BIN` is unset or empty and no `bcode` is
///   on `PATH`.
pub fn installed_bcode_executable() -> Result<PathBuf, BridgeClientError> {
    if let Some(value) = std::env::var_os(BCODE_BIN_ENV).filter(|value| !value.is_empty()) {
        let path = std::path::absolute(&value).unwrap_or_else(|_| PathBuf::from(value));
        return if path.is_absolute() && is_executable(&path) {
            Ok(path)
        } else {
            Err(BridgeClientError::InvalidOverride(path))
        };
    }
    std::env::var_os("PATH")
        .iter()
        .flat_map(std::env::split_paths)
        .filter_map(|directory| {
            let name = if cfg!(windows) { "bcode.exe" } else { "bcode" };
            std::path::absolute(directory.join(name)).ok()
        })
        .find(|candidate| is_executable(candidate))
        .ok_or(BridgeClientError::NotInstalled)
}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

impl BridgeClient {
    /// Start the installed Bcode's session bridge and negotiate the protocol version.
    ///
    /// The bridge inherits this process's environment, so it serves the same state and
    /// configuration scope (`BCODE_STATE_DIR`, `XDG_CONFIG_HOME`). It starts the daemon, when
    /// none is running, only for the first request that needs it; if that fails, the request is
    /// rejected with `bcode_unavailable`.
    ///
    /// # Errors
    ///
    /// Returns [`installed_bcode_executable`]'s errors, [`BridgeClientError::Spawn`] when the
    /// process cannot start, and [`Self::connect`]'s errors.
    ///
    /// # Panics
    ///
    /// As [`Self::spawn`].
    pub async fn spawn_installed(
        client_name: &str,
    ) -> Result<(Self, BridgeEvents), BridgeClientError> {
        Self::spawn(&installed_bcode_executable()?, client_name).await
    }

    /// Start `executable session-bridge --stdio` and negotiate the protocol version.
    ///
    /// # Errors
    ///
    /// Returns [`BridgeClientError::Spawn`] when the process cannot start, and
    /// [`Self::connect`]'s errors.
    ///
    /// # Panics
    ///
    /// When awaited outside a Tokio runtime with I/O enabled.
    pub async fn spawn(
        executable: &Path,
        client_name: &str,
    ) -> Result<(Self, BridgeEvents), BridgeClientError> {
        let mut child = tokio::process::Command::new(executable)
            .args(["session-bridge", "--stdio"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .map_err(BridgeClientError::Spawn)?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(BridgeClientError::Spawn(std::io::Error::other(
                "the bridge process has no stdio pipes",
            )));
        };
        let (client, events) =
            Self::connect(stdout, stdin, client_name, VersionRange::supported()).await?;
        *client.shared.child.lock().await = Some(child);
        Ok((client, events))
    }

    /// Speak the bridge protocol over `reader`/`writer` and negotiate a version in `versions`.
    ///
    /// # Errors
    ///
    /// * [`BridgeClientError::Bridge`] with code `version_mismatch` when the bridge shares no
    ///   version with `versions`; its message names the side to update.
    /// * [`BridgeClientError::Closed`] or [`BridgeClientError::Write`] when the transport fails.
    /// * [`BridgeClientError::UnexpectedResponse`] when the answer is not a `hello` response.
    ///
    /// # Panics
    ///
    /// When awaited outside a Tokio runtime.
    pub async fn connect<R, W>(
        reader: R,
        writer: W,
        client_name: &str,
        versions: VersionRange,
    ) -> Result<(Self, BridgeEvents), BridgeClientError>
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        let routes = Routes::default();
        let (events, receiver) = mpsc::channel(EVENT_BUFFER);
        let reader = tokio::spawn(read_frames(reader, routes.clone(), events));
        let shared = Arc::new(Shared {
            writer: tokio::sync::Mutex::new(Some(Box::new(writer))),
            routes,
            next_id: AtomicU64::new(1),
            reader,
            child: tokio::sync::Mutex::new(None),
        });
        let response = send(
            &shared,
            BridgeRequest::Hello {
                client_name: client_name.to_owned(),
                versions,
            },
        )
        .await?;
        let BridgeResponse::Hello(hello) = response else {
            return Err(BridgeClientError::UnexpectedResponse);
        };
        Ok((Self { shared, hello }, BridgeEvents { receiver }))
    }

    /// Tie a bridge process the caller started to this connection: [`Self::close`] waits for it.
    /// Dropping the last handle drops `child`, which kills it only if it was spawned with
    /// `kill_on_drop`.
    pub async fn adopt_process(&self, child: tokio::process::Child) {
        *self.shared.child.lock().await = Some(child);
    }

    /// What the bridge negotiated: the version, its window and the installed Bcode's version.
    #[must_use]
    pub const fn hello(&self) -> &Hello {
        &self.hello
    }

    /// Send any request and return its response.
    ///
    /// # Errors
    ///
    /// Returns [`BridgeClientError::Bridge`] when the bridge rejects the request, and
    /// [`BridgeClientError::Closed`] or [`BridgeClientError::Write`] when the transport fails.
    pub async fn request(
        &self,
        request: BridgeRequest,
    ) -> Result<BridgeResponse, BridgeClientError> {
        send(&self.shared, request).await
    }

    async fn done(&self, request: BridgeRequest) -> Result<(), BridgeClientError> {
        match self.request(request).await? {
            BridgeResponse::Done => Ok(()),
            _ => Err(BridgeClientError::UnexpectedResponse),
        }
    }

    async fn session(&self, request: BridgeRequest) -> Result<SessionSummary, BridgeClientError> {
        match self.request(request).await? {
            BridgeResponse::Session { session } => Ok(session),
            _ => Err(BridgeClientError::UnexpectedResponse),
        }
    }

    /// Create a session in the user's store, optionally selecting an agent and a model. A
    /// session whose origin names this application's registered provider is claimed for its
    /// tools.
    ///
    /// # Errors
    ///
    /// Returns the bridge's rejection, such as `session_origin_invalid`, or `invalid_request`
    /// for a relative `working_directory`, or a transport error. The agent and model are
    /// selected after the session is created, so a failure there leaves the session in place.
    pub async fn create_session(
        &self,
        name: Option<String>,
        working_directory: impl Into<String>,
        origin: Option<Origin>,
        agent: Option<String>,
        model: Option<ModelChoice>,
    ) -> Result<SessionSummary, BridgeClientError> {
        self.session(BridgeRequest::CreateSession {
            name,
            working_directory: working_directory.into(),
            origin,
            agent,
            model,
        })
        .await
    }

    /// A bounded page of sessions, newest activity first, optionally filtered by origin.
    ///
    /// `working_directory` must be absolute. `limit` is clamped to between 1 and
    /// [`models::MAX_LIST_LIMIT`]; `cursor` is the previous page's `next_cursor`.
    ///
    /// # Errors
    ///
    /// Returns the bridge's rejection, such as an invalid cursor, or a transport error.
    pub async fn list_sessions(
        &self,
        origin: Option<OriginFilter>,
        working_directory: Option<String>,
        cursor: Option<String>,
        limit: u32,
    ) -> Result<SessionPage, BridgeClientError> {
        match self
            .request(BridgeRequest::ListSessions {
                text: None,
                origin,
                working_directory,
                cursor,
                limit,
            })
            .await?
        {
            BridgeResponse::Sessions(page) => Ok(page),
            _ => Err(BridgeClientError::UnexpectedResponse),
        }
    }

    /// One session's summary.
    ///
    /// # Errors
    ///
    /// Returns `invalid_session_id`, `session_not_found` or a transport error.
    pub async fn summary(&self, session_id: &str) -> Result<SessionSummary, BridgeClientError> {
        self.session(BridgeRequest::Summary {
            session_id: session_id.to_owned(),
        })
        .await
    }

    /// A bounded transcript page ending before `before_sequence` (the newest when `None`).
    ///
    /// `max_items` is clamped to between 1 and [`models::MAX_VIEW_ITEMS`].
    ///
    /// # Errors
    ///
    /// Returns the bridge's rejection or a transport error.
    pub async fn history_page(
        &self,
        session_id: &str,
        before_sequence: Option<u64>,
        max_items: u32,
    ) -> Result<SessionView, BridgeClientError> {
        match self
            .request(BridgeRequest::HistoryPage {
                session_id: session_id.to_owned(),
                before_sequence,
                max_items,
            })
            .await?
        {
            BridgeResponse::History { view } => Ok(view),
            _ => Err(BridgeClientError::UnexpectedResponse),
        }
    }

    /// Observe a session; snapshots arrive as [`BridgeEvent::Observation`] with the returned id.
    /// After a [`BridgeEvent::ObservationEnded`], observe again for a fresh snapshot, unless
    /// [`Self::summary`] fails with `session_not_found`: every new observation then ends too.
    /// `max_items` is clamped to between 1 and [`models::MAX_VIEW_ITEMS`].
    ///
    /// # Errors
    ///
    /// Returns the bridge's rejection or a transport error. A session that cannot be followed
    /// is not reported here but by [`BridgeEvent::ObservationEnded`].
    pub async fn observe(
        &self,
        session_id: &str,
        max_items: u32,
    ) -> Result<String, BridgeClientError> {
        match self
            .request(BridgeRequest::Observe {
                session_id: session_id.to_owned(),
                max_items,
            })
            .await?
        {
            BridgeResponse::Observing { observation_id } => Ok(observation_id),
            _ => Err(BridgeClientError::UnexpectedResponse),
        }
    }

    /// A bounded page of the session's canonical events, oldest first; see
    /// [`BridgeRequest::EventPage`].
    ///
    /// # Errors
    ///
    /// Returns the bridge's rejection or a transport error.
    pub async fn event_page(
        &self,
        session_id: &str,
        from_sequence: Option<u64>,
        backward: bool,
        max_events: u32,
    ) -> Result<EventPage, BridgeClientError> {
        match self
            .request(BridgeRequest::EventPage {
                session_id: session_id.to_owned(),
                from_sequence,
                backward,
                max_events,
            })
            .await?
        {
            BridgeResponse::Events(page) => Ok(page),
            _ => Err(BridgeClientError::UnexpectedResponse),
        }
    }

    /// Follow a session's events; they arrive as [`BridgeEvent::SessionEvents`] with the returned
    /// id until [`Self::stop_observing`] or [`BridgeEvent::ObservationEnded`].
    ///
    /// # Errors
    ///
    /// Returns the bridge's rejection or a transport error. A session that cannot be followed is
    /// not reported here but by [`BridgeEvent::ObservationEnded`].
    pub async fn follow_events(&self, session_id: &str) -> Result<String, BridgeClientError> {
        match self
            .request(BridgeRequest::FollowEvents {
                session_id: session_id.to_owned(),
            })
            .await?
        {
            BridgeResponse::Observing { observation_id } => Ok(observation_id),
            _ => Err(BridgeClientError::UnexpectedResponse),
        }
    }

    /// Stop an observation, or following events.
    ///
    /// Stopping a running one also sends [`BridgeEvent::ObservationEnded`], with reason
    /// `stopped`.
    ///
    /// # Errors
    ///
    /// Returns a transport error.
    pub async fn stop_observing(&self, observation_id: &str) -> Result<(), BridgeClientError> {
        self.done(BridgeRequest::StopObserving {
            observation_id: observation_id.to_owned(),
        })
        .await
    }

    /// Submit `text` as a new turn with optional context blocks and agent.
    ///
    /// Returns the turn id and a queued flag, which is currently always `false`, even when the
    /// turn waits behind another one. Do not retry blindly after a transport error or a
    /// `bcode_unavailable` rejection: the turn may already be admitted.
    ///
    /// # Errors
    ///
    /// Returns the bridge's rejection, such as `agent_profile_unavailable` or
    /// `invalid_turn_context`, or a transport error.
    pub async fn submit(
        &self,
        session_id: &str,
        text: impl Into<String>,
        context: Vec<ContextBlock>,
        agent: Option<String>,
    ) -> Result<(String, bool), BridgeClientError> {
        match self
            .request(BridgeRequest::Submit {
                session_id: session_id.to_owned(),
                text: text.into(),
                context,
                model: None,
                effort: None,
                agent,
            })
            .await?
        {
            BridgeResponse::Submitted { turn_id, queued } => Ok((turn_id, queued)),
            _ => Err(BridgeClientError::UnexpectedResponse),
        }
    }

    /// Cancel the session's running turn.
    ///
    /// # Errors
    ///
    /// Returns the bridge's rejection or a transport error.
    pub async fn cancel_turn(&self, session_id: &str) -> Result<(), BridgeClientError> {
        self.done(BridgeRequest::CancelTurn {
            session_id: session_id.to_owned(),
        })
        .await
    }

    /// Rename a session.
    ///
    /// # Errors
    ///
    /// Returns the bridge's rejection or a transport error.
    pub async fn rename(
        &self,
        session_id: &str,
        name: &str,
    ) -> Result<SessionSummary, BridgeClientError> {
        self.session(BridgeRequest::Rename {
            session_id: session_id.to_owned(),
            name: name.to_owned(),
        })
        .await
    }

    /// Delete a session.
    ///
    /// # Errors
    ///
    /// Returns the bridge's rejection, such as `session_connected_clients`, or a transport
    /// error.
    pub async fn delete(&self, session_id: &str) -> Result<(), BridgeClientError> {
        self.done(BridgeRequest::Delete {
            session_id: session_id.to_owned(),
        })
        .await
    }

    /// Permission requests waiting for an answer, optionally of one session.
    ///
    /// # Errors
    ///
    /// Returns `invalid_session_id` or a transport error.
    pub async fn pending_permissions(
        &self,
        session_id: Option<&str>,
    ) -> Result<Vec<PendingPermission>, BridgeClientError> {
        match self
            .request(BridgeRequest::PendingPermissions {
                session_id: session_id.map(str::to_owned),
            })
            .await?
        {
            BridgeResponse::Permissions { permissions } => Ok(permissions),
            _ => Err(BridgeClientError::UnexpectedResponse),
        }
    }

    /// Answer a permission request.
    ///
    /// `remember` stores the answer for later calls only when an active skill's policy caused the
    /// request; for most other requests it has no effect and is not reported. When it is set, a
    /// native agent's request is refused with `permission_not_rememberable`, and one recovered
    /// after a daemon restart with `permission_not_found`; answer without it.
    ///
    /// # Errors
    ///
    /// Returns the bridge's rejection, such as an already answered request, or a transport
    /// error.
    pub async fn resolve_permission(
        &self,
        permission_id: &str,
        approve: bool,
        remember: bool,
    ) -> Result<(), BridgeClientError> {
        self.done(BridgeRequest::ResolvePermission {
            permission_id: permission_id.to_owned(),
            approve,
            remember,
        })
        .await
    }

    /// Register this application's tools and agent profiles under `provider_id`, replacing
    /// earlier ones. Invocations arrive as [`BridgeEvent::ToolInvoke`].
    ///
    /// # Errors
    ///
    /// Returns `client_tools_rejected` or `client_agent_profiles_rejected` when the daemon
    /// rejects the registration as a whole, `provider_mismatch` when this bridge already
    /// provides tools under another id, or a transport error. Tools are registered before
    /// profiles, so rejected profiles leave the new tools registered.
    pub async fn register_tools(
        &self,
        provider_id: &str,
        tools: Vec<ToolDescriptor>,
        profiles: Vec<AgentProfile>,
    ) -> Result<(), BridgeClientError> {
        match self
            .request(BridgeRequest::RegisterTools {
                provider_id: provider_id.to_owned(),
                tools,
                profiles,
            })
            .await?
        {
            BridgeResponse::ToolsRegistered { .. } => Ok(()),
            _ => Err(BridgeClientError::UnexpectedResponse),
        }
    }

    /// Offer this application's tools in a session from its next turn on.
    ///
    /// # Errors
    ///
    /// Returns `invalid_session_id`, `tools_not_registered`, `session_not_found` or a transport
    /// error.
    pub async fn claim_session(&self, session_id: &str) -> Result<(), BridgeClientError> {
        self.done(BridgeRequest::ClaimSession {
            session_id: session_id.to_owned(),
        })
        .await
    }

    /// Stop offering this application's tools in a session.
    ///
    /// # Errors
    ///
    /// Returns `invalid_session_id`, `tools_not_registered` or a transport error.
    pub async fn release_session(&self, session_id: &str) -> Result<(), BridgeClientError> {
        self.done(BridgeRequest::ReleaseSession {
            session_id: session_id.to_owned(),
        })
        .await
    }

    /// Answer a tool invocation.
    ///
    /// # Errors
    ///
    /// Returns the bridge's rejection, such as a conflicting second answer, or a transport
    /// error.
    pub async fn tool_result(
        &self,
        invocation_id: &str,
        outcome: ToolOutcome,
    ) -> Result<(), BridgeClientError> {
        self.done(BridgeRequest::ToolResult {
            invocation_id: invocation_id.to_owned(),
            outcome,
        })
        .await
    }

    /// Agents that can be selected, including profiles connected applications contribute.
    ///
    /// # Errors
    ///
    /// Returns the bridge's rejection or a transport error.
    pub async fn list_agents(&self) -> Result<Vec<AgentInfo>, BridgeClientError> {
        match self.request(BridgeRequest::ListAgents).await? {
            BridgeResponse::Agents { agents } => Ok(agents),
            _ => Err(BridgeClientError::UnexpectedResponse),
        }
    }

    /// The default provider's selectable models.
    ///
    /// # Errors
    ///
    /// Returns the bridge's rejection or a transport error.
    pub async fn list_models(&self) -> Result<Vec<ModelInfo>, BridgeClientError> {
        match self.request(BridgeRequest::ListModels).await? {
            BridgeResponse::Models { models } => Ok(models),
            _ => Err(BridgeClientError::UnexpectedResponse),
        }
    }

    /// A session's token and cost totals.
    ///
    /// # Errors
    ///
    /// Returns the bridge's rejection or a transport error.
    pub async fn usage(&self, session_id: &str) -> Result<Usage, BridgeClientError> {
        match self
            .request(BridgeRequest::Usage {
                session_id: session_id.to_owned(),
            })
            .await?
        {
            BridgeResponse::Usage(usage) => Ok(usage),
            _ => Err(BridgeClientError::UnexpectedResponse),
        }
    }

    /// Import one JSON conversation kept with the in-process SDK; returns the session and what
    /// the import could not carry over. Importing identical content again returns the same
    /// session, but not those warnings. `path` and `working_directory` must be absolute; the latter is used only for
    /// history without its own.
    ///
    /// # Errors
    ///
    /// Returns `session_import_conflict` when different content was imported under the same
    /// conversation id, another rejection, or a transport error.
    pub async fn import_sdk_session(
        &self,
        path: impl Into<String>,
        working_directory: impl Into<String>,
        origin: Option<Origin>,
    ) -> Result<(SessionSummary, Vec<String>), BridgeClientError> {
        match self
            .request(BridgeRequest::ImportSdkSession {
                path: path.into(),
                working_directory: working_directory.into(),
                origin,
            })
            .await?
        {
            BridgeResponse::Imported { session, warnings } => Ok((session, warnings)),
            _ => Err(BridgeClientError::UnexpectedResponse),
        }
    }

    /// Record feedback with the decision to triage it, then hand it to the feedback intake
    /// session (bridge protocol 2).
    ///
    /// With `claim`, the intake session is claimed for this application's registered tools
    /// first, so the intake agent can call them; a failed claim, as when none are registered,
    /// is not reported and triage goes ahead without them. The item and its triage request are saved
    /// together: when triage cannot start now and is not blocked, the daemon keeps delivering
    /// it, even after this application closes. The response's item and `triage_error` say where
    /// triage stands.
    ///
    /// # Errors
    ///
    /// Returns `unsupported_request` from a bridge that negotiated protocol 1, `invalid_request`
    /// for a malformed item, or a transport error.
    pub async fn feedback_submit(
        &self,
        item: models::bcode_feedback_models::RecordFeedbackRequest,
        instructions: Option<String>,
        claim: bool,
    ) -> Result<FeedbackSubmission, BridgeClientError> {
        self.feedback_submission(BridgeRequest::FeedbackSubmit {
            item,
            instructions,
            claim,
            skip_triage: false,
        })
        .await
    }

    /// Record feedback without triaging it (bridge protocol 2). Nothing sends it to the intake
    /// agent unless a person asks.
    ///
    /// # Errors
    ///
    /// As [`Self::feedback_submit`].
    pub async fn feedback_record(
        &self,
        item: models::bcode_feedback_models::RecordFeedbackRequest,
    ) -> Result<FeedbackSubmission, BridgeClientError> {
        self.feedback_submission(BridgeRequest::FeedbackSubmit {
            item,
            instructions: None,
            claim: false,
            skip_triage: true,
        })
        .await
    }

    async fn feedback_submission(
        &self,
        request: BridgeRequest,
    ) -> Result<FeedbackSubmission, BridgeClientError> {
        match self.request(request).await? {
            BridgeResponse::FeedbackSubmitted {
                item,
                intake,
                triage_error,
            } => Ok(FeedbackSubmission {
                item,
                intake,
                triage_error,
            }),
            _ => Err(BridgeClientError::UnexpectedResponse),
        }
    }

    /// Read one feedback item (bridge protocol 2).
    ///
    /// # Errors
    ///
    /// Returns `not_found`, `unsupported_request`, or a transport error. Below protocol 5, an
    /// item with a newer status, such as `merged`, is refused with
    /// `feedback_status_unsupported`; the methods that change such an item return it as
    /// `dismissed`.
    pub async fn feedback_get(
        &self,
        id: models::bcode_feedback_models::FeedbackId,
    ) -> Result<models::bcode_feedback_models::FeedbackItem, BridgeClientError> {
        self.feedback_item(BridgeRequest::FeedbackGet { id }).await
    }

    /// List feedback items, by default newest first (bridge protocol 2). Below protocol 5, pages
    /// leave out items with newer statuses, such as `merged`.
    ///
    /// # Errors
    ///
    /// Returns `invalid_request` for a bad page limit, `unsupported_request`, or a transport
    /// error.
    pub async fn feedback_list(
        &self,
        query: models::bcode_feedback_models::FeedbackQuery,
    ) -> Result<models::bcode_feedback_models::FeedbackPage, BridgeClientError> {
        match self.request(BridgeRequest::FeedbackList { query }).await? {
            BridgeResponse::FeedbackPage(page) => Ok(page),
            _ => Err(BridgeClientError::UnexpectedResponse),
        }
    }

    /// Copy a file or directory into a feedback item (bridge protocol 2).
    ///
    /// # Errors
    ///
    /// Returns `attachment_rejected` for a missing, linked or oversized source, `not_found`,
    /// `unsupported_request`, or a transport error.
    pub async fn feedback_attach(
        &self,
        attachment: models::bcode_feedback_models::AttachFeedbackRequest,
    ) -> Result<models::bcode_feedback_models::FeedbackItem, BridgeClientError> {
        self.feedback_item(BridgeRequest::FeedbackAttach { attachment })
            .await
    }

    /// Replace a feedback item's text as the person, keeping the previous wording (protocol 3).
    ///
    /// # Errors
    ///
    /// Returns a transport error, or the feedback service's rejection.
    pub async fn feedback_edit(
        &self,
        edit: models::bcode_feedback_models::EditFeedbackRequest,
    ) -> Result<models::bcode_feedback_models::FeedbackItem, BridgeClientError> {
        self.feedback_item(BridgeRequest::FeedbackEdit { edit })
            .await
    }

    /// Add a note to a feedback item as the person (protocol 3).
    ///
    /// # Errors
    ///
    /// Returns a transport error, or the feedback service's rejection.
    pub async fn feedback_note(
        &self,
        note: models::bcode_feedback_models::NoteFeedbackRequest,
    ) -> Result<models::bcode_feedback_models::FeedbackItem, BridgeClientError> {
        self.feedback_item(BridgeRequest::FeedbackNote { note })
            .await
    }

    /// Add a note written by an agent; it is recorded as the agent's (protocol 4).
    ///
    /// # Errors
    ///
    /// Returns a transport error, or the feedback service's rejection.
    pub async fn feedback_agent_note(
        &self,
        note: models::bcode_feedback_models::NoteFeedbackRequest,
    ) -> Result<models::bcode_feedback_models::FeedbackItem, BridgeClientError> {
        self.feedback_item(BridgeRequest::FeedbackAgentNote { note })
            .await
    }

    /// Mark a feedback item resolved by an agent, for the person to verify (protocol 4).
    ///
    /// # Errors
    ///
    /// Returns a transport error, or the feedback service's rejection, including `forbidden`
    /// when configuration withholds agent resolution or a person verified or dismissed it.
    pub async fn feedback_resolve(
        &self,
        resolve: models::bcode_feedback_models::ResolveFeedbackRequest,
    ) -> Result<models::bcode_feedback_models::FeedbackItem, BridgeClientError> {
        self.feedback_item(BridgeRequest::FeedbackResolve { resolve })
            .await
    }

    /// Answer one of a feedback item's triage questions (protocol 3).
    ///
    /// # Errors
    ///
    /// Returns a transport error, or the feedback service's rejection.
    pub async fn feedback_answer(
        &self,
        answer: models::bcode_feedback_models::AnswerFeedbackRequest,
    ) -> Result<models::bcode_feedback_models::FeedbackItem, BridgeClientError> {
        self.feedback_item(BridgeRequest::FeedbackAnswer { answer })
            .await
    }

    /// Set fields and facets of a feedback item as the person (protocol 3).
    ///
    /// # Errors
    ///
    /// Returns a transport error, or the feedback service's rejection.
    pub async fn feedback_update(
        &self,
        update: models::bcode_feedback_models::UpdateFeedbackRequest,
    ) -> Result<models::bcode_feedback_models::FeedbackItem, BridgeClientError> {
        self.feedback_item(BridgeRequest::FeedbackUpdate { update })
            .await
    }

    /// Remove an attachment from a feedback item as the person (protocol 3).
    ///
    /// # Errors
    ///
    /// Returns a transport error, or the feedback service's rejection.
    pub async fn feedback_detach(
        &self,
        detach: models::bcode_feedback_models::DetachFeedbackRequest,
    ) -> Result<models::bcode_feedback_models::FeedbackItem, BridgeClientError> {
        self.feedback_item(BridgeRequest::FeedbackDetach { detach })
            .await
    }

    /// Triage a feedback item again, or for the first time (protocol 3); the daemon delivers it
    /// to the intake session.
    ///
    /// # Errors
    ///
    /// Returns a transport error, or the feedback service's rejection.
    pub async fn feedback_triage(
        &self,
        id: models::bcode_feedback_models::FeedbackId,
    ) -> Result<models::bcode_feedback_models::FeedbackItem, BridgeClientError> {
        self.feedback_item(BridgeRequest::FeedbackTriage { id })
            .await
    }

    /// File a report from the application's agent or its own detector (protocol 5). The
    /// report is saved at once; the receipt says whether it was attached to a known item,
    /// filed as a new one, held by a cap, or left for the intake agent.
    ///
    /// # Errors
    ///
    /// Returns `invalid_request` for a malformed report or a reporter claiming to be a person,
    /// `forbidden` when configuration turns reports off, `unsupported_request` before protocol
    /// 5 (or `invalid_request`, see [`BridgeClient`]), or a transport error.
    pub async fn feedback_report(
        &self,
        report: models::bcode_feedback_models::ReportFeedbackRequest,
    ) -> Result<models::bcode_feedback_models::ReportReceipt, BridgeClientError> {
        match self
            .request(BridgeRequest::FeedbackReport {
                report: Box::new(report),
            })
            .await?
        {
            BridgeResponse::FeedbackReported { receipt } => Ok(receipt),
            _ => Err(BridgeClientError::UnexpectedResponse),
        }
    }

    async fn feedback_item(
        &self,
        request: BridgeRequest,
    ) -> Result<models::bcode_feedback_models::FeedbackItem, BridgeClientError> {
        match self.request(request).await? {
            BridgeResponse::Feedback { item } => Ok(item),
            _ => Err(BridgeClientError::UnexpectedResponse),
        }
    }

    /// The command that opens a session in `bcode tui` with the installed executable.
    ///
    /// # Errors
    ///
    /// Returns `invalid_session_id` or a transport error.
    pub async fn open_command(&self, session_id: &str) -> Result<Vec<String>, BridgeClientError> {
        match self
            .request(BridgeRequest::OpenCommand {
                session_id: session_id.to_owned(),
            })
            .await?
        {
            BridgeResponse::Command { argv } => Ok(argv),
            _ => Err(BridgeClientError::UnexpectedResponse),
        }
    }

    /// Close the bridge's stdin, which ends the bridge and drops this application's tool
    /// registrations, and wait for a spawned bridge process to exit.
    ///
    /// Keep receiving from [`BridgeEvents`] meanwhile, or drop it: unread events can keep the
    /// process from exiting.
    pub async fn close(&self) {
        let writer = self.shared.writer.lock().await.take();
        if let Some(mut writer) = writer {
            let _ = writer.shutdown().await;
        }
        let child = self.shared.child.lock().await.take();
        if let Some(mut child) = child {
            let _ = child.wait().await;
        }
    }
}

async fn send(
    shared: &Shared,
    request: BridgeRequest,
) -> Result<BridgeResponse, BridgeClientError> {
    let id = shared.next_id.fetch_add(1, Ordering::Relaxed);
    let mut line = serde_json::to_vec(&ClientFrame { id, request })
        .map_err(|error| BridgeClientError::Write(std::io::Error::other(error)))?;
    line.push(b'\n');
    let mut answer = shared.routes.add(id).ok_or(BridgeClientError::Closed)?;
    let write = async {
        let mut writer = shared.writer.lock().await;
        match writer.as_mut() {
            Some(writer) => {
                writer.write_all(&line).await?;
                writer.flush().await
            }
            None => Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe)),
        }
    };
    // A bridge that closed its output may also have stopped reading, which blocks the write; the
    // closed route ends the wait then.
    let answered = tokio::select! {
        biased;
        answered = &mut answer => answered,
        written = write => {
            if let Err(error) = written {
                shared.routes.remove(id);
                return Err(if error.kind() == std::io::ErrorKind::BrokenPipe {
                    BridgeClientError::Closed
                } else {
                    BridgeClientError::Write(error)
                });
            }
            answer.await
        }
    };
    match answered.map_err(|_| BridgeClientError::Closed)?? {
        BridgeResult::Ok(response) => Ok(*response),
        BridgeResult::Error(error) => Err(error.into()),
    }
}

/// The request a response line answers, for one this version cannot decode otherwise.
fn answered_request(line: &str) -> Option<u64> {
    let frame = serde_json::from_str::<serde_json::Value>(line).ok()?;
    (frame.get("frame")?.as_str()? == "response")
        .then(|| frame.get("id")?.as_u64())
        .flatten()
}

/// Route responses to their requests and forward events. Lines this version cannot decode do not
/// end the connection: a response fails its request, and anything else is skipped.
async fn read_frames<R>(reader: R, routes: Routes, events: mpsc::Sender<BridgeEvent>)
where
    R: AsyncRead + Unpin,
{
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        match serde_json::from_str::<BridgeFrame>(&line) {
            Ok(BridgeFrame::Response { id, result }) => {
                if let Some(route) = routes.remove(id) {
                    let _ = route.send(Ok(result));
                }
            }
            // An application that dropped its event stream still gets its responses.
            Ok(BridgeFrame::Event { event }) => {
                let _ = events.send(event).await;
            }
            Err(_) => {
                if let Some(route) = answered_request(&line).and_then(|id| routes.remove(id)) {
                    let _ = route.send(Err(BridgeClientError::UnexpectedResponse));
                }
            }
        }
    }
    routes.close();
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_session_bridge_models::ViewItemKind;

    type Scripted = (
        Result<(BridgeClient, BridgeEvents), BridgeClientError>,
        tokio::task::JoinHandle<Vec<String>>,
    );

    /// A scripted bridge that answers each request with the next reply of `script`; `ID` in a
    /// reply is replaced by the request's id.
    async fn scripted(script: Vec<&'static str>) -> Scripted {
        let (client_side, bridge_side) = tokio::io::duplex(64 * 1024);
        let (client_read, client_write) = tokio::io::split(client_side);
        let (bridge_read, mut bridge_write) = tokio::io::split(bridge_side);
        let bridge = tokio::spawn(async move {
            let mut lines = BufReader::new(bridge_read).lines();
            let mut seen = Vec::new();
            let mut script = script.into_iter();
            while let Ok(Some(line)) = lines.next_line().await {
                let frame: ClientFrame = serde_json::from_str(&line).expect("client frame");
                seen.push(line);
                let Some(reply) = script.next() else { break };
                let reply = reply.replace("ID", &frame.id.to_string());
                for out in reply.split('\n') {
                    bridge_write.write_all(out.as_bytes()).await.expect("write");
                    bridge_write.write_all(b"\n").await.expect("write");
                }
            }
            seen
        });
        let connected =
            BridgeClient::connect(client_read, client_write, "test", VersionRange::supported())
                .await;
        (connected, bridge)
    }

    #[tokio::test]
    async fn hello_negotiates_and_responses_and_events_are_routed() {
        let hello = r#"{"frame":"response","id":ID,"ok":{"kind":"hello","version":1,"bridge_versions":{"min":1,"max":1},"bcode_version":"test"}}"#;
        let observing = "{\"frame\":\"event\",\"event\":{\"event\":\"observation\",\"observation_id\":\"o\",\"sequence\":0,\"view\":{\"session_id\":\"s\",\"items\":[{\"id\":\"1\",\"kind\":\"hologram\",\"text\":\"3D\"}]}}}\n{\"frame\":\"event\",\"event\":{\"event\":\"teleport\"}}\n{\"frame\":\"response\",\"id\":ID,\"ok\":{\"kind\":\"observing\",\"observation_id\":\"o\",\"added_later\":true}}";
        let (connected, bridge) = scripted(vec![hello, observing]).await;
        let (client, mut events) = connected.expect("connected");
        assert_eq!(
            client.hello().version,
            1,
            "the version the bridge negotiated"
        );
        assert_eq!(client.observe("s", 10).await.expect("observe"), "o");
        let Some(BridgeEvent::Observation { view, .. }) = events.recv().await else {
            panic!("expected an observation");
        };
        assert_eq!(view.items[0].kind, ViewItemKind::Other);
        assert_eq!(view.items[0].text, "3D");
        client.close().await;
        let seen = bridge.await.expect("bridge");
        assert!(seen[0].contains(r#""op":"hello""#), "{seen:?}");
    }

    #[tokio::test]
    async fn rejections_keep_their_stable_code() {
        let mismatch = r#"{"frame":"response","id":ID,"error":{"code":"version_mismatch","message":"update Bcode"}}"#;
        let (connected, _bridge) = scripted(vec![mismatch]).await;
        let error = connected.expect_err("rejected");
        assert_eq!(error.code(), Some("version_mismatch"));
    }

    const HELLO: &str = r#"{"frame":"response","id":ID,"ok":{"kind":"hello","version":1,"bridge_versions":{"min":1,"max":1},"bcode_version":"test"}}"#;

    async fn in_time<T>(future: impl Future<Output = T>) -> T {
        tokio::time::timeout(std::time::Duration::from_secs(10), future)
            .await
            .expect("the request ends")
    }

    #[tokio::test]
    async fn a_request_after_the_bridge_closed_its_output_fails_although_it_can_be_written() {
        let (to_client, client_read) = tokio::io::duplex(1024);
        // The other end stays open and is never read: writes work until the pipe is full.
        let (client_write, _unread) = tokio::io::duplex(1024);
        let mut to_client = to_client;
        to_client
            .write_all(HELLO.replace("ID", "1").as_bytes())
            .await
            .expect("hello");
        to_client.write_all(b"\n").await.expect("hello");
        let (client, mut events) = in_time(BridgeClient::connect(
            client_read,
            client_write,
            "test",
            VersionRange::supported(),
        ))
        .await
        .expect("connected");

        // One request fills the pipe, so its write blocks until the bridge closes its output.
        let blocked = tokio::spawn({
            let client = client.clone();
            async move { client.summary(&"s".repeat(4096)).await }
        });
        tokio::task::yield_now().await;
        drop(to_client);
        assert!(in_time(events.recv()).await.is_none());
        assert!(matches!(
            in_time(blocked).await.expect("request"),
            Err(BridgeClientError::Closed)
        ));
        assert!(matches!(
            in_time(client.list_agents()).await,
            Err(BridgeClientError::Closed)
        ));
    }

    #[tokio::test]
    async fn an_answer_that_cannot_be_decoded_fails_its_request() {
        let garbled = r#"{"frame":"response","id":ID,"ok":{"kind":"agents","agents":7}}"#;
        let agents = r#"{"frame":"response","id":ID,"ok":{"kind":"agents","agents":[]}}"#;
        let (connected, _bridge) = scripted(vec![HELLO, garbled, agents]).await;
        let (client, _events) = connected.expect("connected");
        assert!(matches!(
            in_time(client.list_agents()).await,
            Err(BridgeClientError::UnexpectedResponse)
        ));
        let listed = in_time(client.list_agents()).await;
        assert_eq!(listed.expect("still connected"), []);
    }

    #[tokio::test]
    async fn a_closed_bridge_fails_waiting_requests() {
        let (connected, _bridge) = scripted(Vec::new()).await;
        assert!(matches!(connected, Err(BridgeClientError::Closed)));
    }
}

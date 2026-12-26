//! The boundary between the workflow UI and whatever hosts it.
//!
//! The UI reaches everything outside its own state through [`WorkflowUiHost`]: the catalog,
//! the run list and one run's live view (as [`Feed`]s), control actions, opening child
//! sessions, the requests a blocked agent step waits on (and deciding its permissions through
//! their owner), opening the inbox, saving edited definitions, the theme and keymap, the
//! clipboard, URLs, spawning work and redraw requests. `bcode_workflow_ui_client::ServiceHost`
//! implements it over the daemon's workflow service; the `/workflows` plugin surface wraps that one
//! in its own.
//!
//! # Feeds
//!
//! A subscription returns a [`Feed`]: a bounded channel of [`FeedEvent`]s the host fills
//! from its own task and the UI drains on every [`crate::WorkflowUi::poll`]. The host calls
//! [`WorkflowUiHost::request_redraw`] after sending so the loop driving the UI wakes up.
//! Dropping the feed ends the subscription; the host notices through the closed channel.
//!
//! # Actions
//!
//! Control actions return a [`HostFuture`]. The UI hands it to [`WorkflowUiHost::spawn`]
//! and collects the result on a later poll, so no action blocks a frame.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use bcode_workflow_models::{RunId, SignalDelivery, Timestamp, Workflow};
use bcode_workflow_ui_models::{
    AbortTarget, CatalogSnapshot, FeedState, PersonRequest, RetryTarget, RunList, RunSnapshot,
    SessionGlance, SignalTarget, StartRun,
};
use bmux_tui_components::theme::ComponentTheme;
use tokio::sync::mpsc;

/// Error code of host failures that have no more specific code.
pub const HOST_ERROR_FAILED: &str = "host_failed";

/// Error code of a request the host rejected as invalid (a bad input, an unknown target).
pub const HOST_ERROR_REJECTED: &str = "rejected";

/// A failed host operation: a stable error code and a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostError {
    /// Stable error code.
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

    /// A rejection with code [`HOST_ERROR_REJECTED`].
    #[must_use]
    pub fn rejected(message: impl Into<String>) -> Self {
        Self {
            code: HOST_ERROR_REJECTED.to_owned(),
            message: message.into(),
        }
    }

    /// Whether the host rejected the request itself (as opposed to failing to carry it out).
    #[must_use]
    pub fn is_rejection(&self) -> bool {
        self.code == HOST_ERROR_REJECTED
    }
}

impl std::fmt::Display for HostError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for HostError {}

/// Owned future returned by asynchronous host operations.
pub type HostFuture<T> = Pin<Box<dyn Future<Output = Result<T, HostError>> + Send>>;

/// A detached task handed to [`WorkflowUiHost::spawn`].
pub type HostTask = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Callback that asks the loop driving the UI for a frame.
pub type Redraw = Arc<dyn Fn() + Send + Sync>;

/// One event of a [`Feed`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeedEvent<T> {
    /// A complete, current snapshot. It also means the feed is live again.
    Snapshot(T),
    /// The feed's trust changed; the last snapshot stays.
    State(FeedState),
}

/// A live subscription. Dropping it unsubscribes.
#[derive(Debug)]
pub struct Feed<T> {
    /// Snapshots and state changes, oldest first.
    pub events: mpsc::Receiver<FeedEvent<T>>,
}

impl<T> Feed<T> {
    /// A feed and the sender a host fills it through, buffering `capacity` events (at least
    /// one).
    ///
    /// # Panics
    ///
    /// When `capacity` exceeds the largest buffer a Tokio channel allows
    /// (`tokio::sync::Semaphore::MAX_PERMITS`).
    #[must_use]
    pub fn channel(capacity: usize) -> (mpsc::Sender<FeedEvent<T>>, Self) {
        let (sender, events) = mpsc::channel(capacity.max(1));
        (sender, Self { events })
    }
}

/// Capabilities the workflow UI needs from its host. Object safe: the UI holds an
/// `Arc<dyn WorkflowUiHost>`.
pub trait WorkflowUiHost: Send + Sync {
    /// The current theme, as BMUX component styles.
    fn theme(&self) -> ComponentTheme;

    /// Counter that changes whenever [`Self::theme`] does, so the UI restyles only then.
    fn theme_generation(&self) -> u64 {
        0
    }

    /// Keybinding overrides by scope (`workflows.*`), each mapping a key spelling to an action
    /// id (empty to unbind), as `[tui.keybindings.scopes]` holds them.
    fn keymap_overrides(&self) -> BTreeMap<String, BTreeMap<String, String>> {
        BTreeMap::new()
    }

    /// Now, in the engine's milliseconds since the epoch, for run ages.
    fn now(&self) -> Timestamp {
        let millis = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| {
                u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
            });
        Timestamp(millis)
    }

    /// Follow the definition catalog.
    ///
    /// # Errors
    ///
    /// * [`HostError`] when the host cannot list definitions.
    fn subscribe_catalog(&self) -> Result<Feed<CatalogSnapshot>, HostError>;

    /// Follow the run list.
    ///
    /// # Errors
    ///
    /// * [`HostError`] when the host cannot list runs.
    fn subscribe_runs(&self) -> Result<Feed<RunList>, HostError>;

    /// Follow one run's graph, task tree and task details.
    ///
    /// # Errors
    ///
    /// * [`HostError`] when the host cannot watch runs.
    fn subscribe_run(&self, run: RunId) -> Result<Feed<RunSnapshot>, HostError>;

    /// Start a run; returns its id. A rejected input fails with [`HOST_ERROR_REJECTED`].
    fn start_run(&self, request: StartRun) -> HostFuture<RunId>;

    /// Request an abort of a run or a task.
    fn abort(&self, target: AbortTarget, reason: Option<String>) -> HostFuture<()>;

    /// Deliver a signal (an approval, a denial or an input value).
    fn signal(&self, target: SignalTarget, value: serde_json::Value) -> HostFuture<SignalDelivery>;

    /// Retry a failed run or task; returns the run that carries the retry.
    fn retry(&self, target: RetryTarget) -> HostFuture<RunId>;

    /// Detach a run from the session that started it.
    fn detach(&self, run: RunId) -> HostFuture<()>;

    /// Open a child session (an agent step's), however this host shows sessions.
    fn open_session(&self, session_id: String) -> HostFuture<()>;

    /// Glance at a child session: what it is doing and its latest messages. Hosts that cannot
    /// read sessions reject it, and the inspector says so.
    fn session_glance(&self, session_id: String) -> HostFuture<SessionGlance> {
        Box::pin(async move {
            Err(HostError::rejected(format!(
                "this host cannot read session {session_id}"
            )))
        })
    }

    /// The requests a blocked agent step's session waits on a person for (its pending
    /// permissions and questions), as the inbox names them. Hosts that cannot read them
    /// reject it, and the inspector offers the session instead.
    fn person_requests(&self, session_id: String) -> HostFuture<Vec<PersonRequest>> {
        Box::pin(async move {
            Err(HostError::rejected(format!(
                "this host cannot read the requests of session {session_id}"
            )))
        })
    }

    /// Decide a pending permission through its owner: approve (`remember` asks the owner to
    /// remember the decision) or deny. Returns whether this call resolved it. When `false`, it
    /// may still be pending: the owner also answers so when it refuses or cannot record the
    /// decision. Hosts that cannot reach permission owners reject it.
    fn resolve_permission(
        &self,
        permission_id: String,
        approved: bool,
        remember: bool,
    ) -> HostFuture<bool> {
        let _ = (approved, remember);
        Box::pin(async move {
            Err(HostError::rejected(format!(
                "this host cannot decide permissions; run `bcode inbox` to decide \
                 {permission_id}"
            )))
        })
    }

    /// Open the inbox, however this host shows it.
    fn open_inbox(&self) -> HostFuture<()> {
        Box::pin(async {
            Err(HostError::rejected(
                "this host cannot open the inbox; run `bcode inbox`",
            ))
        })
    }

    /// Save an edited definition, to `path` or (when `None`) wherever the host chooses;
    /// returns where it was written. A host refuses a path that is not a definition file, such
    /// as a script, and never replaces a file it chose itself.
    fn save_definition(&self, path: Option<PathBuf>, workflow: Workflow) -> HostFuture<PathBuf>;

    /// Copy `text` to the clipboard.
    ///
    /// # Errors
    ///
    /// * [`HostError`] when no clipboard is available.
    fn copy_to_clipboard(&self, text: &str) -> Result<(), HostError>;

    /// Open `url` without suspending the UI.
    ///
    /// # Errors
    ///
    /// * [`HostError`] when the opener cannot start.
    fn open_url(&self, url: &str) -> Result<(), HostError>;

    /// Run `task` in the background; ask for a frame when it finishes. The UI's tasks may use
    /// Tokio timers, so run it on a Tokio runtime with time enabled.
    fn spawn(&self, task: HostTask);

    /// Ask for a frame; repeated requests before the frame coalesce.
    fn request_redraw(&self);

    /// Route [`Self::request_redraw`] to `redraw`, the wake-up of the loop driving the UI.
    /// The standalone runner connects it; a host driving the UI from its own loop wakes that
    /// loop instead and can ignore it.
    fn connect_redraw(&self, redraw: Redraw) {
        let _ = redraw;
    }
}

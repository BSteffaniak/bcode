//! What the panel needs from whatever hosts it.
//!
//! * State arrives through [`Feed`]s, which the host fills from its own tasks. It calls the
//!   function given to [`MachinesHost::connect_redraw`] afterwards, so that the panel is drawn.
//! * Everything that takes time returns a [`HostFuture`], which the panel hands to
//!   [`MachinesHost::spawn`]. Nothing here may block. A future that is dropped is cancelled.
use std::{collections::BTreeMap, future::Future, pin::Pin, sync::Arc};

use bcode_machines_ui_models::{Choices, Command, Conversation, Fleet, MachineKey, SessionKey};
use bmux_tui_components::theme::ComponentTheme;
use tokio::sync::mpsc;

/// Why something could not be done, for people.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostError {
    /// The reason.
    pub message: String,
}

impl HostError {
    /// A failure with this reason.
    #[must_use]
    pub fn failed(message: impl Into<String>) -> Self {
        Self {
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

/// Something that is being done.
pub type HostFuture<T> = Pin<Box<dyn Future<Output = Result<T, HostError>> + Send>>;

/// Work without a result.
pub type HostTask = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Asks for the panel to be drawn.
pub type Redraw = Arc<dyn Fn() + Send + Sync>;

/// Takes what is being done right now, in a few words.
pub type Progress = Arc<dyn Fn(String) + Send + Sync>;

/// How far the last snapshot of a feed can be trusted.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FeedState {
    /// It is current.
    Live,
    /// It could not be renewed.
    Stale {
        /// Why.
        reason: String,
    },
    /// No more will come.
    Disconnected {
        /// Why.
        reason: String,
    },
}

impl FeedState {
    /// Why it is not current.
    #[must_use]
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Live => None,
            Self::Stale { reason } | Self::Disconnected { reason } => Some(reason),
        }
    }
}

/// One event of a [`Feed`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FeedEvent<T> {
    /// A whole snapshot. The feed is current with it.
    Snapshot(T),
    /// The last snapshot stays, and can be trusted this far.
    State(FeedState),
}

/// State that is followed. Dropping it ends that.
#[derive(Debug)]
pub struct Feed<T> {
    /// What happened, oldest first.
    pub events: mpsc::Receiver<FeedEvent<T>>,
}

impl<T> Feed<T> {
    /// A feed and what fills it.
    #[must_use]
    pub fn channel() -> (mpsc::Sender<FeedEvent<T>>, Self) {
        let (sender, events) = mpsc::channel(16);
        (sender, Self { events })
    }
}

/// What the panel needs from its host.
pub trait MachinesHost: Send + Sync {
    /// The colors and shapes to draw with.
    fn theme(&self) -> ComponentTheme;

    /// Another number whenever the theme is another.
    fn theme_generation(&self) -> u64 {
        0
    }

    /// The user's keys by scope, as in `[tui.keybindings.scopes]`.
    fn keymap_overrides(&self) -> BTreeMap<String, BTreeMap<String, String>> {
        BTreeMap::new()
    }

    /// UNIX seconds.
    fn now(&self) -> u64;

    /// Follow the machines.
    ///
    /// # Errors
    ///
    /// * When they cannot be followed at all.
    fn subscribe_fleet(&self) -> Result<Feed<Fleet>, HostError>;

    /// Follow the end of a conversation.
    ///
    /// # Errors
    ///
    /// * When it cannot be followed at all.
    fn subscribe_conversation(&self, session: SessionKey) -> Result<Feed<Conversation>, HostError>;

    /// Look the machines up again now.
    fn refresh(&self);

    /// What can be chosen for new machines and tasks.
    fn choices(&self) -> HostFuture<Choices>;

    /// What would be lost with a machine, one line each. Nothing when all of it is elsewhere too.
    fn losses(&self, machine: MachineKey) -> HostFuture<Vec<String>>;

    /// Do something. Returns what there is to say about the result.
    fn carry_out(&self, command: Command, progress: Progress) -> HostFuture<Option<String>>;

    /// Show the whole session until the user comes back.
    fn open_session(&self, session: SessionKey) -> HostFuture<Option<String>>;

    /// Show a shell on the machine until the user comes back.
    fn open_shell(&self, machine: MachineKey) -> HostFuture<Option<String>>;

    /// Run a task beside the panel.
    fn spawn(&self, task: HostTask);

    /// Ask for the panel to be drawn.
    fn request_redraw(&self);

    /// Take what draws the panel. Hosts that ask their own application for it ignore this.
    fn connect_redraw(&self, redraw: Redraw) {
        drop(redraw);
    }
}

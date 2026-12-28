//! What the panel needs from whatever hosts it.
//!
//! * State arrives through [`Feed`]s, which the host fills from its own tasks. It calls the
//!   function given to [`MachinesHost::connect_redraw`] afterwards, so that the panel is drawn.
//! * Everything that takes time returns a [`HostFuture`], which the panel hands to
//!   [`MachinesHost::spawn`]. Nothing here may block. What was given with
//!   [`MachinesHost::carry_out`] goes on when the panel is closed, until its [`Cancel`] tells
//!   otherwise.
use std::{collections::BTreeMap, future::Future, path::PathBuf, pin::Pin, sync::Arc};

use bcode_machines_ui_models::{
    Choices, Command, Conversation, Credential, Ending, Fleet, MachineKey, Notes, Replaced,
    SessionKey,
};
use bmux_tui_components::theme::ComponentTheme;
use tokio::sync::{mpsc, oneshot};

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

/// Tells a command that the user does not wait for it any more. The host then ends what it does
/// for it, as far as it can.
#[derive(Debug)]
pub struct Cancel(oneshot::Receiver<()>);

impl Cancel {
    /// One with what tells it. Dropping that tells nothing, so that the work goes on.
    #[must_use]
    pub fn channel() -> (oneshot::Sender<()>, Self) {
        let (sender, told) = oneshot::channel();
        (sender, Self(told))
    }

    /// Wait until the user cancels, which may be never.
    pub async fn told(self) {
        if self.0.await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// What came of something that was carried out.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Outcome {
    /// What there is to say about it.
    pub text: Option<String>,
    /// The session that works on the task that was given.
    pub session: Option<String>,
}

/// How far the last snapshot of a feed can be trusted.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FeedState {
    /// It is current.
    Live,
    /// The first snapshot waits for something, which may have to start.
    Waiting {
        /// What that is, for people.
        what: String,
    },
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
            Self::Live | Self::Waiting { .. } => None,
            Self::Stale { reason } | Self::Disconnected { reason } => Some(reason),
        }
    }

    /// What has to answer before the first snapshot comes.
    #[must_use]
    pub fn waits_for(&self) -> Option<&str> {
        match self {
            Self::Waiting { what } => Some(what),
            _ => None,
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

    /// The file in which the panel remembers where the user put its parts. It belongs to the user's
    /// state, and to nothing else. Without one they are as at first each time.
    fn layout_file(&self) -> Option<PathBuf> {
        None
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

    /// Look the machines up again now. Only when the user wants to see `everything` anew are those
    /// asked too that are left alone so that they can fall asleep.
    fn refresh(&self, everything: bool);

    /// What can be chosen for new machines and tasks. What the settings say comes first, and again
    /// with what takes longer to find out.
    ///
    /// # Errors
    ///
    /// * When it cannot be followed at all.
    fn subscribe_choices(&self) -> Result<Feed<Choices>, HostError>;

    /// What a machine would lose by this, one line each. Nothing when nothing is lost.
    fn losses(&self, machine: MachineKey, ending: Ending) -> HostFuture<Vec<String>>;

    /// What exists already and is replaced by this, or taken away for it. Nothing when
    /// nothing is. The panel asks for it before files are copied and settings are sent, and asks the
    /// user then.
    fn replaced(&self, command: Command) -> HostFuture<Replaced>;

    /// What its provider knows about the past of a machine.
    fn notes(&self, machine: MachineKey) -> HostFuture<Notes>;

    /// The credentials that were made for machines. This asks the running machines what they have.
    fn credentials(&self) -> HostFuture<Vec<Credential>>;

    /// Replace the credential of this kind, on the terminal, until the user comes back. It asks there
    /// before the old one is ended.
    fn replace_credential(&self, kind: String) -> HostFuture<Option<String>>;

    /// Give the credential of this kind that is in use to the machines that have an older one, on the
    /// terminal, until the user comes back.
    fn give_credential(&self, kind: String) -> HostFuture<Option<String>>;

    /// Do something. Returns what came of it. When something is lost by it that
    /// the panel did not know of, nobody agreed to that, and it must fail. It also fails once it is
    /// cancelled, unless it was done before.
    fn carry_out(
        &self,
        command: Command,
        progress: Progress,
        cancel: Cancel,
    ) -> HostFuture<Outcome>;

    /// Whether sessions can be shown beside the panel or in its place now.
    fn can_open(&self) -> bool {
        true
    }

    /// Show Bcode on the machine until the user comes back.
    fn open_machine(&self, machine: MachineKey) -> HostFuture<Option<String>>;

    /// Show the whole session until the user comes back.
    fn open_session(&self, session: SessionKey) -> HostFuture<Option<String>>;

    /// Show a shell on the machine until the user comes back.
    fn open_shell(&self, machine: MachineKey) -> HostFuture<Option<String>>;

    /// Show the sign-in of a provider, by its identifier, until the user comes back.
    fn sign_in(&self, provider: String) -> HostFuture<Option<String>>;

    /// Run a task beside the panel.
    fn spawn(&self, task: HostTask);

    /// Ask for the panel to be drawn.
    fn request_redraw(&self);

    /// Take what draws the panel. Hosts that ask their own application for it ignore this.
    fn connect_redraw(&self, redraw: Redraw) {
        drop(redraw);
    }
}

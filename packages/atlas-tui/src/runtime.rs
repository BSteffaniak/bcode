//! The terminal runtime: the BMUX program over the terminal, and the client runtime that runs
//! feeds, the Atlas data driver, plugin tasks and daemon actions.
//!
//! The BMUX runtime owns the terminal on the calling thread. Daemon work runs on a Tokio
//! runtime and reports back through the BMUX runtime's bounded admission: snapshots as keyed
//! latest values (a burst of streaming deltas coalesces into the newest snapshot), everything
//! else reliably.
//!
//! Daemon dormancy: the daemon stops itself when idle, whatever clients are attached. While the
//! client is dormant, the data driver holds its commands and plugin tasks wait, sending nothing;
//! feeds wait quietly for the daemon. Real work (a send) starts a daemon again, and everything
//! resumes on its own.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use bcode_atlas::client_source::ClientDataSource;
use bcode_atlas::coordinator::Command;
use bcode_atlas::driver::AtlasDriver;
use bcode_atlas::plugins::{ClientPluginHost, PluginLimits, PluginTask, run_task};
use bcode_client::{BcodeClient, DaemonPresence};
use bcode_session_models::{SessionId, SessionSummary};
use bcode_session_view::execute_session_view_action;
use bcode_session_view_models::{SessionViewAction, SessionViewActionOutcome};
use bmux_tui::geometry::{Rect, Size};
use bmux_tui::paint::PaintCx;
use bmux_tui::terminal::Terminal;
use bmux_tui_runtime::{
    MessageKey, PresentReport, Program, Runtime, RuntimeConfig, RuntimeEvent, RuntimeHandle,
    TerminalInput, TerminalPresenter, TimerId, Update,
};
use tokio::sync::mpsc;

use crate::app::{AppMessage, Atlas, Host, Outcome};
use crate::feed::{FeedCommand, FeedSink, FeedUpdate, run_feed};
use crate::keymap::AtlasKeymap;
use crate::panel::{Dispatch, PanelId};
use crate::world::World;

/// A message to the terminal program.
#[derive(Debug)]
pub enum Message {
    /// From the client runtime.
    App(AppMessage),
    /// Terminal input stopped.
    InputFailed(io::Error),
}

/// Timer of animation frames.
const FRAME_TIMER: &str = "atlas.frame";
/// Timer of the periodic tick (spinners, retries, refreshes).
const TICK_TIMER: &str = "atlas.tick";
/// Interval of the periodic tick.
const TICK: Duration = Duration::from_millis(400);

/// Runs panel feeds, data commands, plugin tasks and actions on the client runtime. Clones
/// share one host.
#[derive(Clone)]
pub struct ClientHost {
    inner: Arc<HostInner>,
}

struct HostInner {
    tasks: tokio::runtime::Handle,
    client: BcodeClient,
    /// Set once the terminal runtime exists; work started earlier has nowhere to report.
    handle: OnceLock<RuntimeHandle<Message>>,
    revive: Option<crate::feed::Revive>,
    feeds: Mutex<BTreeMap<PanelId, mpsc::UnboundedSender<FeedCommand>>>,
    driver: OnceLock<mpsc::UnboundedSender<Vec<Command>>>,
}

/// Longest wait for a revived daemon to take a request.
const REVIVE_WAIT: Duration = Duration::from_secs(20);
/// Pause between attempts to reach a reviving daemon.
const REVIVE_POLL: Duration = Duration::from_millis(250);

/// Whether `error` means no daemon answered at all, so nothing was sent.
fn unreachable_daemon(error: &bcode_client::ClientError) -> bool {
    matches!(
        error,
        bcode_client::ClientError::Transport(bcode_ipc::IpcTransportError::Io(error))
            if matches!(
                error.kind(),
                io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
            )
    )
}

/// Deliver `message`, reliably: without waiting when there is room, else from a task that
/// waits for capacity.
fn deliver(
    tasks: &tokio::runtime::Handle,
    handle: &RuntimeHandle<Message>,
    message: Message,
) -> bool {
    match handle.try_send(message) {
        Ok(()) => true,
        Err(bmux_tui_runtime::TrySendError::Full(message)) => {
            let handle = handle.clone();
            drop(tasks.spawn(async move {
                let _ = handle.send(message).await;
            }));
            true
        }
        Err(bmux_tui_runtime::TrySendError::Closed(_)) => false,
    }
}

fn dormant(client: &BcodeClient) -> bool {
    matches!(client.daemon_presence(), DaemonPresence::Dormant { .. })
}

/// Run `action`, starting the daemon again first when it went away while idle (a request that
/// never reached a daemon is safe to send again).
async fn execute(
    client: &BcodeClient,
    revive: Option<&crate::feed::Revive>,
    action: SessionViewAction,
) -> Result<SessionViewActionOutcome, bcode_client::ClientError> {
    let mut result = execute_session_view_action(client, action.clone()).await;
    if let (Err(error), Some(revive)) = (&result, revive)
        && unreachable_daemon(error)
    {
        revive().await;
        let deadline = tokio::time::Instant::now() + REVIVE_WAIT;
        loop {
            result = execute_session_view_action(client, action.clone()).await;
            match &result {
                Err(error)
                    if unreachable_daemon(error) && tokio::time::Instant::now() < deadline =>
                {
                    tokio::time::sleep(REVIVE_POLL).await;
                }
                _ => break,
            }
        }
    }
    result
}

/// Run a dispatch: a prepared send runs the managed envelope for a session with a managed
/// (external-harness) target and the ordinary submission otherwise.
async fn run_dispatch(
    client: &BcodeClient,
    revive: Option<&crate::feed::Revive>,
    dispatch: Dispatch,
) -> Result<(), bcode_client::ClientError> {
    let prepared = execute(client, revive, dispatch.action).await;
    let Some(native) = dispatch.native else {
        return prepared.map(|_| ());
    };
    match prepared {
        Ok(SessionViewActionOutcome::SubmissionPrepared {
            managed: Some(request),
        }) => execute(
            client,
            revive,
            SessionViewAction::SubmitManagedMessage { request },
        )
        .await
        .map(|_| ()),
        // No managed target, or a daemon that cannot prepare: the ordinary submission (which
        // itself refuses a managed session rather than running a model for it).
        Ok(_) | Err(_) => execute(client, revive, *native).await.map(|_| ()),
    }
}

impl ClientHost {
    /// A host running work for `client` on `tasks`.
    #[must_use]
    pub fn new(
        tasks: tokio::runtime::Handle,
        client: BcodeClient,
        revive: Option<crate::feed::Revive>,
    ) -> Self {
        Self {
            inner: Arc::new(HostInner {
                tasks,
                client,
                handle: OnceLock::new(),
                revive,
                feeds: Mutex::new(BTreeMap::new()),
                driver: OnceLock::new(),
            }),
        }
    }

    /// Report to `handle` from now on, and start the data driver.
    pub fn attach(&self, handle: RuntimeHandle<Message>) {
        let _ = self.inner.handle.set(handle.clone());
        let (sender, mut receiver) = mpsc::unbounded_channel::<Vec<Command>>();
        let _ = self.inner.driver.set(sender);
        let client = self.inner.client.clone();
        let tasks = self.inner.tasks.clone();
        drop(self.inner.tasks.spawn(async move {
            let mut driver = AtlasDriver::new(Arc::new(ClientDataSource::new(client.clone())));
            let mut held: Vec<Command> = Vec::new();
            loop {
                if dormant(&client) && driver.is_idle() {
                    // Send nothing while the daemon sleeps; hold commands until it is live.
                    tokio::select! {
                        () = client.daemon_live() => {}
                        batch = receiver.recv() => match batch {
                            Some(batch) => held.extend(batch),
                            None => return,
                        },
                    }
                    continue;
                }
                if !held.is_empty() {
                    driver.submit(std::mem::take(&mut held));
                }
                tokio::select! {
                    batch = receiver.recv() => match batch {
                        Some(batch) if dormant(&client) => held.extend(batch),
                        Some(batch) => driver.submit(batch),
                        None => return,
                    },
                    Some(completion) = driver.next(), if !driver.is_idle() => {
                        if !deliver(&tasks, &handle, Message::App(AppMessage::Completion(Box::new(completion)))) {
                            return;
                        }
                    }
                }
            }
        }));
    }

    /// Schedule the timer `id` at `at`.
    fn schedule(&self, id: &str, at: Instant) {
        if let Some(handle) = self.inner.handle.get() {
            handle.schedule_timer(TimerId::new(id), at);
        }
    }

    fn now(&self) -> Instant {
        self.inner
            .handle
            .get()
            .map_or_else(Instant::now, RuntimeHandle::now)
    }
}

impl Host for ClientHost {
    fn dispatch(&self, panel: PanelId, dispatch: Dispatch) {
        let Some(handle) = self.inner.handle.get().cloned() else {
            return;
        };
        let client = dispatch.adapter.clone().map_or_else(
            || self.inner.client.clone(),
            |adapter| self.inner.client.clone().with_interaction_adapter(adapter),
        );
        let tasks = self.inner.tasks.clone();
        let label = dispatch.label;
        let revive = self.inner.revive.clone();
        drop(self.inner.tasks.spawn(async move {
            let result = run_dispatch(&client, revive.as_ref(), dispatch).await;
            let error = result.err().map(|error| error.to_string());
            deliver(
                &tasks,
                &handle,
                Message::App(AppMessage::Settled {
                    panel,
                    label,
                    error,
                }),
            );
        }));
    }

    fn feed(&self, panel: PanelId, command: FeedCommand) {
        if let Some(feed) = self
            .inner
            .feeds
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&panel)
        {
            let _ = feed.send(command);
        }
    }

    fn follow(&self, panel: PanelId, session_id: SessionId) {
        let Some(handle) = self.inner.handle.get().cloned() else {
            return;
        };
        let (commands, receiver) = mpsc::unbounded_channel();
        self.inner
            .feeds
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(panel, commands);
        let tasks = self.inner.tasks.clone();
        let key = MessageKey::new(format!("atlas.feed.{}.snapshot", panel.0));
        let sink: FeedSink = Arc::new(move |update| {
            let snapshot = matches!(update, FeedUpdate::Snapshot(_));
            let message = Message::App(AppMessage::Feed { panel, update });
            if snapshot {
                handle.send_latest(key.clone(), message).is_ok()
            } else {
                deliver(&tasks, &handle, message)
            }
        });
        drop(self.inner.tasks.spawn(run_feed(
            self.inner.client.clone(),
            session_id,
            receiver,
            sink,
        )));
    }

    fn unfollow(&self, panel: PanelId) {
        // Dropping the command channel ends the feed.
        self.inner
            .feeds
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&panel);
    }

    fn submit(&self, commands: Vec<Command>) {
        if let Some(driver) = self.inner.driver.get() {
            let _ = driver.send(commands);
        }
    }

    fn plugin_tasks(&self, tasks: Vec<PluginTask>) {
        let Some(handle) = self.inner.handle.get().cloned() else {
            return;
        };
        for task in tasks {
            let client = self.inner.client.clone();
            let handle = handle.clone();
            let runtime = self.inner.tasks.clone();
            drop(self.inner.tasks.spawn(async move {
                if dormant(&client) {
                    client.daemon_live().await;
                }
                let host = ClientPluginHost::new(client);
                let completion = run_task(&host, task, PluginLimits::default()).await;
                deliver(
                    &runtime,
                    &handle,
                    Message::App(AppMessage::Plugin(Box::new(completion))),
                );
            }));
        }
    }
}

struct AtlasProgram {
    atlas: Atlas<ClientHost>,
}

impl AtlasProgram {
    fn render(&mut self, cx: &mut PaintCx<'_, '_>) {
        let area = cx.area();
        self.atlas
            .render(cx, Rect::new(0, 0, area.width, area.height));
    }

    fn finish(&self, outcome: Outcome) -> Update<Message> {
        if let Some(at) = outcome.next_frame {
            self.atlas.host().schedule(FRAME_TIMER, at);
        }
        if outcome.quit {
            Update::exit()
        } else if outcome.redraw {
            Update::redraw()
        } else {
            Update::none()
        }
    }
}

impl Program for AtlasProgram {
    type Message = Message;
    type Error = io::Error;

    fn update(&mut self, event: RuntimeEvent<Message>) -> io::Result<Update<Message>> {
        let now = self.atlas.host().now();
        let outcome = match event {
            RuntimeEvent::Message(Message::InputFailed(error)) => return Err(error),
            RuntimeEvent::Message(Message::App(message)) => self.atlas.handle_message(message),
            RuntimeEvent::Terminal(event) => self.atlas.handle_event(&event, now),
            RuntimeEvent::Timer(timer) if timer.as_str() == FRAME_TIMER => self.atlas.frame(now),
            RuntimeEvent::Timer(timer) if timer.as_str() == TICK_TIMER => {
                self.atlas.host().schedule(TICK_TIMER, now + TICK);
                self.atlas.tick(now)
            }
            RuntimeEvent::Timer(_) => Outcome::default(),
        };
        Ok(self.finish(outcome))
    }

    fn presentation_committed(&mut self, _report: PresentReport) -> Update<Message> {
        let outcome = self.atlas.request_pages();
        self.finish(outcome)
    }
}

/// What Atlas opens.
pub struct Launch {
    /// The client of the daemon.
    pub client: BcodeClient,
    /// The session to open snapped.
    pub session_id: SessionId,
    /// Its catalog row, when known.
    pub summary: Option<SessionSummary>,
    /// Keys.
    pub keymap: AtlasKeymap,
    /// Starts the daemon again when it went away while idle.
    pub revive: Option<crate::feed::Revive>,
    /// The world (view state and catalog scope).
    pub world: World,
    /// Where view state is saved.
    pub state_path: Option<std::path::PathBuf>,
}

/// Run Atlas on `writer` (a terminal of `size`) until the user quits.
///
/// # Errors
/// Terminal, input and presentation failures.
// The BMUX runtime runs on one thread: nothing here crosses threads.
#[allow(clippy::future_not_send)]
pub async fn run_terminal(
    writer: &mut impl Write,
    size: Size,
    tasks: tokio::runtime::Handle,
    launch: Launch,
) -> io::Result<()> {
    let host = ClientHost::new(tasks, launch.client, launch.revive);
    let mut atlas = Atlas::new(host.clone(), launch.keymap, launch.world, Instant::now())
        .with_state_path(launch.state_path);
    let _ = atlas.open(launch.session_id, launch.summary);
    let terminal = Terminal::new(writer, Rect::new(0, 0, size.width, size.height));
    let presenter = TerminalPresenter::new(terminal, AtlasProgram::render);
    let (runtime, handle) =
        Runtime::new(AtlasProgram { atlas }, presenter, RuntimeConfig::default());
    host.attach(handle.clone());
    host.schedule(TICK_TIMER, Instant::now() + TICK);
    let mut input = TerminalInput::start::<AtlasProgram>(handle, Message::InputFailed);
    let result = runtime.run().await;
    input.shutdown().await;
    match result {
        Ok(_) => Ok(()),
        Err(
            bmux_tui_runtime::RuntimeError::Program { error, .. }
            | bmux_tui_runtime::RuntimeError::Presenter { error, .. },
        ) => Err(error),
    }
}

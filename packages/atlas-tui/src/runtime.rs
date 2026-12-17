//! The terminal runtime: the BMUX program over the terminal, and the client runtime that runs
//! feeds and daemon actions.
//!
//! The BMUX runtime owns the terminal on the calling thread. Daemon work runs on a Tokio
//! runtime and reports back through the BMUX runtime's bounded admission: snapshots as keyed
//! latest values (a burst of streaming deltas coalesces into the newest snapshot), everything
//! else reliably.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::sync::{Arc, Mutex, OnceLock};

use bcode_client::BcodeClient;
use bcode_session_models::SessionId;
use bcode_session_view::execute_session_view_action;
use bmux_tui::geometry::{Rect, Size};
use bmux_tui::paint::PaintCx;
use bmux_tui::terminal::Terminal;
use bmux_tui_runtime::{
    MessageKey, PresentReport, Program, Runtime, RuntimeConfig, RuntimeEvent, RuntimeHandle,
    TerminalInput, TerminalPresenter, Update,
};
use tokio::sync::mpsc;

use crate::app::{AppMessage, Atlas, Host};
use crate::feed::{FeedCommand, FeedSink, FeedUpdate, run_feed};
use crate::keymap::AtlasKeymap;
use crate::panel::{Dispatch, PanelId};

/// A message to the terminal program.
#[derive(Debug)]
pub enum Message {
    /// From the client runtime.
    App(AppMessage),
    /// Terminal input stopped.
    InputFailed(io::Error),
}

/// Runs panel feeds and actions on the client runtime. Clones share one host.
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
}

/// Longest wait for a revived daemon to take a request.
const REVIVE_WAIT: std::time::Duration = std::time::Duration::from_secs(20);
/// Pause between attempts to reach a reviving daemon.
const REVIVE_POLL: std::time::Duration = std::time::Duration::from_millis(250);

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
            }),
        }
    }

    /// Report to `handle` from now on.
    pub fn attach(&self, handle: RuntimeHandle<Message>) {
        let _ = self.inner.handle.set(handle);
    }

    /// Start following `session_id` for `panel`.
    pub fn follow(&self, panel: PanelId, session_id: SessionId) {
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
}

impl Host for ClientHost {
    fn dispatch(&self, panel: PanelId, dispatch: Dispatch) {
        let Some(handle) = self.inner.handle.get().cloned() else {
            return;
        };
        let client = dispatch.adapter.map_or_else(
            || self.inner.client.clone(),
            |adapter| self.inner.client.clone().with_interaction_adapter(adapter),
        );
        let tasks = self.inner.tasks.clone();
        let label = dispatch.label;
        let revive = self.inner.revive.clone();
        drop(self.inner.tasks.spawn(async move {
            let mut result = execute_session_view_action(&client, dispatch.action.clone()).await;
            // A request that never reached a daemon (it stopped while idle) is safe to send
            // again once the daemon is started.
            if let (Err(error), Some(revive)) = (&result, revive)
                && unreachable_daemon(error)
            {
                revive().await;
                let deadline = tokio::time::Instant::now() + REVIVE_WAIT;
                loop {
                    result = execute_session_view_action(&client, dispatch.action.clone()).await;
                    match &result {
                        Err(error)
                            if unreachable_daemon(error)
                                && tokio::time::Instant::now() < deadline =>
                        {
                            tokio::time::sleep(REVIVE_POLL).await;
                        }
                        _ => break,
                    }
                }
            }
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
}

const fn update(outcome: crate::app::Outcome) -> Update<Message> {
    if outcome.quit {
        Update::exit()
    } else if outcome.redraw {
        Update::redraw()
    } else {
        Update::none()
    }
}

impl Program for AtlasProgram {
    type Message = Message;
    type Error = io::Error;

    fn update(&mut self, event: RuntimeEvent<Message>) -> io::Result<Update<Message>> {
        match event {
            RuntimeEvent::Message(Message::InputFailed(error)) => Err(error),
            RuntimeEvent::Message(Message::App(message)) => {
                Ok(update(self.atlas.handle_message(message)))
            }
            RuntimeEvent::Terminal(event) => Ok(update(self.atlas.handle_event(&event))),
            RuntimeEvent::Timer(_) => Ok(Update::none()),
        }
    }

    fn presentation_committed(&mut self, _report: PresentReport) -> Update<Message> {
        update(self.atlas.request_pages())
    }
}

/// Run Atlas on `writer` (a terminal of `size`) for `session_id` until the user quits.
///
/// # Errors
/// Terminal, input and presentation failures.
// The BMUX runtime runs on one thread: nothing here crosses threads.
#[allow(clippy::future_not_send)]
pub async fn run_terminal(
    writer: &mut impl Write,
    size: Size,
    tasks: tokio::runtime::Handle,
    client: BcodeClient,
    session_id: SessionId,
    keymap: AtlasKeymap,
    revive: Option<crate::feed::Revive>,
) -> io::Result<()> {
    let host = ClientHost::new(tasks, client, revive);
    let mut atlas = Atlas::new(host.clone(), keymap);
    let panel = atlas.open(session_id);
    let terminal = Terminal::new(writer, Rect::new(0, 0, size.width, size.height));
    let presenter = TerminalPresenter::new(terminal, AtlasProgram::render);
    let (runtime, handle) =
        Runtime::new(AtlasProgram { atlas }, presenter, RuntimeConfig::default());
    host.attach(handle.clone());
    host.follow(panel, session_id);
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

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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use bcode_atlas::client_source::ClientDataSource;
use bcode_atlas::coordinator::Command;
use bcode_atlas::driver::AtlasDriver;
use bcode_atlas::plugins::{ClientPluginHost, PluginLimits, PluginTask, run_task};
use bcode_client::{BcodeClient, DaemonPresence, SessionSubscriptions};
use bcode_plugin_models::tui_visual::{RenderTuiVisualRequest, SerializedTuiRow};
use bcode_session_models::{
    MAX_HOSTED_OBSERVATION_UPDATES, SESSION_OBSERVATION_SCHEMA_VERSION, SessionCatalogQuery,
    SessionDiscoveryScope, SessionId, SessionObservationRequest, SessionSubscriptionBudgets,
    SessionSubscriptionTier, SessionSummary,
};
use bcode_session_view::execute_session_view_action;
use bcode_session_view::follow::{
    SessionViewFollowUpdate, SessionViewSink, follow_session_view_subscribed,
};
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
use crate::feed::{FeedCommand, FeedSink, FeedUpdate, NOT_PAGEABLE, refuse_older_while, run_feed};
use crate::keymap::AtlasKeymap;
use crate::panel::{Dispatch, PanelId};
use crate::visuals::VisualRequest;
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
    source: ClientDataSource,
    /// The multiplexed connection condensed panels follow their windows on; reopened after
    /// a daemon restart.
    windows: tokio::sync::Mutex<Option<Arc<SessionSubscriptions>>>,
    window_budget: u16,
}

/// Projection items a condensed panel's window holds.
const CONDENSED_ITEMS: usize = 48;
/// Largest snapshot of a condensed panel's window, within the window class's ceiling.
const CONDENSED_BYTES: usize = 192 * 1024;

/// The multiplexed window connection, opened (again) when there is none.
// The slot stays locked while a connection opens, so concurrent follows share one.
#[allow(clippy::significant_drop_tightening)]
async fn window_subscriptions(
    inner: &HostInner,
) -> Result<Arc<SessionSubscriptions>, bcode_client::ClientError> {
    let mut slot = inner.windows.lock().await;
    if let Some(current) = slot.as_ref().filter(|current| !current.is_closed()) {
        return Ok(Arc::clone(current));
    }
    let opened = Arc::new(
        inner
            .client
            .open_session_subscriptions(SessionSubscriptionBudgets {
                live: 0,
                windows: inner.window_budget,
                activity: 0,
                plugins: 0,
            })
            .await?,
    );
    *slot = Some(Arc::clone(&opened));
    Ok(opened)
}

/// Forwards a subscribed window follow's snapshots to a panel, until the panel is no longer
/// followed.
struct WindowSink {
    sink: FeedSink,
    /// Set once the panel's command channel closed.
    closed: Arc<AtomicBool>,
    disconnected: Option<String>,
}

impl SessionViewSink for WindowSink {
    fn deliver(
        &mut self,
        update: SessionViewFollowUpdate,
    ) -> impl std::future::Future<Output = bool> + Send {
        let delivered = match update {
            SessionViewFollowUpdate::Snapshot(snapshot) => {
                (self.sink)(FeedUpdate::Snapshot(snapshot))
            }
            SessionViewFollowUpdate::Disconnected { message, .. } => {
                self.disconnected = Some(message);
                true
            }
        };
        std::future::ready(delivered)
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }
}

/// Follow `session_id`'s latest window (a condensed panel) until `commands` closes or its first
/// subscription fails. The window cannot page: a request for older history is answered with why.
async fn follow_window(
    inner: Arc<HostInner>,
    session_id: SessionId,
    mut commands: mpsc::UnboundedReceiver<FeedCommand>,
    sink: FeedSink,
) {
    let closed = Arc::new(AtomicBool::new(false));
    let window = follow_latest_window(
        inner,
        session_id,
        WindowSink {
            sink: Arc::clone(&sink),
            closed: Arc::clone(&closed),
            disconnected: None,
        },
    );
    answer_window_commands(&mut commands, &sink, &closed, Box::pin(window)).await;
}

/// Run `window` while answering its panel's `commands`; `closed` tells it that they ended.
async fn answer_window_commands(
    commands: &mut mpsc::UnboundedReceiver<FeedCommand>,
    sink: &FeedSink,
    closed: &AtomicBool,
    window: impl Future<Output = ()>,
) {
    tokio::pin!(window);
    if refuse_older_while(commands, sink, NOT_PAGEABLE, &mut window)
        .await
        .is_none()
    {
        // The window unsubscribes when it notices.
        closed.store(true, Ordering::Relaxed);
        window.await;
    }
}

/// Follow `session_id`'s latest window on the multiplexed connection, resubscribing on a fresh
/// connection after the daemon restarts.
async fn follow_latest_window(inner: Arc<HostInner>, session_id: SessionId, mut sink: WindowSink) {
    let mut window = crate::feed::latest_window(CONDENSED_ITEMS);
    window.limits.max_bytes = CONDENSED_BYTES;
    let request = SessionObservationRequest {
        schema_version: SESSION_OBSERVATION_SCHEMA_VERSION,
        session_id,
        window,
        max_updates: MAX_HOSTED_OBSERVATION_UPDATES,
        max_snapshot_bytes: CONDENSED_BYTES,
    };
    let mut first = true;
    loop {
        if sink.is_closed() {
            return;
        }
        let subscriptions = match window_subscriptions(&inner).await {
            Ok(subscriptions) => subscriptions,
            Err(error) => {
                if first && !dormant(&inner.client) {
                    let _ = (sink.sink)(FeedUpdate::Failed {
                        message: error.to_string(),
                    });
                    return;
                }
                inner.client.daemon_live().await;
                tokio::time::sleep(Duration::from_millis(500)).await;
                continue;
            }
        };
        sink.disconnected = None;
        follow_session_view_subscribed(
            &inner.client,
            &subscriptions,
            SessionSubscriptionTier::Window,
            request.clone(),
            &mut sink,
        )
        .await;
        let Some(message) = sink.disconnected.take() else {
            return;
        };
        if first && !subscriptions.is_closed() && !dormant(&inner.client) {
            // The first subscription was refused (a budget or an unknown session).
            let _ = (sink.sink)(FeedUpdate::Failed { message });
            return;
        }
        first = false;
        // The connection went away (the daemon stopped while idle, or restarted): wait
        // quietly, then subscribe again on a new connection.
        if !(sink.sink)(FeedUpdate::Dormant(true)) {
            return;
        }
        tokio::select! {
            () = inner.client.daemon_live() => {}
            () = async {
                while !sink.is_closed() {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            } => return,
        }
        if !(sink.sink)(FeedUpdate::Dormant(false)) {
            return;
        }
    }
}

/// Forwards a window's snapshots to a panel whose live feed is still attaching, until the live
/// feed delivers its own (or ends). Failures stay silent: the live feed reports its own.
struct PreviewSink {
    sink: FeedSink,
    /// Set (under the lock) once the live feed delivered a snapshot.
    attached: Arc<Mutex<bool>>,
    /// The live feed's command channel; closed once the live feed has ended.
    feed: Option<mpsc::UnboundedSender<FeedCommand>>,
}

impl PreviewSink {
    fn attached(&self) -> bool {
        *self
            .attached
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl SessionViewSink for PreviewSink {
    fn deliver(
        &mut self,
        update: SessionViewFollowUpdate,
    ) -> impl std::future::Future<Output = bool> + Send {
        let delivered = match update {
            SessionViewFollowUpdate::Snapshot(snapshot) => {
                // Checked and sent under the lock, so no preview lands after the live feed's
                // first snapshot.
                let attached = self
                    .attached
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                !*attached && (self.sink)(FeedUpdate::Snapshot(snapshot))
            }
            SessionViewFollowUpdate::Disconnected { .. } => false,
        };
        std::future::ready(delivered)
    }

    fn is_closed(&self) -> bool {
        self.attached()
            || self
                .feed
                .as_ref()
                .is_none_or(mpsc::UnboundedSender::is_closed)
    }
}

/// Show `session_id`'s latest window from the multiplexed connection until its live feed
/// attaches. Without a free window subscription there is no preview, only the live attach.
async fn preview_window(inner: Arc<HostInner>, session_id: SessionId, mut sink: PreviewSink) {
    let Ok(subscriptions) = window_subscriptions(&inner).await else {
        return;
    };
    if sink.is_closed() {
        return;
    }
    let mut window = crate::feed::latest_window(CONDENSED_ITEMS);
    window.limits.max_bytes = CONDENSED_BYTES;
    let request = SessionObservationRequest {
        schema_version: SESSION_OBSERVATION_SCHEMA_VERSION,
        session_id,
        window,
        max_updates: MAX_HOSTED_OBSERVATION_UPDATES,
        max_snapshot_bytes: CONDENSED_BYTES,
    };
    follow_session_view_subscribed(
        &inner.client,
        &subscriptions,
        SessionSubscriptionTier::Window,
        request,
        &mut sink,
    )
    .await;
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

/// Whether the daemon did what was asked. It answers a permission decision or an answer it does
/// not accept without an error (and without a reason): say what that means.
fn accepted(outcome: &SessionViewActionOutcome) -> Result<(), String> {
    match outcome {
        SessionViewActionOutcome::PermissionResolved { resolved: false }
        | SessionViewActionOutcome::PermissionBatchResolved { resolved_count: 0 } => Err(
            "the server refused it: the request is no longer pending, or it does not offer \
             this choice"
                .to_owned(),
        ),
        SessionViewActionOutcome::InteractionResolved { resolved: false } => {
            Err("the server refused it: the question is no longer pending".to_owned())
        }
        _ => Ok(()),
    }
}

/// Run a dispatch: a prepared send runs the managed envelope for a session with a managed
/// (external-harness) target and the ordinary submission otherwise.
///
/// # Errors
/// * The daemon cannot be reached or rejects the request.
/// * The daemon did not accept the permission decision or the answer.
pub async fn run_dispatch(
    client: &BcodeClient,
    revive: Option<&crate::feed::Revive>,
    dispatch: Dispatch,
) -> Result<(), String> {
    let prepared = execute(client, revive, dispatch.action).await;
    let Some(native) = dispatch.native else {
        return accepted(&prepared.map_err(|error| error.to_string())?);
    };
    let sent = match prepared {
        Ok(SessionViewActionOutcome::SubmissionPrepared {
            managed: Some(request),
        }) => {
            execute(
                client,
                revive,
                SessionViewAction::SubmitManagedMessage { request },
            )
            .await
        }
        // No managed target, or a daemon that cannot prepare: the ordinary submission (which
        // itself refuses a managed session rather than running a model for it).
        Ok(_) | Err(_) => execute(client, revive, *native).await,
    };
    sent.map(|_| ()).map_err(|error| error.to_string())
}

impl ClientHost {
    /// A host running work for the client of `source` on `tasks`.
    #[must_use]
    pub fn new(
        tasks: tokio::runtime::Handle,
        source: ClientDataSource,
        windows: Option<SessionSubscriptions>,
        window_budget: u16,
        revive: Option<crate::feed::Revive>,
    ) -> Self {
        Self {
            inner: Arc::new(HostInner {
                tasks,
                client: source.client().clone(),
                handle: OnceLock::new(),
                revive,
                feeds: Mutex::new(BTreeMap::new()),
                driver: OnceLock::new(),
                source,
                windows: tokio::sync::Mutex::new(windows.map(Arc::new)),
                window_budget,
            }),
        }
    }

    /// Report to `handle` from now on, and start the data driver and the plugin
    /// notification subscription. [`Host`] requests for daemon work made before this are
    /// dropped.
    pub fn attach(&self, handle: RuntimeHandle<Message>) {
        let _ = self.inner.handle.set(handle.clone());
        self.subscribe_plugins(handle.clone());
        let (sender, mut receiver) = mpsc::unbounded_channel::<Vec<Command>>();
        let _ = self.inner.driver.set(sender);
        let client = self.inner.client.clone();
        let tasks = self.inner.tasks.clone();
        let source = self.inner.source.clone();
        drop(self.inner.tasks.spawn(async move {
            let mut driver = AtlasDriver::new(Arc::new(source.clone()));
            let mut held: Vec<Command> = Vec::new();
            loop {
                if dormant(&client) && driver.is_idle() {
                    // Send nothing while the daemon sleeps; hold commands until it is live.
                    tokio::select! {
                        () = client.daemon_live() => {
                            // The idle stop closed the multiplexed connection: negotiate it
                            // again, so activity and glances regain their granted budgets.
                            source.restore_multiplexed().await;
                        }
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

    /// Keep one plugin notification subscription open: forward every pushed snapshot, report
    /// each loss once, and subscribe again after the retry interval. Plugins are never polled.
    fn subscribe_plugins(&self, handle: RuntimeHandle<Message>) {
        let client = self.inner.client.clone();
        let tasks = self.inner.tasks.clone();
        drop(self.inner.tasks.spawn(async move {
            use bcode_atlas::plugins::AtlasPluginHost as _;
            use futures::StreamExt as _;
            let host = ClientPluginHost::new(client.clone());
            let retry = Duration::from_millis(PluginLimits::default().retry_after_ms);
            let mut subscribed = false;
            loop {
                if dormant(&client) {
                    client.daemon_live().await;
                }
                if let Ok(mut snapshots) = host.subscribe().await {
                    while let Some(snapshot) = snapshots.next().await {
                        subscribed = true;
                        let message = AppMessage::PluginNotifications(Box::new(snapshot));
                        if !deliver(&tasks, &handle, Message::App(message)) {
                            return;
                        }
                    }
                }
                if std::mem::take(&mut subscribed)
                    && !deliver(
                        &tasks,
                        &handle,
                        Message::App(AppMessage::PluginNotificationsLost),
                    )
                {
                    return;
                }
                tokio::time::sleep(retry).await;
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
        let request = dispatch.request.clone();
        let revive = self.inner.revive.clone();
        drop(self.inner.tasks.spawn(async move {
            let error = run_dispatch(&client, revive.as_ref(), dispatch).await.err();
            deliver(
                &tasks,
                &handle,
                Message::App(AppMessage::Settled {
                    panel,
                    label,
                    request,
                    error,
                }),
            );
        }));
    }

    fn feed(&self, panel: PanelId, command: FeedCommand) {
        let sent = self
            .inner
            .feeds
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&panel)
            .is_some_and(|feed| feed.send(command).is_ok());
        // A feed that ended answers nothing: the request must not stay open.
        if !sent
            && command == FeedCommand::LoadOlder
            && let Some(handle) = self.inner.handle.get()
        {
            let update = FeedUpdate::PageSettled {
                error: Some("the session is not attached".to_owned()),
            };
            let message = Message::App(AppMessage::Feed { panel, update });
            deliver(&self.inner.tasks, handle, message);
        }
    }

    fn follow(&self, panel: PanelId, session_id: SessionId, live: bool) {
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
        let requested = Instant::now();
        let first = AtomicBool::new(true);
        let sink: FeedSink = Arc::new(move |update| {
            let snapshot = matches!(update, FeedUpdate::Snapshot(_));
            if snapshot && first.swap(false, Ordering::Relaxed) {
                tracing::debug!(
                    target: "bcode_atlas_tui::attach",
                    %session_id,
                    live,
                    elapsed_us = requested.elapsed().as_micros(),
                    "first snapshot of a followed panel"
                );
            }
            let message = Message::App(AppMessage::Feed { panel, update });
            if snapshot {
                handle.send_latest(key.clone(), message).is_ok()
            } else {
                deliver(&tasks, &handle, message)
            }
        });
        if live {
            // Attaching a live feed activates the session in the daemon, which can take
            // seconds for a large or cold session. A non-owning window shows the panel
            // meanwhile, until the live feed's first snapshot replaces it.
            let attached = Arc::new(Mutex::new(false));
            let live_sink: FeedSink = {
                let attached = Arc::clone(&attached);
                let sink = Arc::clone(&sink);
                Arc::new(move |update| {
                    // Set and sent under the lock (see `PreviewSink::deliver`).
                    let mut attached = attached
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if matches!(update, FeedUpdate::Snapshot(_)) {
                        *attached = true;
                    }
                    let delivered = sink(update);
                    drop(attached);
                    delivered
                })
            };
            drop(
                self.inner.tasks.spawn(preview_window(
                    Arc::clone(&self.inner),
                    session_id,
                    PreviewSink {
                        sink,
                        attached,
                        feed: self
                            .inner
                            .feeds
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .get(&panel)
                            .cloned(),
                    },
                )),
            );
            drop(self.inner.tasks.spawn(run_feed(
                self.inner.client.clone(),
                session_id,
                receiver,
                live_sink,
            )));
        } else {
            drop(self.inner.tasks.spawn(follow_window(
                Arc::clone(&self.inner),
                session_id,
                receiver,
                sink,
            )));
        }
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

    fn copy(&self, text: String) {
        let channels = crate::copy::channels(
            text.len(),
            crate::copy::is_local(|name| std::env::var(name).ok()),
        );
        if channels.terminal {
            Self::write_clipboard(&text);
        }
        let Some(handle) = self.inner.handle.get().cloned() else {
            return;
        };
        let runtime = self.inner.tasks.clone();
        drop(self.inner.tasks.spawn_blocking(move || {
            let system = channels.system && bmux_clipboard::copy_text(&text).is_ok();
            let copied = crate::copy::finish(&text, channels, system, &std::env::temp_dir());
            deliver(&runtime, &handle, Message::App(AppMessage::Copied(copied)));
        }));
    }

    fn search_sessions(
        &self,
        serial: u64,
        scope: SessionDiscoveryScope,
        text: String,
        limit: usize,
    ) {
        let Some(handle) = self.inner.handle.get().cloned() else {
            return;
        };
        let client = self.inner.client.clone();
        let runtime = self.inner.tasks.clone();
        drop(self.inner.tasks.spawn(async move {
            if dormant(&client) {
                client.daemon_live().await;
            }
            let query = SessionCatalogQuery {
                text: Some(text),
                origin: None,
            };
            let result = client
                .list_sessions_page_with_scope(scope, query, None, limit)
                .await
                .map(|page| page.sessions)
                .map_err(|error| error.to_string());
            deliver(
                &runtime,
                &handle,
                Message::App(AppMessage::SearchResults { serial, result }),
            );
        }));
    }

    fn resolve_session(&self, session: SessionId) {
        let Some(handle) = self.inner.handle.get().cloned() else {
            return;
        };
        let client = self.inner.client.clone();
        let runtime = self.inner.tasks.clone();
        drop(self.inner.tasks.spawn(async move {
            if dormant(&client) {
                client.daemon_live().await;
            }
            let result = client
                .session_summary(session)
                .await
                .map(Box::new)
                .map_err(|error| error.to_string());
            deliver(
                &runtime,
                &handle,
                Message::App(AppMessage::Resolved { session, result }),
            );
        }));
    }

    fn render_visual(&self, request: VisualRequest) {
        let Some(handle) = self.inner.handle.get().cloned() else {
            return;
        };
        let client = self.inner.client.clone();
        let runtime = self.inner.tasks.clone();
        drop(self.inner.tasks.spawn(async move {
            if dormant(&client) {
                client.daemon_live().await;
            }
            let VisualRequest {
                node,
                revision,
                request,
            } = request;
            let result = render_visual(&client, &node.plugin, &request).await;
            deliver(
                &runtime,
                &handle,
                Message::App(AppMessage::Visual {
                    node,
                    revision,
                    result,
                }),
            );
        }));
    }
}

impl ClientHost {
    /// Ask the terminal to put `text` on the clipboard (OSC 52), between frames.
    fn write_clipboard(text: &str) {
        if let Some(sequence) = bmux_tui::clipboard::osc52_copy(text) {
            let mut out = io::stdout();
            let _ = out.write_all(&sequence);
            let _ = out.flush();
        }
    }
}

/// How long a visual adapter may take before its node falls back to the generic presentation.
const VISUAL_TIMEOUT: Duration = Duration::from_secs(5);

/// Invoke the producing plugin's `tui-visual-adapter/v1` `render` with `request`.
async fn render_visual(
    client: &BcodeClient,
    plugin: &str,
    request: &RenderTuiVisualRequest,
) -> Result<Vec<SerializedTuiRow>, String> {
    let render =
        bcode_plugin_sdk::tui_visual::render_request(request).map_err(|error| error.to_string())?;
    let call = client.invoke_plugin_service(
        plugin.to_owned(),
        render.interface_id,
        render.operation,
        render.payload,
    );
    let response = tokio::time::timeout(VISUAL_TIMEOUT, call)
        .await
        .map_err(|_| "visual adapter timed out".to_owned())?
        .map_err(|error| error.to_string())?;
    if let Some(error) = response.error {
        return Err(format!("{}: {}", error.code, error.message));
    }
    crate::visuals::decode(&response.payload)
}

struct AtlasProgram {
    atlas: Atlas<ClientHost>,
}

impl AtlasProgram {
    fn render(&mut self, cx: &mut PaintCx<'_, '_>) {
        let area = cx.area();
        self.atlas
            .render(cx, Rect::new(0, 0, area.width, area.height));
        // A crossfade started by this paint, or a camera re-aimed by it, needs the frames
        // that finish it.
        if self.atlas.animating() {
            let host = self.atlas.host();
            host.schedule(FRAME_TIMER, host.now() + crate::app::FRAME);
        }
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
        let now = self.atlas.host().now();
        let outcome = self.atlas.frame_committed(now);
        self.finish(outcome)
    }
}

/// What Atlas opens.
pub struct Launch {
    /// The data source, negotiated.
    pub source: ClientDataSource,
    /// The multiplexed connection condensed windows follow on, when it opened.
    pub windows: Option<SessionSubscriptions>,
    /// Condensed windows requested per connection.
    pub window_budget: u16,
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
/// The caller enters and restores the terminal's mode. Clipboard sequences go to standard
/// output, not to `writer`.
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
    let host = ClientHost::new(
        tasks,
        launch.source,
        launch.windows,
        launch.window_budget,
        launch.revive,
    );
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_decision_or_answer_is_an_error() {
        use SessionViewActionOutcome as Outcome;
        for refused in [
            Outcome::PermissionResolved { resolved: false },
            Outcome::PermissionBatchResolved { resolved_count: 0 },
            Outcome::InteractionResolved { resolved: false },
        ] {
            assert!(accepted(&refused).is_err(), "{refused:?}");
        }
        for done in [
            Outcome::PermissionResolved { resolved: true },
            Outcome::PermissionBatchResolved { resolved_count: 2 },
            Outcome::InteractionResolved { resolved: true },
        ] {
            assert_eq!(accepted(&done), Ok(()));
        }
    }

    #[tokio::test]
    async fn a_condensed_window_answers_requests_for_older_history() {
        let (settled, mut answers) = mpsc::unbounded_channel();
        let sink: FeedSink = Arc::new(move |update| settled.send(update).is_ok());
        let (sender, mut commands) = mpsc::unbounded_channel();
        let closed = AtomicBool::new(false);
        let window = async {
            while !closed.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let panel = async {
            for _ in 0..2 {
                sender.send(FeedCommand::LoadOlder).expect("followed");
                assert_eq!(
                    answers.recv().await,
                    Some(FeedUpdate::PageSettled {
                        error: Some(NOT_PAGEABLE.to_owned())
                    })
                );
            }
            drop(sender);
        };
        // The window ends by itself once the panel is gone.
        tokio::join!(
            answer_window_commands(&mut commands, &sink, &closed, window),
            panel
        );
    }
}

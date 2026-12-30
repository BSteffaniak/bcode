//! Following one session's semantic view with a pageable resident window.
//!
//! A feed attaches to a session's bounded projection window, builds a `SessionView` through the
//! window operations (so older pages can be spliced in without replaying resident events),
//! applies live events, and emits each changed snapshot. It runs on the client runtime; the
//! terminal side only receives snapshots and sends [`FeedCommand`]s.
//!
//! Paging and trimming keep the resident window bounded: [`FeedCommand::LoadOlder`] prepends one
//! page of complete older turns (falling back to a larger latest window when the page cannot be
//! spliced on in isolation), and [`FeedCommand::Trim`] evicts items before the newest ones, even
//! partway through a turn, while the reader follows the tail. The tail always stays attached to
//! live delivery, so no newer page is ever missing.

use std::sync::Arc;
use std::time::Duration;

use bcode_client::{BcodeClient, ClientConnection, ClientError};
use bcode_ipc::Event as BcodeEvent;
use bcode_session_models::{
    ProjectionWindowAnchor, ProjectionWindowDirection, ProjectionWindowLimits,
    ProjectionWindowRequest, ProjectionWindowTarget, SessionEventKind, SessionId,
    SessionProjectionKind,
};
use bcode_session_view::SessionView;
use bcode_session_view::follow::{NativeRequests, load_pending_interactions, permission_views};
use bcode_session_view::window_ops::WindowOpError;
use bcode_session_view_models::{
    ReasoningPresentationPolicy, SessionConnectionViewStatus, SessionViewSnapshot,
    TranscriptViewItemKind,
};
use tokio::sync::mpsc;

/// Projection items the first attachment asks for.
pub const INITIAL_ITEMS: usize = 48;
/// Projection items one older page asks for.
pub const PAGE_ITEMS: usize = 32;
/// The item limit of a latest-window request, unless it asks for more items than this.
pub const MAX_WINDOW_ITEMS: usize = 256;
/// How long one event wait lasts at most; a command ends it at once.
const EVENT_POLL: Duration = Duration::from_millis(100);
/// First delay between reattachment attempts; it doubles up to [`MAX_RECONNECT_DELAY`].
const INITIAL_RECONNECT_DELAY: Duration = Duration::from_millis(100);
/// Longest delay between reattachment attempts.
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(2);

/// What the terminal side asks of a feed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedCommand {
    /// Prepend one page of older history.
    LoadOlder,
    /// Evict older items, even partway through a turn, so about this many stay resident.
    Trim {
        /// Items to keep at the tail.
        keep: usize,
    },
}

/// What a feed reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeedUpdate {
    /// The current authoritative snapshot.
    Snapshot(Box<SessionViewSnapshot>),
    /// The composer draft stored with the session at the first attachment.
    Draft(String),
    /// A [`FeedCommand::LoadOlder`] was answered: its page finished loading, or could not be
    /// loaded now. Every such command a running feed receives is answered.
    PageSettled {
        /// Why it failed, when it did.
        error: Option<String>,
    },
    /// The first attachment failed; the feed stopped.
    Failed {
        /// Human-readable failure.
        message: String,
    },
    /// Children the session spawned, each with the canonical sequence of its link event in
    /// this session (where it sits inline in the transcript).
    Children(Vec<(SessionId, u64)>),
    /// The feed lost its daemon connection, usually because the daemon stopped while idle
    /// (`true`), or the feed is attached again (`false`).
    /// Dormancy is not a failure: the next real work starts a daemon and the feed resumes.
    Dormant(bool),
}

/// The children linked by `events` of `session_id`, with their link sequences.
fn child_links<'a>(
    session_id: SessionId,
    events: impl IntoIterator<Item = &'a bcode_session_models::SessionEvent>,
) -> Vec<(SessionId, u64)> {
    events
        .into_iter()
        .filter(|event| event.session_id == session_id)
        .filter_map(|event| match &event.kind {
            SessionEventKind::SessionChildLinked { child_id }
            | SessionEventKind::SessionChildPublished { child_id, .. } => {
                Some((*child_id, event.sequence))
            }
            _ => None,
        })
        .collect()
}

fn report_children(sink: &FeedSink, children: Vec<(SessionId, u64)>) -> bool {
    children.is_empty() || sink(FeedUpdate::Children(children))
}

/// Starts the daemon again before real work when it went away (daemons are disposable: an idle
/// daemon stops even while clients are attached).
pub type Revive =
    Arc<dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync>;

/// Receiver of feed updates. Returns `false` once the receiver is gone, which stops the feed.
pub type FeedSink = Arc<dyn Fn(FeedUpdate) -> bool + Send + Sync>;

/// The request of a window ending at the latest content with at least `items` items.
#[must_use]
pub const fn latest_window(items: usize) -> ProjectionWindowRequest {
    ProjectionWindowRequest {
        projection: SessionProjectionKind::Transcript,
        anchor: ProjectionWindowAnchor::Latest,
        direction: ProjectionWindowDirection::Backward,
        target: ProjectionWindowTarget {
            min_items: Some(items),
            min_estimated_rows: None,
            min_bytes: None,
            width_columns: None,
        },
        limits: ProjectionWindowLimits {
            max_items: if items > MAX_WINDOW_ITEMS {
                items
            } else {
                MAX_WINDOW_ITEMS
            },
            max_events_scanned: 4_096,
            max_bytes: 1024 * 1024,
        },
    }
}

/// The request of one page of items before `sequence`.
#[must_use]
pub const fn older_page(sequence: u64) -> ProjectionWindowRequest {
    ProjectionWindowRequest {
        projection: SessionProjectionKind::Transcript,
        anchor: ProjectionWindowAnchor::BeforeSequence(sequence),
        direction: ProjectionWindowDirection::Backward,
        target: ProjectionWindowTarget {
            min_items: Some(PAGE_ITEMS),
            min_estimated_rows: None,
            min_bytes: None,
            width_columns: None,
        },
        limits: ProjectionWindowLimits {
            max_items: PAGE_ITEMS * 2,
            max_events_scanned: bcode_session_view::window_ops::MAX_PAGE_EVENTS,
            max_bytes: 512 * 1024,
        },
    }
}

/// Why a condensed window loads no older history.
pub const NOT_PAGEABLE: &str = "select this session to load it";

/// Why no older history loads while the daemon sleeps.
const ASLEEP: &str = "the daemon is asleep; send a message to wake it, then scroll up again";

/// Wait for `work` while nothing can answer `commands`: each request for older history settles
/// with `reason` at once, so the reader sees it and can ask again. Trims are dropped; an
/// oversized window asks for one again. `None` once `commands` closes or `sink` is gone.
pub(crate) async fn refuse_older_while<T>(
    commands: &mut mpsc::UnboundedReceiver<FeedCommand>,
    sink: &FeedSink,
    reason: &str,
    work: impl Future<Output = T>,
) -> Option<T> {
    tokio::pin!(work);
    loop {
        tokio::select! {
            done = &mut work => return Some(done),
            command = commands.recv() => match command? {
                FeedCommand::LoadOlder => {
                    let error = Some(reason.to_owned());
                    if !sink(FeedUpdate::PageSettled { error }) {
                        return None;
                    }
                }
                FeedCommand::Trim { .. } => {}
            },
        }
    }
}

/// Follow `session_id` until `sink` reports it is gone, `commands` closes or the first
/// attachment fails.
///
/// While the daemon sleeps, and after a failed attempt to reattach, a request for older history
/// is answered with an error. A request made during an attempt waits for that attempt.
pub async fn run_feed(
    client: BcodeClient,
    session_id: SessionId,
    mut commands: mpsc::UnboundedReceiver<FeedCommand>,
    sink: FeedSink,
) {
    let mut window_items = INITIAL_ITEMS;
    let Some((mut connection, mut view)) = Box::pin(first_attach(&client, session_id, &sink)).await
    else {
        return;
    };
    let mut native = NativeRequests::default();
    native.refresh(&client, session_id, view.snapshot()).await;
    if !emit(&sink, &view, &native) {
        return;
    }
    loop {
        if native.refresh(&client, session_id, view.snapshot()).await
            && !emit(&sink, &view, &native)
        {
            return;
        }
        tokio::select! {
            command = commands.recv() => {
                let Some(command) = command else { return };
                match command {
                    FeedCommand::LoadOlder => {
                        let mut found = Vec::new();
                        let error =
                            load_older(&client, session_id, &mut view, &mut window_items, &mut found)
                                .await
                                .err();
                        if !report_children(&sink, found)
                            || !emit(&sink, &view, &native)
                            || !sink(FeedUpdate::PageSettled { error })
                        {
                            return;
                        }
                    }
                    FeedCommand::Trim { keep } => {
                        if trim(&mut view, keep) {
                            window_items = INITIAL_ITEMS;
                            if !emit(&sink, &view, &native) {
                                return;
                            }
                        }
                    }
                }
            }
            event = tokio::time::timeout(EVENT_POLL, connection.recv_event_without_reconnect()) => {
                let resync = match event {
                    Err(_) => false,
                    Ok(Ok(BcodeEvent::SessionViewResyncRequired { session_id: required })) => {
                        required == session_id
                    }
                    // A failed connection, or a daemon going away: reattach. A daemon that stopped
                    // while idle stays stopped until real work (a send) starts it again.
                    Ok(Ok(BcodeEvent::DaemonShutdown { .. }) | Err(_)) => {
                        // Dormant, not failing: wait quietly for the daemon to be live again
                        // (the client sends nothing meanwhile), unless the panel goes away.
                        if !sink(FeedUpdate::Dormant(true)) {
                            return;
                        }
                        let live = client.daemon_live();
                        if refuse_older_while(&mut commands, &sink, ASLEEP, live)
                            .await
                            .is_none()
                        {
                            return;
                        }
                        true
                    }
                    Ok(Ok(event)) => {
                        if let BcodeEvent::Session(event) = &event
                            && !report_children(&sink, child_links(session_id, [event]))
                        {
                            return;
                        }
                        if apply(&mut view, session_id, event) && !emit(&sink, &view, &native) {
                            return;
                        }
                        false
                    }
                };
                if resync {
                    let Some((next_connection, next_view)) = Box::pin(reattach(
                        &client,
                        session_id,
                        window_items,
                        &mut commands,
                        &sink,
                    ))
                    .await
                    else {
                        return;
                    };
                    connection = next_connection;
                    view = next_view;
                    native = NativeRequests::default();
                    if !emit(&sink, &view, &native) || !sink(FeedUpdate::Dormant(false)) {
                        return;
                    }
                }
            }
        }
    }
}

fn emit(sink: &FeedSink, view: &SessionView, native: &NativeRequests) -> bool {
    sink(FeedUpdate::Snapshot(native.present(view.snapshot())))
}

/// Apply one daemon event; returns whether the view changed.
fn apply(view: &mut SessionView, session_id: SessionId, event: BcodeEvent) -> bool {
    match event {
        BcodeEvent::Session(event) if event.session_id == session_id => {
            view.apply_window_event(&event);
            true
        }
        BcodeEvent::RuntimeWork(event) if event.session_id == session_id => {
            view.apply_event(&event);
            true
        }
        BcodeEvent::SessionLive(event) if event.session_id == session_id => {
            view.apply_live_event(&event);
            true
        }
        _ => false,
    }
}

/// Attempts at the first attachment before the feed reports failure: a busy daemon (or one
/// still starting) can miss one request's deadline.
const FIRST_ATTACH_ATTEMPTS: u32 = 4;

async fn first_attach(
    client: &BcodeClient,
    session_id: SessionId,
    sink: &FeedSink,
) -> Option<(ClientConnection, SessionView)> {
    let mut delay = INITIAL_RECONNECT_DELAY;
    for attempt in 1..=FIRST_ATTACH_ATTEMPTS {
        match Box::pin(attach(
            client,
            session_id,
            latest_window(INITIAL_ITEMS),
            true,
            sink,
        ))
        .await
        {
            Ok(attached) => return Some(attached),
            Err(error) if attempt == FIRST_ATTACH_ATTEMPTS => {
                sink(FeedUpdate::Failed {
                    message: error.to_string(),
                });
            }
            Err(_) => {
                tokio::time::sleep(delay).await;
                delay = (delay * 4).min(MAX_RECONNECT_DELAY);
            }
        }
    }
    None
}

/// Attach again, however many attempts it takes; `None` when the feed is no longer wanted.
async fn reattach(
    client: &BcodeClient,
    session_id: SessionId,
    items: usize,
    commands: &mut mpsc::UnboundedReceiver<FeedCommand>,
    sink: &FeedSink,
) -> Option<(ClientConnection, SessionView)> {
    let mut delay = INITIAL_RECONNECT_DELAY;
    loop {
        let error = match Box::pin(attach(
            client,
            session_id,
            latest_window(items),
            false,
            sink,
        ))
        .await
        {
            Ok(attached) => return Some(attached),
            Err(error) => error,
        };
        let reason = format!("reconnecting to the session: {error}");
        refuse_older_while(commands, sink, &reason, tokio::time::sleep(delay)).await?;
        delay = (delay * 2).min(MAX_RECONNECT_DELAY);
    }
}

/// Daemon codes for a session an older Bcode wrote: opening it prepares (migrates) it first.
const MIGRATION_REQUIRED: [&str; 2] = [
    "session_migration_required",
    "session_storage_migration_required",
];

async fn attach(
    client: &BcodeClient,
    session_id: SessionId,
    request: ProjectionWindowRequest,
    first: bool,
    sink: &FeedSink,
) -> Result<(ClientConnection, SessionView), ClientError> {
    let started = std::time::Instant::now();
    let mut connection = client.connect("bcode-atlas").await?;
    let connected_us = started.elapsed().as_micros();
    let attached = match connection
        .attach_session_projection_window_with_input_history(session_id, request.clone())
        .await
    {
        Err(ClientError::Server { code, .. }) if MIGRATION_REQUIRED.contains(&code.as_str()) => {
            connection
                .prepare_session_open_until_terminal(session_id, |_| {})
                .await?;
            connection
                .attach_session_projection_window_with_input_history(session_id, request)
                .await?
        }
        other => other?,
    };
    let attached_us = started.elapsed().as_micros();
    let mut view = SessionView::new();
    view.replace_history_window(&attached.history);
    let _ = report_children(sink, child_links(session_id, &attached.history));
    let runtime = attached.runtime_selection;
    view.set_session_summary(attached.session);
    view.set_runtime_selection(
        runtime.provider_plugin_id,
        runtime.requested_model_id.or(runtime.model_id),
        runtime.effective_model_id,
        runtime.reasoning_effort,
        runtime.reasoning_summary,
        None,
    );
    view.set_agent_id(runtime.agent_id);
    view.set_account_reference(runtime.account_reference);
    view.set_reasoning_presentation_policy(ReasoningPresentationPolicy::All);
    if let Some(window) = attached.projection_window.as_ref() {
        view.set_history_window_metadata(
            window.source_range.map(|range| range.start_sequence),
            window.source_range.map(|range| range.end_sequence),
            window.has_older,
            window.has_newer,
        );
    }
    for record in &attached.submissions {
        view.apply_submission_record(record);
    }
    view.set_pending_permissions(permission_views(
        client.list_permissions().await.unwrap_or_default(),
        session_id,
    ));
    if let Ok(work) = client.list_runtime_work(session_id).await {
        view.set_runtime_work_snapshots(&work);
    }
    view.set_permission_mode(client.session_permission_mode(session_id).await.ok());
    if let Ok(interactions) = load_pending_interactions(client, session_id, None).await {
        view.set_pending_interactions(interactions);
    }
    view.set_connection_status(SessionConnectionViewStatus::Attached);
    tracing::debug!(
        target: "bcode_atlas_tui::attach",
        %session_id,
        first,
        events = attached.history.len(),
        connected_us,
        attached_us,
        elapsed_us = started.elapsed().as_micros(),
        "live feed attached"
    );
    if first && let Some(draft) = attached.draft.filter(|draft| !draft.is_empty()) {
        sink(FeedUpdate::Draft(draft));
    }
    Ok((connection, view))
}

/// Prepend one page of older history, or widen the latest window when the resident start
/// cannot take a page in isolation.
async fn load_older(
    client: &BcodeClient,
    session_id: SessionId,
    view: &mut SessionView,
    window_items: &mut usize,
    found: &mut Vec<(SessionId, u64)>,
) -> Result<(), String> {
    let transcript = &view.snapshot().transcript;
    if !transcript.has_older_history {
        return Ok(());
    }
    let has_newer = transcript.has_newer_history;
    let end = transcript.source_end_sequence;
    // A page splices in only before a turn start: when the window begins inside a turn, evict
    // that partial turn first; the page before the first whole turn brings it back complete.
    let first_turn = transcript.items.iter().find_map(|item| {
        matches!(item.kind, TranscriptViewItemKind::UserMessage { .. })
            .then_some(item.sequence)
            .flatten()
    });
    if let (Some(first), Some(turn)) = (view.window_first_sequence(), first_turn)
        && first < turn
    {
        let _ = view.evict_before_sequence(turn);
    }
    let start = view
        .window_first_sequence()
        .or_else(|| view.snapshot().transcript.source_start_sequence);
    if let Some(start) = start {
        let mut page = client
            .session_projection_history_page(session_id, older_page(start))
            .await
            .map_err(|error| error.to_string())?;
        // Events without a canonical sequence (the session's creation record) never enter a
        // resident window.
        page.events.retain(|event| event.sequence != 0);
        let children = child_links(session_id, &page.events);
        match view.prepend_history_page(&page.events) {
            Ok(_) => {
                let first = page
                    .window
                    .source_range
                    .map(|range| range.start_sequence)
                    .or_else(|| view.window_first_sequence());
                view.set_history_window_metadata(first, end, page.window.has_older, has_newer);
                *window_items = window_items.saturating_add(page.window.transcript_items.len());
                *found = children;
                return Ok(());
            }
            Err(WindowOpError::UnalignedBoundary) => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    // The page cannot be spliced in isolation (the window's first turn began inside it, as a
    // queued submission does): replace the window with a latest one a page wider. Window sizes
    // count projection items, not view items.
    let wider = window_items.saturating_add(PAGE_ITEMS);
    let page = client
        .session_projection_history_page(session_id, latest_window(wider))
        .await
        .map_err(|error| error.to_string())?;
    *found = child_links(session_id, &page.events);
    view.replace_history_window(&page.events);
    view.set_history_window_metadata(
        page.window.source_range.map(|range| range.start_sequence),
        page.window.source_range.map(|range| range.end_sequence),
        page.window.has_older,
        page.window.has_newer,
    );
    *window_items = wider;
    Ok(())
}

/// Evict items before the newest `keep`; returns whether anything was evicted.
fn trim(view: &mut SessionView, keep: usize) -> bool {
    let transcript = &view.snapshot().transcript;
    let count = transcript.items.len();
    if count <= keep {
        return false;
    }
    let Some(sequence) = transcript.items[count - keep..]
        .iter()
        .find_map(|item| item.sequence)
    else {
        return false;
    };
    let end = transcript.source_end_sequence;
    let has_newer = transcript.has_newer_history;
    let changes = view.evict_before_sequence(sequence);
    if changes.changes.is_empty() {
        return false;
    }
    let first = view.window_first_sequence();
    view.set_history_window_metadata(first, end, true, has_newer);
    true
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// A sink recording how each request for older history settled.
    fn recording() -> (FeedSink, Arc<Mutex<Vec<Option<String>>>>) {
        let settled = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&settled);
        let sink: FeedSink = Arc::new(move |update| {
            if let FeedUpdate::PageSettled { error } = update {
                recorded.lock().expect("settled").push(error);
            }
            true
        });
        (sink, settled)
    }

    async fn settle(settled: &Mutex<Vec<Option<String>>>, count: usize) {
        while settled.lock().expect("settled").len() < count {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn older_history_asked_for_while_the_daemon_sleeps_ends_with_an_error() {
        let (sink, settled) = recording();
        let (sender, mut commands) = mpsc::unbounded_channel();
        let (wake, live) = tokio::sync::oneshot::channel::<()>();
        let asked = async {
            for count in 1..=2 {
                sender.send(FeedCommand::Trim { keep: 1 }).expect("feed");
                sender.send(FeedCommand::LoadOlder).expect("feed");
                settle(&settled, count).await;
            }
            wake.send(()).expect("still waiting for the daemon");
        };
        let (woken, ()) = tokio::join!(
            refuse_older_while(&mut commands, &sink, ASLEEP, live),
            asked
        );
        assert_eq!(woken, Some(Ok(())), "requests do not end the wait");
        assert_eq!(
            *settled.lock().expect("settled"),
            [Some(ASLEEP.to_owned()), Some(ASLEEP.to_owned())]
        );
        // Closing the panel ends the wait.
        drop(sender);
        let waited =
            refuse_older_while(&mut commands, &sink, ASLEEP, std::future::pending::<()>()).await;
        assert_eq!(waited, None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn older_history_asked_for_while_reattaching_fails_ends_with_an_error() {
        let endpoint =
            bcode_ipc::IpcEndpoint::unix_socket("/nonexistent/bcode-atlas-feed-test.sock");
        let client = BcodeClient::new(endpoint);
        let (sink, settled) = recording();
        let (sender, mut commands) = mpsc::unbounded_channel();
        sender.send(FeedCommand::LoadOlder).expect("feed");
        let closing = async {
            settle(&settled, 1).await;
            drop(sender);
        };
        let (attached, ()) = tokio::join!(
            reattach(&client, SessionId::new(), 1, &mut commands, &sink),
            closing
        );
        assert!(attached.is_none());
        let settled = settled.lock().expect("settled").clone();
        assert!(
            settled[0]
                .as_deref()
                .is_some_and(|error| error.starts_with("reconnecting to the session: ")),
            "{settled:?}"
        );
    }
}

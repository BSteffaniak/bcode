//! Following one session's semantic view through the daemon.
//!
//! [`follow_session_view`] attaches to a session's bounded projection window, applies session,
//! live, and runtime-work events to a [`SessionView`], and delivers each changed snapshot to a
//! [`SessionViewSink`]. When the daemon asks for a resynchronization or the event stream fails, it
//! reports `Reconnecting`, reattaches with backoff, and continues from the fresh attachment. When
//! the daemon said that it stopped, it reports `Disconnected` and waits for the next one without
//! starting it. It returns when the sink closes, the first attachment fails, or the session no
//! longer exists.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bcode_client::{
    BcodeClient, ClientConnection, ClientError, DaemonPresence, SessionSubscriptions,
};
use bcode_ipc::{Event as BcodeEvent, PermissionSummary};
use bcode_session_models::{
    PendingToolExchangeSummary, ProjectionWindowRequest, SessionId, SessionObservationEvent,
    SessionObservationRequest, SessionSubscriptionEnd, SessionSubscriptionPayload,
    SessionSubscriptionTarget, SessionSubscriptionTier, ToolExchangeResponsePolicy,
};
use bcode_session_view_models::{
    InteractionViewState, InteractionViewSummary, PermissionBatchView, PermissionView,
    ReasoningPresentationPolicy, SessionConnectionViewStatus, SessionViewSnapshot,
};

use crate::SessionView;

/// How long one event wait lasts before the sink is checked for closure.
const EVENT_POLL: Duration = Duration::from_millis(250);
/// First delay between reattachment attempts; it doubles up to [`MAX_RECONNECT_DELAY`].
const INITIAL_RECONNECT_DELAY: Duration = Duration::from_millis(100);
/// Longest delay between reattachment attempts.
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(2);

/// How often [`NativeRequests`] asks for a request that the session shows and the daemon does not
/// list. The daemon lists a request a moment after it records it; one that is still missing then
/// is left over from a daemon that ended, and nobody can answer it.
const MAX_LISTINGS: u32 = 6;
/// Delay before the second of them; it doubles with each.
const LISTING_DELAY: Duration = Duration::from_millis(100);

/// Names the interaction kind of a pending tool exchange from its producer id, schema, and
/// schema version. `None` keeps the schema as the kind.
pub type InteractionKind = dyn Fn(&str, &str, u32) -> Option<String> + Send + Sync;

/// Shared [`InteractionKind`].
pub type InteractionKindResolver = Arc<InteractionKind>;

/// What to follow and how to present it.
#[derive(Clone)]
pub struct SessionViewFollow {
    /// Session to observe.
    pub session_id: SessionId,
    /// Bounded projection window for the initial attachment and every resynchronization.
    pub projection: ProjectionWindowRequest,
    /// Renderer-local reasoning presentation policy.
    pub reasoning_policy: ReasoningPresentationPolicy,
    /// Name of the daemon connection, shown in daemon diagnostics.
    pub client_name: String,
    /// Interaction kinds of pending tool exchanges; `None` keeps each exchange's schema.
    pub interaction_kind: Option<InteractionKindResolver>,
}

impl std::fmt::Debug for SessionViewFollow {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SessionViewFollow")
            .field("session_id", &self.session_id)
            .field("projection", &self.projection)
            .field("reasoning_policy", &self.reasoning_policy)
            .field("client_name", &self.client_name)
            .field("interaction_kind", &self.interaction_kind.is_some())
            .finish()
    }
}

/// One delivery to a [`SessionViewSink`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionViewFollowUpdate {
    /// Complete authoritative state; it replaces any earlier snapshot of the session.
    Snapshot(Box<SessionViewSnapshot>),
    /// Following stopped because the first attachment or subscription failed, the session no
    /// longer exists (`session_not_found`), or the subscription connection was lost.
    Disconnected {
        /// Human-readable failure message.
        message: String,
        /// The daemon's stable error code, when the daemon answered with one (for example
        /// `session_active_elsewhere`), so a client can say what to do instead of the message.
        code: Option<String>,
    },
}

/// Receiver of a followed session's updates.
pub trait SessionViewSink: Send {
    /// Deliver `update`. Returns `false` when the receiver is gone, which stops following.
    fn deliver(
        &mut self,
        update: SessionViewFollowUpdate,
    ) -> impl std::future::Future<Output = bool> + Send;

    /// Whether the receiver is gone.
    fn is_closed(&self) -> bool;
}

impl SessionViewSink for tokio::sync::mpsc::Sender<SessionViewFollowUpdate> {
    async fn deliver(&mut self, update: SessionViewFollowUpdate) -> bool {
        self.send(update).await.is_ok()
    }

    fn is_closed(&self) -> bool {
        Self::is_closed(self)
    }
}

/// Follow a session until `sink` closes.
///
/// When the first attachment fails, `sink` receives [`SessionViewFollowUpdate::Disconnected`]
/// and following stops. Later failures reattach with backoff instead, except that a session
/// which no longer exists ends following in the same way.
///
/// Attaching to a session stored by an older Bcode first migrates it forward.
pub async fn follow_session_view(
    client: BcodeClient,
    follow: SessionViewFollow,
    sink: &mut impl SessionViewSink,
) {
    if let Err(error) = Box::pin(follow_attached(&client, &follow, sink)).await {
        let code = match &error {
            ClientError::Server { code, .. } => Some(code.clone()),
            _ => None,
        };
        let _ = sink
            .deliver(SessionViewFollowUpdate::Disconnected {
                message: error.to_string(),
                code,
            })
            .await;
    }
}

/// Follow a session through one subscription on a multiplexed connection until `sink` closes.
///
/// Each window snapshot is delivered as [`SessionViewFollowUpdate::Snapshot`], with what the
/// session's native agent asks as `client` can answer it (see [`NativeRequests`]). When the window
/// observation ends for any reason but a lost connection, this resubscribes with backoff for a
/// fresh bounded snapshot, retrying rejections. When the first subscription is rejected, or the
/// connection is lost,
/// `sink` receives [`SessionViewFollowUpdate::Disconnected`] and following stops; the caller
/// opens a new [`SessionSubscriptions`] connection to continue.
pub async fn follow_session_view_subscribed(
    client: &BcodeClient,
    subscriptions: &SessionSubscriptions,
    tier: SessionSubscriptionTier,
    request: SessionObservationRequest,
    sink: &mut impl SessionViewSink,
) {
    let mut delay = INITIAL_RECONNECT_DELAY;
    let mut first = true;
    loop {
        let target = SessionSubscriptionTarget::Window {
            tier,
            request: request.clone(),
        };
        let mut subscription = match subscriptions.subscribe(target).await {
            Ok(subscription) => subscription,
            Err(error) if first || subscriptions.is_closed() => {
                let code = match &error {
                    ClientError::Server { code, .. } => Some(code.clone()),
                    _ => None,
                };
                let _ = sink
                    .deliver(SessionViewFollowUpdate::Disconnected {
                        message: error.to_string(),
                        code,
                    })
                    .await;
                return;
            }
            Err(_) => {
                if sink.is_closed() {
                    return;
                }
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(MAX_RECONNECT_DELAY);
                continue;
            }
        };
        first = false;
        let mut native = NativeRequests::default();
        let mut latest: Option<SessionViewSnapshot> = None;
        loop {
            if let Some(snapshot) = &latest
                && native.refresh(client, request.session_id, snapshot).await
                && !sink
                    .deliver(SessionViewFollowUpdate::Snapshot(native.present(snapshot)))
                    .await
            {
                let _ = subscription.unsubscribe().await;
                return;
            }
            let delivery = match tokio::time::timeout(EVENT_POLL, subscription.recv()).await {
                Ok(Some(delivery)) => delivery,
                Ok(None) => break,
                Err(_) if sink.is_closed() => {
                    let _ = subscription.unsubscribe().await;
                    return;
                }
                Err(_) => continue,
            };
            match delivery.payload {
                SessionSubscriptionPayload::Window { envelope } => {
                    if let SessionObservationEvent::Snapshot { snapshot, .. } = envelope.event {
                        delay = INITIAL_RECONNECT_DELAY;
                        if !sink
                            .deliver(SessionViewFollowUpdate::Snapshot(native.present(&snapshot)))
                            .await
                        {
                            let _ = subscription.unsubscribe().await;
                            return;
                        }
                        latest = Some(snapshot);
                    }
                }
                SessionSubscriptionPayload::Ended {
                    reason: SessionSubscriptionEnd::ConnectionLost,
                } => {
                    let _ = sink
                        .deliver(SessionViewFollowUpdate::Disconnected {
                            message: "session subscription connection lost".into(),
                            code: None,
                        })
                        .await;
                    return;
                }
                SessionSubscriptionPayload::Ended { .. }
                | SessionSubscriptionPayload::Activity { .. }
                | SessionSubscriptionPayload::PluginNotifications { .. } => {}
            }
        }
        if sink.is_closed() {
            return;
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(MAX_RECONNECT_DELAY);
    }
}

async fn deliver_snapshot(
    sink: &mut impl SessionViewSink,
    view: &SessionView,
    native: &NativeRequests,
) -> bool {
    sink.deliver(SessionViewFollowUpdate::Snapshot(
        native.present(view.snapshot()),
    ))
    .await
}

/// A native request within its session: the generation that asked, and the harness's id.
type NativeKey = (u64, String);

/// What a followed session's native agent asks, as pending permissions and interactions that are
/// answered by their id like those of Bcode's own tools.
///
/// The session view carries native requests as external interactions, which only a client with
/// controls for them can answer (the terminal chat and the web page). For every other client this
/// adds them to the ordinary pending ones. The view says at any moment which requests are
/// unanswered, and the daemon's lists say which of them can be answered; an older daemon lists
/// none.
#[derive(Debug, Default)]
pub struct NativeRequests {
    /// The requests the view had when the daemon was last asked.
    pending: BTreeSet<NativeKey>,
    permissions: BTreeMap<NativeKey, PermissionView>,
    interactions: BTreeMap<NativeKey, InteractionViewSummary>,
    listings: u32,
    next_listing: Option<Instant>,
}

impl NativeRequests {
    fn pending(snapshot: &SessionViewSnapshot) -> BTreeSet<NativeKey> {
        snapshot
            .pending_external_interactions
            .iter()
            .map(|view| (view.provenance.generation, view.request_id.clone()))
            .collect()
    }

    /// Ask the daemon for requests that `snapshot` of `session_id` has and that are not known yet.
    /// Returns whether there is more to present. Call it after every change and now and then:
    /// it asks only when something is missing, and gives up on what the daemon does not list.
    pub async fn refresh(
        &mut self,
        client: &BcodeClient,
        session_id: SessionId,
        snapshot: &SessionViewSnapshot,
    ) -> bool {
        let pending = Self::pending(snapshot);
        if pending != self.pending {
            self.pending = pending;
            self.listings = 0;
            self.next_listing = None;
        }
        let known = |key| self.permissions.contains_key(key) || self.interactions.contains_key(key);
        if self.pending.iter().all(known)
            || self.listings >= MAX_LISTINGS
            || self.next_listing.is_some_and(|next| Instant::now() < next)
        {
            return false;
        }
        self.next_listing = Some(Instant::now() + LISTING_DELAY * 2_u32.pow(self.listings));
        self.listings += 1;
        let (Ok(permissions), Ok(exchanges)) = (
            client.list_permissions().await,
            client.list_pending_tool_exchanges().await,
        ) else {
            return false;
        };
        let mut listed = Self::default();
        for permission in permissions {
            if permission.session_id == session_id
                && let Some(native) = permission.native_request.clone()
            {
                let key = (native.generation, native.request_id);
                listed.permissions.insert(key, permission_view(permission));
            }
        }
        for exchange in exchanges {
            if exchange.session_id == session_id
                && let Some(native) = exchange.native_request.clone()
            {
                let key = (native.generation, native.request_id);
                listed
                    .interactions
                    .insert(key, interaction_view(exchange, None));
            }
        }
        let changed =
            listed.permissions != self.permissions || listed.interactions != self.interactions;
        self.permissions = listed.permissions;
        self.interactions = listed.interactions;
        changed
    }

    /// `snapshot` with its native requests among the pending permissions and interactions.
    #[must_use]
    pub fn present(&self, snapshot: &SessionViewSnapshot) -> Box<SessionViewSnapshot> {
        let mut presented = Box::new(snapshot.clone());
        for key in Self::pending(snapshot) {
            presented
                .permissions
                .extend(self.permissions.get(&key).cloned());
            presented
                .interactions
                .extend(self.interactions.get(&key).cloned());
        }
        presented
    }
}

async fn follow_attached(
    client: &BcodeClient,
    follow: &SessionViewFollow,
    sink: &mut impl SessionViewSink,
) -> Result<(), ClientError> {
    let session_id = follow.session_id;
    let mut connection = client.connect(&follow.client_name).await?;
    let mut view = attach(client, &mut connection, follow).await?;
    let mut native = NativeRequests::default();
    native.refresh(client, session_id, view.snapshot()).await;
    if !deliver_snapshot(sink, &view, &native).await {
        return Ok(());
    }
    loop {
        if native.refresh(client, session_id, view.snapshot()).await
            && !deliver_snapshot(sink, &view, &native).await
        {
            return Ok(());
        }
        // Reconnecting is left to the loop below: it shows it, and no poll cuts it short.
        let received = connection.recv_event_without_reconnect();
        let event = match tokio::time::timeout(EVENT_POLL, received).await {
            Ok(event) => event,
            Err(_) if sink.is_closed() => return Ok(()),
            Err(_) => continue,
        };
        let needs_resync = match event {
            Ok(BcodeEvent::SessionViewResyncRequired {
                session_id: required,
            }) if required == session_id => true,
            Ok(event) => {
                let changed = match event {
                    BcodeEvent::Session(event) | BcodeEvent::RuntimeWork(event)
                        if event.session_id == session_id =>
                    {
                        view.apply_event(&event);
                        true
                    }
                    BcodeEvent::SessionLive(event) if event.session_id == session_id => {
                        view.apply_live_event(&event);
                        true
                    }
                    BcodeEvent::Session(_)
                    | BcodeEvent::SessionLive(_)
                    | BcodeEvent::RuntimeWork(_)
                    | BcodeEvent::SessionViewResyncRequired { .. }
                    | BcodeEvent::SessionCatalogUpdated { .. }
                    | BcodeEvent::ClientToolInvocation(_)
                    | BcodeEvent::ClientToolCancelled { .. }
                    | BcodeEvent::ClientToolClaimLost { .. }
                    | BcodeEvent::SessionSubscription(_)
                    | BcodeEvent::DaemonShutdown { .. } => false,
                };
                if changed && !deliver_snapshot(sink, &view, &native).await {
                    return Ok(());
                }
                false
            }
            Err(_error) => true,
        };
        if !needs_resync {
            continue;
        }

        drop(connection);
        let mut delay = INITIAL_RECONNECT_DELAY;
        loop {
            if sink.is_closed() {
                return Ok(());
            }
            // The daemon can say that it stops at any time, also during an attempt.
            let status = lost_status(client);
            if view.snapshot().connection_status != status {
                view.set_connection_status(status);
                if !deliver_snapshot(sink, &view, &native).await {
                    return Ok(());
                }
            }
            // Connecting would start a daemon that said it stopped, so this waits for the next.
            let mut live = std::pin::pin!(client.daemon_live());
            while tokio::time::timeout(EVENT_POLL, &mut live).await.is_err() {
                if sink.is_closed() {
                    return Ok(());
                }
            }
            if let Ok(mut next_connection) = client.connect(&follow.client_name).await {
                match attach(client, &mut next_connection, follow).await {
                    Ok(next_view) => {
                        view = next_view;
                        native = NativeRequests::default();
                        native.refresh(client, session_id, view.snapshot()).await;
                        if !deliver_snapshot(sink, &view, &native).await {
                            return Ok(());
                        }
                        connection = next_connection;
                        break;
                    }
                    Err(error) if is_gone(&error) => return Err(error),
                    Err(_) => {}
                }
            }
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(MAX_RECONNECT_DELAY);
        }
    }
}

/// The status of a view whose connection is lost.
fn lost_status(client: &BcodeClient) -> SessionConnectionViewStatus {
    if client.daemon_presence() == DaemonPresence::Live {
        SessionConnectionViewStatus::Reconnecting
    } else {
        SessionConnectionViewStatus::Disconnected
    }
}

/// Whether the daemon says that the session does not exist, which no retry changes.
fn is_gone(error: &ClientError) -> bool {
    matches!(error, ClientError::Server { code, .. } if code == "session_not_found")
}

/// Daemon codes for a session whose stored history an older Bcode wrote: opening it (preparing it)
/// migrates it forward, as any client opening it does.
const MIGRATION_REQUIRED: [&str; 2] = [
    "session_migration_required",
    "session_storage_migration_required",
];

/// Attach to the followed session. A session written by an older Bcode is prepared (migrated
/// forward) first, then attached, instead of failing: following is opening it.
async fn attach(
    client: &BcodeClient,
    connection: &mut ClientConnection,
    follow: &SessionViewFollow,
) -> Result<SessionView, ClientError> {
    match attach_once(client, connection, follow).await {
        Err(ClientError::Server { code, .. }) if MIGRATION_REQUIRED.contains(&code.as_str()) => {
            let prepared = connection
                .prepare_session_open_until_terminal(follow.session_id, |_| {})
                .await?;
            match prepared.outcome {
                Some(
                    bcode_session_models::SessionOpenTerminalOutcome::Ready
                    | bcode_session_models::SessionOpenTerminalOutcome::DegradedReadOnly { .. },
                ) => attach_once(client, connection, follow).await,
                outcome => Err(ClientError::Server {
                    code: "session_migration_failed".to_owned(),
                    message: format!(
                        "the session could not be migrated to this Bcode: {outcome:?}"
                    ),
                }),
            }
        }
        other => other,
    }
}

/// Attach to the session and build its view from the projection window, submissions, pending
/// permissions, runtime work, and pending interactions.
async fn attach_once(
    client: &BcodeClient,
    connection: &mut ClientConnection,
    follow: &SessionViewFollow,
) -> Result<SessionView, ClientError> {
    let attached = connection
        .attach_session_projection_window_with_input_history(
            follow.session_id,
            follow.projection.clone(),
        )
        .await?;
    let runtime = attached.runtime_selection;
    let mut view = SessionView::new();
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
    let account_reference = runtime.account_reference;
    view.set_reasoning_presentation_policy(follow.reasoning_policy);
    if let Some(window) = attached.projection_window.as_ref() {
        view.set_history_window_metadata(
            window.source_range.map(|range| range.start_sequence),
            window.source_range.map(|range| range.end_sequence),
            window.has_older,
            window.has_newer,
        );
    }
    view.apply_history(&attached.history);
    // The bounded window may end before the latest selection; hydration is authoritative.
    view.set_account_reference(account_reference);
    for record in &attached.submissions {
        view.apply_submission_record(record);
    }
    let permissions = permission_views(
        client.list_permissions().await.unwrap_or_default(),
        follow.session_id,
    );
    view.set_pending_permissions(permissions);
    if let Ok(runtime_work) = client.list_runtime_work(follow.session_id).await {
        view.set_runtime_work_snapshots(&runtime_work);
    }
    // Live changes arrive as events; a daemon without runtime modes leaves it unknown.
    view.set_permission_mode(client.session_permission_mode(follow.session_id).await.ok());
    if let Ok(interactions) = load_pending_interactions(
        client,
        follow.session_id,
        follow.interaction_kind.as_deref(),
    )
    .await
    {
        view.set_pending_interactions(interactions);
    }
    view.set_connection_status(SessionConnectionViewStatus::Attached);
    Ok(view)
}

/// Pending permission requests addressed to `session_id`, as view state.
///
/// What the session's native agent asks is left out: the view has it among its external
/// interactions, and [`NativeRequests`] presents it from there.
#[must_use]
pub fn permission_views(
    permissions: Vec<PermissionSummary>,
    session_id: SessionId,
) -> Vec<PermissionView> {
    permissions
        .into_iter()
        .filter(|permission| {
            permission.native_request.is_none() && permission.is_addressed_to(session_id)
        })
        .map(permission_view)
        .collect()
}

fn permission_view(permission: PermissionSummary) -> PermissionView {
    PermissionView {
        permission_id: permission.permission_id,
        session_id: Some(permission.session_id),
        tool_call_id: permission.tool_call_id,
        tool_name: permission.tool_name,
        producer_plugin_id: None,
        arguments_json: permission.arguments_json,
        batch: permission.batch.map(|batch| PermissionBatchView {
            batch_id: batch.batch_id,
            call_index: batch.call_index,
            call_count: batch.call_count,
        }),
        agent_id: permission.agent_id,
        title: Some("Permission requested".to_string()),
        policy_source: permission.policy_source,
        detail: permission.policy_reason,
        resolved: false,
        approved: None,
        can_remember: permission.can_remember_policy,
        resources: permission.resources,
        remember_options: permission.remember_options,
        owner: permission.owner,
        settlement: None,
    }
}

fn interaction_view(
    request: PendingToolExchangeSummary,
    interaction_kind: Option<&InteractionKind>,
) -> InteractionViewSummary {
    let exchange = request.request;
    let kind = interaction_kind
        .and_then(|resolve| {
            resolve(
                &exchange.producer_id,
                &exchange.schema,
                exchange.schema_version,
            )
        })
        .unwrap_or_else(|| exchange.schema.clone());
    InteractionViewSummary {
        title: Some(exchange.display_title().to_owned()),
        interaction_id: exchange.exchange_id,
        producer_id: Some(exchange.producer_id),
        exchange_schema: Some(exchange.schema),
        exchange_schema_version: Some(exchange.schema_version),
        kind,
        tool_call_id: Some(exchange.invocation_id),
        required: exchange.response_policy == ToolExchangeResponsePolicy::Required,
        snapshot: Some(exchange.payload),
        state: InteractionViewState::Pending,
        status_detail: None,
        resolved: false,
        resolution: None,
    }
}

/// Pending tool exchanges addressed to `session_id`, as interaction view state. What the session's
/// native agent asks is left out, as in [`permission_views`].
///
/// `interaction_kind` names each exchange's interaction kind; without it, or when it returns
/// `None`, the exchange's schema is the kind.
///
/// # Errors
///
/// * Returns the client error when the pending exchanges cannot be listed.
pub async fn load_pending_interactions(
    client: &BcodeClient,
    session_id: SessionId,
    interaction_kind: Option<&InteractionKind>,
) -> Result<Vec<InteractionViewSummary>, ClientError> {
    Ok(client
        .list_pending_tool_exchanges()
        .await?
        .into_iter()
        .filter(|request| request.native_request.is_none() && request.is_addressed_to(session_id))
        .map(|request| interaction_view(request, interaction_kind))
        .collect())
}

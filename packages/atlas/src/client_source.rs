//! The data source over the daemon client.
//!
//! Every call maps onto a bounded, non-mutating client operation, including the glance batch
//! and catalog deltas described in `docs/atlas-daemon-contracts.md`. Contracts not wired here
//! use the trait's fallbacks.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use bcode_client::{
    BcodeClient, ClientError, SessionCatalogWatcher, SessionSubscription, SessionSubscriptions,
    SessionWatcher,
};
use bcode_session_models::{
    ProjectionWindowRequest, SessionActivityPage, SessionActivityQuery,
    SessionActivityWatchDelivery, SessionActivityWatchHandle, SessionActivityWatchScope,
    SessionApplication, SessionApplicationFailure, SessionCatalogCursor, SessionCatalogPage,
    SessionCatalogQuery, SessionChildPage, SessionChildQuery, SessionDiscoveryScope, SessionId,
    SessionMilestonePage, SessionMilestoneQuery,
};

use crate::source::{
    AtlasDataSource, BudgetRequest, CatalogChange, GlanceBatch, SessionGlance, SourceCapabilities,
    SourceError, SubtreeProbe,
};

/// The daemon's failure code for a session that does not exist.
const SESSION_NOT_FOUND: &str = "session_not_found";

fn client_error(error: &ClientError) -> SourceError {
    SourceError::failed("client", error.to_string())
}

fn application_error(failure: SessionApplicationFailure) -> SourceError {
    SourceError::Failed {
        code: failure.code,
        message: failure.message,
    }
}

/// Activity watches carried by one multiplexed subscription connection.
#[derive(Debug)]
struct Multiplexed {
    subscriptions: SessionSubscriptions,
    watches: Mutex<BTreeMap<SessionId, Arc<futures::lock::Mutex<SessionSubscription>>>>,
}

/// [`AtlasDataSource`] over a [`BcodeClient`].
///
/// After [`AtlasDataSource::negotiate`], activity watches share one multiplexed subscription
/// connection with the negotiated budget. Without it, or after that connection is lost, each
/// watch uses its own dedicated connection within today's limits. Projection windows always
/// use dedicated session watchers.
///
/// Negotiation uses only [`BudgetRequest::activity_targets`]; the other requested budgets are
/// ignored.
#[derive(Debug, Clone)]
pub struct ClientDataSource {
    client: BcodeClient,
    capabilities: Arc<Mutex<SourceCapabilities>>,
    multiplexed: Arc<Mutex<Option<Arc<Multiplexed>>>>,
    /// The budgets last negotiated, to negotiate again after the connection is lost.
    negotiated: Arc<Mutex<Option<BudgetRequest>>>,
}

/// Limits without a negotiated subscription connection.
const DEDICATED: SourceCapabilities = SourceCapabilities {
    glance_batch: Some(bcode_session_models::MAX_SESSION_GLANCE_BATCH),
    catalog_deltas: true,
    subtree_probe: Some(bcode_session_models::MAX_SESSION_SUBTREE_PROBE_BATCH),
    ..SourceCapabilities::CURRENT_DAEMON
};

impl ClientDataSource {
    /// A source over `client` with today's dedicated-connection limits.
    #[must_use]
    pub fn new(client: BcodeClient) -> Self {
        Self {
            client,
            capabilities: Arc::new(Mutex::new(DEDICATED)),
            multiplexed: Arc::default(),
            negotiated: Arc::default(),
        }
    }

    /// Negotiate the multiplexed connection again with the budgets last negotiated, when it was
    /// lost (the daemon stopped while idle, or was replaced). Until then the source runs within
    /// the dedicated-connection limits. Returns whether a connection is open afterwards.
    pub async fn restore_multiplexed(&self) -> bool {
        if self.multiplexed().is_some() {
            return true;
        }
        let Some(request) = *self
            .negotiated
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
        else {
            return false;
        };
        self.negotiate(request).await.is_ok()
    }

    /// The underlying client, for operations outside Atlas's data loading.
    #[must_use]
    pub const fn client(&self) -> &BcodeClient {
        &self.client
    }

    /// The live multiplexed connection, forgetting one that was lost.
    fn multiplexed(&self) -> Option<Arc<Multiplexed>> {
        let mut multiplexed = self
            .multiplexed
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if multiplexed
            .as_ref()
            .is_some_and(|current| current.subscriptions.is_closed())
        {
            *multiplexed = None;
            *self
                .capabilities
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = DEDICATED;
        }
        multiplexed.clone()
    }

    fn watch(
        &self,
        handle: SessionActivityWatchHandle,
    ) -> Option<Arc<futures::lock::Mutex<SessionSubscription>>> {
        let multiplexed = self.multiplexed.lock().ok()?.clone()?;
        let watches = multiplexed
            .watches
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        watches.get(&handle.watch_id).cloned()
    }

    fn forget(&self, handle: SessionActivityWatchHandle) -> bool {
        self.multiplexed
            .lock()
            .ok()
            .and_then(|multiplexed| multiplexed.clone())
            .is_some_and(|multiplexed| {
                multiplexed
                    .watches
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&handle.watch_id)
                    .is_some()
            })
    }
}

impl AtlasDataSource for ClientDataSource {
    type Window = SessionWatcher;
    type CatalogWatch = SessionCatalogWatcher;

    fn capabilities(&self) -> SourceCapabilities {
        *self
            .capabilities
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    async fn negotiate(&self, request: BudgetRequest) -> Result<SourceCapabilities, SourceError> {
        let dedicated = DEDICATED;
        let watches = request
            .activity_targets
            .div_ceil(dedicated.max_watch_targets)
            .max(1);
        let subscriptions = self
            .client
            .open_session_subscriptions(bcode_session_models::SessionSubscriptionBudgets {
                live: 0,
                windows: 0,
                activity: u16::try_from(watches).unwrap_or(u16::MAX),
                plugins: 0,
            })
            .await
            .map_err(|error| client_error(&error))?;
        *self
            .negotiated
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(request);
        let granted = SourceCapabilities {
            max_activity_watches: usize::from(
                subscriptions.capabilities().activity.max_subscriptions,
            ),
            ..dedicated
        };
        *self
            .multiplexed
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(Multiplexed {
            subscriptions,
            watches: Mutex::default(),
        }));
        *self
            .capabilities
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = granted;
        Ok(granted)
    }

    async fn list_catalog_page(
        &self,
        scope: SessionDiscoveryScope,
        query: SessionCatalogQuery,
        cursor: Option<SessionCatalogCursor>,
        limit: usize,
    ) -> Result<SessionCatalogPage, SourceError> {
        self.client
            .list_sessions_page_with_scope(scope, query, cursor, limit)
            .await
            .map_err(|error| client_error(&error))
    }

    async fn watch_catalog(
        &self,
        scope: SessionDiscoveryScope,
    ) -> Result<Self::CatalogWatch, SourceError> {
        self.client
            .watch_session_catalog_with_scope(scope)
            .await
            .map_err(|error| client_error(&error))
    }

    async fn next_catalog_change(
        &self,
        mut watch: Self::CatalogWatch,
    ) -> (Self::CatalogWatch, Result<CatalogChange, SourceError>) {
        // Deltas are conservative: a named session may have been removed, which a re-read of
        // that session reveals, so removals are not reported separately.
        let result = watch
            .next_change()
            .await
            .map(|change| CatalogChange {
                revision: change.revision,
                changed: change.changed,
                removed: Vec::new(),
            })
            .map_err(|error| client_error(&error));
        (watch, result)
    }

    async fn glance_batch(&self, sessions: Vec<SessionId>) -> Result<GlanceBatch, SourceError> {
        let batch = self
            .client
            .session_glance(sessions)
            .await
            .map_err(|error| client_error(&error))?;
        let observed_at_ms = batch.observed_at_ms;
        // One bad entry never fails the batch: an absent session left the catalog, and any
        // other failure (damaged or unreadable state) is surfaced with the daemon's message.
        let mut out = GlanceBatch::default();
        for entry in batch.entries {
            match entry.glance {
                Ok(glance) => out.glances.push(glance_from_daemon(glance, observed_at_ms)),
                Err(failure) if failure.code == SESSION_NOT_FOUND => {
                    out.missing.push(entry.session_id);
                }
                Err(failure) => out.unavailable.push((entry.session_id, failure.message)),
            }
        }
        Ok(out)
    }

    async fn probe_subtrees(
        &self,
        sessions: Vec<SessionId>,
    ) -> Result<Vec<SubtreeProbe>, SourceError> {
        let batch = self
            .client
            .probe_session_subtrees(
                sessions,
                bcode_session_models::MAX_SESSION_SUBTREE_PROBE_ROLLUP,
            )
            .await
            .map_err(|error| client_error(&error))?;
        Ok(batch
            .entries
            .into_iter()
            .filter_map(|entry| entry.probe.ok())
            .map(subtree_from_daemon)
            .collect())
    }

    async fn query_children(
        &self,
        query: SessionChildQuery,
    ) -> Result<SessionChildPage, SourceError> {
        self.client
            .query_child_sessions(query)
            .await
            .map_err(|error| client_error(&error))
    }

    async fn session_activity(
        &self,
        session_id: SessionId,
        query: SessionActivityQuery,
    ) -> Result<SessionActivityPage, SourceError> {
        self.client
            .session_activity(session_id, query)
            .await
            .map_err(|error| client_error(&error))
    }

    async fn open_activity_watch(
        &self,
        scope: SessionActivityWatchScope,
    ) -> Result<SessionActivityWatchHandle, SourceError> {
        let Some(multiplexed) = self.multiplexed() else {
            return SessionApplication::open_activity_watch(&self.client, scope)
                .await
                .map_err(application_error);
        };
        let subscription = multiplexed
            .subscriptions
            .subscribe(bcode_session_models::SessionSubscriptionTarget::Activity { scope })
            .await
            .map_err(|error| client_error(&error))?;
        // A connection-local identity; deliveries are re-labelled with it.
        let handle = SessionActivityWatchHandle {
            watch_id: SessionId::new(),
            epoch: SessionId::new(),
        };
        multiplexed
            .watches
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                handle.watch_id,
                Arc::new(futures::lock::Mutex::new(subscription)),
            );
        Ok(handle)
    }

    async fn pull_activity_watch(
        &self,
        handle: SessionActivityWatchHandle,
    ) -> Result<SessionActivityWatchDelivery, SourceError> {
        let Some(watch) = self.watch(handle) else {
            return SessionApplication::pull_activity_watch(&self.client, handle)
                .await
                .map_err(application_error);
        };
        let mut subscription = watch.lock().await;
        loop {
            match subscription.recv().await.map(|delivery| delivery.payload) {
                Some(bcode_session_models::SessionSubscriptionPayload::Activity {
                    mut delivery,
                }) => {
                    delivery.handle = handle;
                    return Ok(delivery);
                }
                Some(
                    bcode_session_models::SessionSubscriptionPayload::Window { .. }
                    | bcode_session_models::SessionSubscriptionPayload::PluginNotifications {
                        ..
                    },
                ) => {}
                Some(bcode_session_models::SessionSubscriptionPayload::Ended { .. }) | None => {
                    drop(subscription);
                    self.forget(handle);
                    return Err(SourceError::Closed);
                }
            }
        }
    }

    async fn close_activity_watch(
        &self,
        handle: SessionActivityWatchHandle,
    ) -> Result<bool, SourceError> {
        // Dropping the last reference to a multiplexed watch unsubscribes it.
        if self.forget(handle) {
            return Ok(true);
        }
        SessionApplication::close_activity_watch(&self.client, handle)
            .await
            .map_err(application_error)
    }

    async fn milestones(
        &self,
        session_id: SessionId,
        query: SessionMilestoneQuery,
    ) -> Result<SessionMilestonePage, SourceError> {
        self.client
            .session_milestones(session_id, query)
            .await
            .map_err(|error| client_error(&error))
    }

    async fn open_window(
        &self,
        session_id: SessionId,
        request: ProjectionWindowRequest,
    ) -> Result<Self::Window, SourceError> {
        self.client
            .watch_session_projection_window(session_id, request)
            .await
            .map_err(|error| client_error(&error))
    }
}

/// Map a daemon glance onto Atlas's card-band data.
fn glance_from_daemon(
    glance: bcode_session_models::SessionGlance,
    observed_at_ms: u64,
) -> SessionGlance {
    let usage = glance.usage.as_ref();
    #[allow(clippy::cast_precision_loss)]
    let cost_usd = usage
        .and_then(|usage| usage.totals_micros.get("USD"))
        .map(|micros| *micros as f64 / 1_000_000.0);
    SessionGlance {
        session_id: glance.session_id,
        current_operation: glance
            .activity
            .evidence
            .as_ref()
            .and_then(|evidence| evidence.current_operation.clone()),
        states: glance.activity.states,
        model: glance
            .model
            .map(|model| model.display_name.unwrap_or(model.model_id)),
        tokens: usage.map(|usage| usage.cumulative_metered_tokens),
        cost_usd,
        last_result_preview: glance.preview.map(|preview| preview.text),
        // A count past the probed window is only a lower bound, so it is not reported.
        child_count: (!glance.children.more).then_some(u64::from(glance.children.observed)),
        pending_interactions: Some(glance.pending_interactions),
        observed_at_ms,
    }
}

/// Map a daemon probe onto Atlas's subtree roll-up.
///
/// The daemon rolls up one level only, so a probe covers the whole subtree just when the
/// session has no children at all.
fn subtree_from_daemon(probe: bcode_session_models::SessionSubtreeProbe) -> SubtreeProbe {
    use bcode_session_models::SessionActivityState as State;
    let rollup = probe.rollup;
    let mut states = probe.activity.states;
    for (count, state) in [
        (rollup.running, State::Running),
        (rollup.queued, State::Queued),
        (rollup.waiting, State::PermissionWait),
        (rollup.failed, State::Failed),
        (rollup.idle, State::Idle),
        (rollup.unknown, State::Unknown),
    ] {
        if count > 0 && !states.contains(&state) {
            states.push(state);
        }
    }
    SubtreeProbe {
        session_id: probe.session_id,
        child_count: (!rollup.more).then_some(u64::from(rollup.observed)),
        has_descendants: probe.has_descendants,
        aggregate_states: states,
        complete: rollup.complete && !rollup.more && rollup.observed == 0,
    }
}

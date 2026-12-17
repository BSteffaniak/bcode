//! The data source over the daemon client.
//!
//! Every call maps onto a bounded, non-mutating client operation, including the glance batch
//! and catalog deltas described in `docs/atlas-daemon-contracts.md`. Contracts not wired here
//! use the trait's fallbacks.

use bcode_client::{BcodeClient, ClientError, SessionCatalogWatcher, SessionWatcher};
use bcode_session_models::{
    ProjectionWindowRequest, SessionActivityPage, SessionActivityQuery,
    SessionActivityWatchDelivery, SessionActivityWatchHandle, SessionActivityWatchScope,
    SessionApplication, SessionApplicationFailure, SessionCatalogCursor, SessionCatalogPage,
    SessionCatalogQuery, SessionChildPage, SessionChildQuery, SessionDiscoveryScope, SessionId,
    SessionMilestonePage, SessionMilestoneQuery,
};

use crate::source::{
    AtlasDataSource, CatalogChange, SessionGlance, SourceCapabilities, SourceError, SubtreeProbe,
};

fn client_error(error: &ClientError) -> SourceError {
    SourceError::failed("client", error.to_string())
}

fn application_error(failure: SessionApplicationFailure) -> SourceError {
    SourceError::Failed {
        code: failure.code,
        message: failure.message,
    }
}

/// [`AtlasDataSource`] over a [`BcodeClient`].
#[derive(Debug, Clone)]
pub struct ClientDataSource {
    client: BcodeClient,
    capabilities: SourceCapabilities,
}

impl ClientDataSource {
    /// A source over `client` with today's daemon limits.
    #[must_use]
    pub const fn new(client: BcodeClient) -> Self {
        Self {
            client,
            capabilities: SourceCapabilities {
                glance_batch: Some(bcode_session_models::MAX_SESSION_GLANCE_BATCH),
                catalog_deltas: true,
                subtree_probe: Some(bcode_session_models::MAX_SESSION_SUBTREE_PROBE_BATCH),
                ..SourceCapabilities::CURRENT_DAEMON
            },
        }
    }

    /// The underlying client, for operations outside Atlas's data loading.
    #[must_use]
    pub const fn client(&self) -> &BcodeClient {
        &self.client
    }
}

impl AtlasDataSource for ClientDataSource {
    type Window = SessionWatcher;
    type CatalogWatch = SessionCatalogWatcher;

    fn capabilities(&self) -> SourceCapabilities {
        self.capabilities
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

    async fn glance_batch(
        &self,
        sessions: Vec<SessionId>,
    ) -> Result<Vec<SessionGlance>, SourceError> {
        let batch = self
            .client
            .session_glance(sessions)
            .await
            .map_err(|error| client_error(&error))?;
        let observed_at_ms = batch.observed_at_ms;
        // Failed entries are omitted so the caller keeps its best cached tier for them.
        Ok(batch
            .entries
            .into_iter()
            .filter_map(|entry| entry.glance.ok())
            .map(|glance| glance_from_daemon(glance, observed_at_ms))
            .collect())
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
        SessionApplication::open_activity_watch(&self.client, scope)
            .await
            .map_err(application_error)
    }

    async fn pull_activity_watch(
        &self,
        handle: SessionActivityWatchHandle,
    ) -> Result<SessionActivityWatchDelivery, SourceError> {
        SessionApplication::pull_activity_watch(&self.client, handle)
            .await
            .map_err(application_error)
    }

    async fn close_activity_watch(
        &self,
        handle: SessionActivityWatchHandle,
    ) -> Result<bool, SourceError> {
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

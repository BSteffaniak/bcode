//! The data source over the daemon client's current APIs.
//!
//! Every call maps onto an existing bounded, non-mutating client operation. Optional
//! contracts the daemon does not offer yet (glance batches, catalog deltas, subtree probes and
//! budget negotiation) use the trait's fallbacks, and the advertised
//! [`SourceCapabilities::CURRENT_DAEMON`] limits keep the coordinator within today's admission
//! budgets.

use bcode_client::{BcodeClient, ClientError, SessionCatalogWatcher, SessionWatcher};
use bcode_session_models::{
    ProjectionWindowRequest, SessionActivityPage, SessionActivityQuery,
    SessionActivityWatchDelivery, SessionActivityWatchHandle, SessionActivityWatchScope,
    SessionApplication, SessionApplicationFailure, SessionCatalogCursor, SessionCatalogPage,
    SessionCatalogQuery, SessionChildPage, SessionChildQuery, SessionDiscoveryScope, SessionId,
    SessionMilestonePage, SessionMilestoneQuery,
};

use crate::source::{AtlasDataSource, CatalogChange, SourceCapabilities, SourceError};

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
            capabilities: SourceCapabilities::CURRENT_DAEMON,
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
        let result = watch
            .next_revision()
            .await
            .map(|revision| CatalogChange {
                revision,
                changed: None,
                removed: Vec::new(),
            })
            .map_err(|error| client_error(&error));
        (watch, result)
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

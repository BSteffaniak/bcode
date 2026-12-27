//! Async adapter for blocking session store operations.

use super::{
    SessionId, SessionState, SessionStore, SessionStoreError,
    catalog_updates::CatalogUpdateCoordinator, lease::SessionLeaseOwnerContext, spawn_blocking,
};
use std::{collections::BTreeMap, path::PathBuf};

/// Takeover announcements buffered for slow subscribers.
const TAKEOVER_CAPACITY: usize = 256;

#[derive(Debug, Clone)]
pub struct SessionStoreExecutor {
    store: SessionStore,
    catalog_updates: CatalogUpdateCoordinator,
    takeovers: tokio::sync::broadcast::Sender<SessionId>,
}

impl SessionStoreExecutor {
    pub fn root_path(&self) -> PathBuf {
        self.store.root().to_path_buf()
    }

    pub fn new(store: SessionStore) -> Self {
        let catalog_updates =
            CatalogUpdateCoordinator::new(store.root().to_path_buf(), store.metrics.clone());
        let (takeovers, _) = tokio::sync::broadcast::channel(TAKEOVER_CAPACITY);
        Self {
            store,
            catalog_updates,
            takeovers,
        }
    }

    /// Announce that this process took over `session_id` from an owner that ended without
    /// releasing it.
    pub(crate) fn announce_takeover(&self, session_id: SessionId) {
        let _ = self.takeovers.send(session_id);
    }

    /// Takeovers announced from now on.
    pub(crate) fn subscribe_takeovers(&self) -> tokio::sync::broadcast::Receiver<SessionId> {
        self.takeovers.subscribe()
    }

    pub(crate) fn metrics(&self) -> bcode_metrics::MetricsRegistry {
        self.store.metrics.clone()
    }

    pub(crate) const fn lease_owner(&self) -> &SessionLeaseOwnerContext {
        self.store.lease_owner()
    }

    pub async fn load_catalog_session(
        &self,
        session_id: SessionId,
    ) -> Result<Option<SessionState>, SessionStoreError> {
        let store = self.store.clone();
        spawn_blocking(move || store.load_catalog_session(session_id)).await?
    }

    pub async fn load_catalog(
        &self,
    ) -> Result<BTreeMap<SessionId, SessionState>, SessionStoreError> {
        let store = self.store.clone();
        spawn_blocking(move || store.load_catalog()).await?
    }

    /// Read one activity page with the changes that this executor has not saved yet.
    pub(crate) async fn discovery_activity_page(
        &self,
        after: Option<bcode_session_models::SessionCatalogPosition>,
        include_boundary: bool,
        limit: usize,
    ) -> Result<Vec<crate::store::SessionDiscoveryCandidate>, SessionStoreError> {
        let unsaved = self.catalog_updates.unsaved().await;
        self.store
            .activity_page_with_unsaved(after, include_boundary, limit, &unsaved)
            .await
    }

    /// Hand every session found on disk to the catalog, without waiting until it is saved.
    pub async fn scan_catalog(&self) -> Result<crate::store::CatalogBackfill, SessionStoreError> {
        let store = self.store.clone();
        let backfill = spawn_blocking(move || store.backfill_catalog()).await??;
        for summary in backfill.sessions.iter().cloned() {
            self.catalog_updates.schedule(summary).await;
        }
        Ok(backfill)
    }

    #[cfg(test)]
    pub(crate) async fn gate_catalog_persistence(
        &self,
    ) -> crate::catalog_updates::CatalogPersistGate {
        self.catalog_updates.gate_persistence().await
    }

    #[cfg(test)]
    pub(crate) fn fail_next_catalog_flush_before_commit(&self) {
        self.catalog_updates.fail_next_flush_before_commit();
    }

    #[cfg(test)]
    pub(crate) async fn pending_catalog_updates(&self) -> usize {
        self.catalog_updates.pending_len().await
    }

    pub(crate) async fn schedule_catalog_summary(
        &self,
        summary: bcode_session_models::SessionSummary,
    ) {
        self.catalog_updates.schedule(summary).await;
    }

    pub(crate) async fn delete_catalog_session(&self, session_id: SessionId, updated_at_ms: u64) {
        self.catalog_updates.delete(session_id, updated_at_ms).await;
        self.catalog_updates.flush().await;
    }

    pub(crate) async fn flush_catalog_updates(&self) {
        self.catalog_updates.flush().await;
    }

    pub(crate) async fn shutdown_catalog_updates(&self) {
        self.catalog_updates.shutdown().await;
    }

    pub(crate) async fn write_session_manifest(
        &self,
        summary: bcode_session_models::SessionSummary,
    ) -> Result<(), SessionStoreError> {
        let store = self.store.clone();
        spawn_blocking(move || store.write_session_manifest(&summary)).await?
    }
}

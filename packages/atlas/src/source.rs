//! The data-source abstraction Atlas loads sessions through.
//!
//! [`AtlasDataSource`] names every daemon operation the coordinator needs. Today's
//! implementation ([`crate::client_source`], feature `client`) maps them onto the existing
//! bounded client calls. Contracts a source need not offer are optional methods with a
//! fallback: a source advertises them through [`SourceCapabilities`], and the coordinator uses
//! them when present and the existing APIs otherwise.

use std::future::Future;

use bcode_session_models::{
    ProjectionWindowRequest, SessionActivityPage, SessionActivityQuery, SessionActivityState,
    SessionActivityWatchDelivery, SessionActivityWatchHandle, SessionActivityWatchScope,
    SessionCatalogCursor, SessionCatalogPage, SessionCatalogQuery, SessionChildPage,
    SessionChildQuery, SessionDiscoveryScope, SessionId, SessionMilestonePage,
    SessionMilestoneQuery,
};
use serde::{Deserialize, Serialize};

/// Limits and optional contracts a data source offers.
///
/// Budgets are reported by the source rather than hard-coded in Atlas, so a daemon that
/// negotiates larger budgets raises them without Atlas changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceCapabilities {
    /// Concurrent projection-window follows this client may hold.
    pub max_windows: usize,
    /// Concurrent activity watches this client may hold.
    pub max_activity_watches: usize,
    /// Activity targets per watch.
    pub max_watch_targets: usize,
    /// Direct-child windows per watch.
    pub max_watch_child_windows: usize,
    /// Largest direct-child query page.
    pub max_child_page: usize,
    /// Largest milestone page.
    pub max_milestone_page: usize,
    /// Largest catalog page Atlas requests.
    pub max_catalog_page: usize,
    /// Largest glance batch, or `None` when the source has no glance contract.
    pub glance_batch: Option<usize>,
    /// Whether catalog changes carry the changed session IDs.
    pub catalog_deltas: bool,
    /// Largest subtree-probe batch, or `None` when the source cannot probe subtrees.
    pub subtree_probe: Option<usize>,
}

impl SourceCapabilities {
    /// Baseline daemon limits: 8 server-projected observations per client, activity watches of
    /// 16 targets and 8 child windows with 64 watches per client, child pages of 1–128
    /// candidates, milestone pages of 1–200 entries, and no glance batch, catalog deltas or
    /// subtree probe (the client data source adds those three).
    pub const CURRENT_DAEMON: Self = Self {
        max_windows: 8,
        max_activity_watches: 64,
        max_watch_targets: 16,
        max_watch_child_windows: 8,
        max_child_page: 128,
        max_milestone_page: 200,
        max_catalog_page: 200,
        glance_batch: None,
        catalog_deltas: false,
        subtree_probe: None,
    };
}

/// Budgets a client asks a source to grant when subscriptions are negotiated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetRequest {
    /// Desired projection-window follows.
    pub windows: usize,
    /// Desired activity targets across all watches.
    pub activity_targets: usize,
    /// Desired glance-batch size.
    pub glance: usize,
}

/// Why a data-source operation failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
pub enum SourceError {
    /// The source does not offer this optional operation.
    #[error("{operation} is not supported by this data source")]
    Unsupported {
        /// Operation name.
        operation: String,
    },
    /// The source reported a failure.
    #[error("{code}: {message}")]
    Failed {
        /// Stable failure code.
        code: String,
        /// Normalized message.
        message: String,
    },
    /// The subscription or connection closed.
    #[error("data source subscription closed")]
    Closed,
}

impl SourceError {
    /// An [`Self::Unsupported`] error for `operation`.
    #[must_use]
    pub fn unsupported(operation: &str) -> Self {
        Self::Unsupported {
            operation: operation.to_owned(),
        }
    }

    /// A [`Self::Failed`] error.
    #[must_use]
    pub fn failed(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Failed {
            code: code.into(),
            message: message.into(),
        }
    }
}

/// One catalog change notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogChange {
    /// Catalog revision after the change.
    pub revision: u64,
    /// Sessions whose summaries changed, when the source reports catalog deltas; `None` means
    /// only the revision is known and visible pages must be re-read.
    pub changed: Option<Vec<SessionId>>,
    /// Sessions that left the catalog, when known.
    pub removed: Vec<SessionId>,
}

/// What one glance batch read.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct GlanceBatch {
    /// Glances read.
    pub glances: Vec<SessionGlance>,
    /// Sessions the source reported absent: they left the catalog.
    pub missing: Vec<SessionId>,
    /// Sessions whose glance could not be read (damaged or unreadable state), with why.
    pub unavailable: Vec<(SessionId, String)>,
}

/// Card-band data for one session.
///
/// Filled by a glance batch where the source offers one. Without it, Atlas derives the
/// activity fields from activity observations and leaves the runtime fields unknown.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SessionGlance {
    /// Observed session.
    pub session_id: SessionId,
    /// Concurrent activity facts.
    pub states: Vec<SessionActivityState>,
    /// Normalized current operation label.
    pub current_operation: Option<String>,
    /// Model display name or identifier.
    pub model: Option<String>,
    /// Cumulative metered tokens.
    pub tokens: Option<u64>,
    /// Estimated cumulative cost in US dollars, without requests that have no estimate.
    pub cost_usd: Option<f64>,
    /// Bounded preview of the latest user or assistant message.
    pub last_result_preview: Option<String>,
    /// Direct child count, when known.
    pub child_count: Option<u64>,
    /// Pending permission and input requests.
    pub pending_interactions: Option<u32>,
    /// Observation time in Unix milliseconds.
    pub observed_at_ms: u64,
}

/// Rolled-up state of one session's subtree, returned without recursion by the source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubtreeProbe {
    /// Probed session.
    pub session_id: SessionId,
    /// Direct child count, when known.
    pub child_count: Option<u64>,
    /// Whether any descendants exist, when known.
    pub has_descendants: Option<bool>,
    /// Activity facts observed in the probed part of the subtree.
    pub aggregate_states: Vec<SessionActivityState>,
    /// Whether the probe covered the whole subtree.
    pub complete: bool,
}

/// Every daemon operation Atlas uses, behind a trait so tests and other frontends can supply
/// their own implementation.
///
/// Implementations must keep every call bounded and non-mutating: no call may repair,
/// reindex, migrate or full-replay session history.
pub trait AtlasDataSource: Send + Sync + 'static {
    /// A followed projection window. The renderer pumps it into a session view.
    type Window: Send + 'static;
    /// A catalog change subscription.
    type CatalogWatch: Send + 'static;

    /// Limits and optional contracts this source offers.
    fn capabilities(&self) -> SourceCapabilities;

    /// Negotiate subscription budgets. Sources without negotiation return their fixed
    /// [`Self::capabilities`].
    ///
    /// # Errors
    ///
    /// Fails when a source that negotiates cannot obtain a grant; the default never fails.
    fn negotiate(
        &self,
        request: BudgetRequest,
    ) -> impl Future<Output = Result<SourceCapabilities, SourceError>> + Send {
        let _ = request;
        std::future::ready(Ok(self.capabilities()))
    }

    /// Read one bounded catalog page.
    ///
    /// # Errors
    ///
    /// Fails when the source cannot read the page.
    fn list_catalog_page(
        &self,
        scope: SessionDiscoveryScope,
        query: SessionCatalogQuery,
        cursor: Option<SessionCatalogCursor>,
        limit: usize,
    ) -> impl Future<Output = Result<SessionCatalogPage, SourceError>> + Send;

    /// Subscribe to catalog changes.
    ///
    /// # Errors
    ///
    /// Fails when the subscription cannot be opened.
    fn watch_catalog(
        &self,
        scope: SessionDiscoveryScope,
    ) -> impl Future<Output = Result<Self::CatalogWatch, SourceError>> + Send;

    /// Wait for the next catalog change. The watch is handed back for the next wait.
    ///
    /// # Errors
    ///
    /// The returned result is an error when the subscription fails or closes.
    fn next_catalog_change(
        &self,
        watch: Self::CatalogWatch,
    ) -> impl Future<Output = (Self::CatalogWatch, Result<CatalogChange, SourceError>)> + Send;

    /// Read one bounded page of a session's direct children.
    ///
    /// # Errors
    ///
    /// Fails when the source rejects the query or cannot read the page.
    fn query_children(
        &self,
        query: SessionChildQuery,
    ) -> impl Future<Output = Result<SessionChildPage, SourceError>> + Send;

    /// Read one bounded activity observation.
    ///
    /// # Errors
    ///
    /// Fails when the source cannot observe the session.
    fn session_activity(
        &self,
        session_id: SessionId,
        query: SessionActivityQuery,
    ) -> impl Future<Output = Result<SessionActivityPage, SourceError>> + Send;

    /// Open a non-owning activity watch.
    ///
    /// # Errors
    ///
    /// Fails when the source rejects the scope, has no capacity left or cannot be reached.
    fn open_activity_watch(
        &self,
        scope: SessionActivityWatchScope,
    ) -> impl Future<Output = Result<SessionActivityWatchHandle, SourceError>> + Send;

    /// Wait for a watch's next delivery.
    ///
    /// # Errors
    ///
    /// Fails when the watch is unknown, closed or lost.
    fn pull_activity_watch(
        &self,
        handle: SessionActivityWatchHandle,
    ) -> impl Future<Output = Result<SessionActivityWatchDelivery, SourceError>> + Send;

    /// Close an activity watch; `false` when it was already closed.
    ///
    /// # Errors
    ///
    /// Fails when the source cannot process the close.
    fn close_activity_watch(
        &self,
        handle: SessionActivityWatchHandle,
    ) -> impl Future<Output = Result<bool, SourceError>> + Send;

    /// Read one bounded milestone page.
    ///
    /// # Errors
    ///
    /// Fails when the source rejects the query or cannot read the page.
    fn milestones(
        &self,
        session_id: SessionId,
        query: SessionMilestoneQuery,
    ) -> impl Future<Output = Result<SessionMilestonePage, SourceError>> + Send;

    /// Follow a bounded projection window of a session.
    ///
    /// # Errors
    ///
    /// Fails when the source cannot open the follow, for example for lack of capacity.
    fn open_window(
        &self,
        session_id: SessionId,
        request: ProjectionWindowRequest,
    ) -> impl Future<Output = Result<Self::Window, SourceError>> + Send;

    /// Read card-band data for several sessions in one bounded request.
    ///
    /// Optional: advertised by [`SourceCapabilities::glance_batch`].
    ///
    /// # Errors
    ///
    /// The default returns [`SourceError::Unsupported`]. Implementations fail when the batch
    /// as a whole cannot be read.
    fn glance_batch(
        &self,
        sessions: Vec<SessionId>,
    ) -> impl Future<Output = Result<GlanceBatch, SourceError>> + Send {
        let _ = sessions;
        std::future::ready(Err(SourceError::unsupported("glance_batch")))
    }

    /// Probe the subtrees of several sessions without recursion.
    ///
    /// Optional: advertised by [`SourceCapabilities::subtree_probe`].
    ///
    /// # Errors
    ///
    /// The default returns [`SourceError::Unsupported`]. Implementations fail when the batch
    /// as a whole cannot be probed.
    fn probe_subtrees(
        &self,
        sessions: Vec<SessionId>,
    ) -> impl Future<Output = Result<Vec<SubtreeProbe>, SourceError>> + Send {
        let _ = sessions;
        std::future::ready(Err(SourceError::unsupported("probe_subtrees")))
    }
}

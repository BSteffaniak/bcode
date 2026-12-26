//! Portable federated search and explicit derived-state maintenance access.

use std::future::Future;

/// Search response with optional bounded canonical hydration.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ApplicationSearchResult {
    /// Provider-neutral federated result and coverage.
    pub response: crate::FederatedSessionSearchResponse,
    /// Hydrated hits, absent when hydration was not requested.
    pub hydrated_hits: Vec<crate::HydratedSessionSearchHit>,
}

/// Extensible secret-safe failure; does not imply maintenance rollback.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SearchApplicationFailure {
    /// Stable diagnostic code.
    pub code: String,
    /// Normalized public message.
    pub message: String,
}

/// Caller-bound domain search, not direct provider or persistence access.
pub trait SearchApplication: Sync {
    /// Discover enabled providers without repairing their derived state.
    ///
    /// # Errors
    ///
    /// Fails when the application cannot serve the request, for example during shutdown. Individual
    /// provider failures are reported in the response.
    fn search_providers(
        &self,
    ) -> impl Future<
        Output = Result<crate::ListSessionSearchProvidersResponse, SearchApplicationFailure>,
    > + Send;
    /// Explain deterministic routing without executing searches.
    ///
    /// # Errors
    ///
    /// Fails when the application cannot serve the request. Planning and provider failures are
    /// reported in the plan.
    fn explain_search(
        &self,
        request: crate::SessionSearchRequest,
        policy: crate::SessionSearchPlanPolicy,
        routes: Vec<crate::SessionSearchContentRoute>,
    ) -> impl Future<Output = Result<crate::SessionSearchPlan, SearchApplicationFailure>> + Send;
    /// Execute bounded non-mutating search with optional bounded hydration.
    ///
    /// # Errors
    ///
    /// Fails when the application cannot serve the request or the request is invalid. Provider and
    /// hydration failures are reported in the result.
    fn search(
        &self,
        request: crate::SessionSearchRequest,
        policy: crate::SessionSearchPlanPolicy,
        routes: Vec<crate::SessionSearchContentRoute>,
        hydrate: bool,
    ) -> impl Future<Output = Result<ApplicationSearchResult, SearchApplicationFailure>> + Send;
    /// Explicitly purge the selected provider's complete derived search state.
    /// The exact provider confirmation is checked before mutation; this is not a search page.
    /// The response reports maintenance results, not rollback or a resumable operation.
    /// Dropping the request does not prove that purge was cancelled.
    ///
    /// # Errors
    ///
    /// Fails when the provider is unavailable or does not support purge, the confirmation is
    /// rejected, or the operation or subsequent status check fails. A failure does not prove that
    /// nothing was purged.
    fn purge_search(
        &self,
        provider_id: String,
        confirmation: String,
    ) -> impl Future<
        Output = Result<crate::SessionSearchMaintenanceResponse, SearchApplicationFailure>,
    > + Send;
    /// Explicitly recreate the selected provider's derived state empty, with required confirmation.
    ///
    /// Searches find nothing there until a backfill or new commits supply records again.
    /// This delegates the provider maintenance operation rather than implicitly repairing reads.
    /// Backfill admission/status/wait/cancel below are the distinct progress-bearing lifecycle;
    /// rebuild itself does not manufacture a cancellation handle or terminal backfill result.
    ///
    /// # Errors
    ///
    /// Fails when the provider is unavailable or does not support rebuild, the confirmation is
    /// rejected, or the operation or subsequent status check fails. A failure does not prove that
    /// derived state is unchanged.
    fn rebuild_search(
        &self,
        provider_id: String,
        confirmation: String,
    ) -> impl Future<
        Output = Result<crate::SessionSearchMaintenanceResponse, SearchApplicationFailure>,
    > + Send;
    /// Admit explicitly requested complete backfill; does not report terminal completion.
    ///
    /// # Errors
    ///
    /// Fails when the request is invalid or too many operations are active. Later execution
    /// failures appear in the operation status.
    fn start_complete_search_backfill(
        &self,
        request: crate::CompleteSessionSearchBackfillRequest,
    ) -> impl Future<
        Output = Result<crate::StartSessionSearchBackfillResponse, SearchApplicationFailure>,
    > + Send;
    /// Admit one explicit incremental backfill.
    ///
    /// # Errors
    ///
    /// Fails when too many operations are active. Request validation and execution failures appear
    /// in the operation status.
    fn start_search_backfill(
        &self,
        request: crate::BackfillSessionSearchRequest,
    ) -> impl Future<
        Output = Result<crate::StartSessionSearchBackfillResponse, SearchApplicationFailure>,
    > + Send;
    /// Inspect one retained transient operation; unavailable does not retry it.
    ///
    /// # Errors
    ///
    /// Fails when the application cannot serve the request or the operation is unknown or no longer
    /// retained.
    fn search_backfill_status(
        &self,
        operation_id: String,
    ) -> impl Future<
        Output = Result<crate::SessionSearchBackfillOperationStatus, SearchApplicationFailure>,
    > + Send;
    /// Wait for a revision with the existing bounded wait policy.
    ///
    /// # Errors
    ///
    /// Fails when the application cannot serve the request, the timeout is outside 1 to 30,000 ms,
    /// or the operation is unknown or no longer retained. An elapsed wait is not an error.
    fn wait_search_backfill(
        &self,
        operation_id: String,
        after_revision: u64,
        timeout_ms: u64,
    ) -> impl Future<
        Output = Result<crate::SessionSearchBackfillOperationStatus, SearchApplicationFailure>,
    > + Send;
    /// Request cancellation through the operation owner; acknowledgement is not rollback.
    ///
    /// # Errors
    ///
    /// Fails when the application cannot serve the request or the operation is unknown or no longer
    /// retained.
    fn cancel_search_backfill(
        &self,
        operation_id: String,
    ) -> impl Future<
        Output = Result<crate::SessionSearchBackfillOperationStatus, SearchApplicationFailure>,
    > + Send;
    /// Execute one explicit bounded synchronous backfill page.
    ///
    /// # Errors
    ///
    /// Fails when the request is invalid, the provider is unavailable or cannot ingest, or catalog
    /// access or the final status check fails. Per-session failures are reported in the response.
    fn backfill_search(
        &self,
        request: crate::BackfillSessionSearchRequest,
    ) -> impl Future<Output = Result<crate::SessionSearchBackfillResponse, SearchApplicationFailure>>
    + Send;
}

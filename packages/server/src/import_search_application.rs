//! Caller-bound import and federated search delegation to existing domain owners.

use crate::ServerState;
use bcode_session_import::application::{
    ApplicationImportRequest, ApplicationImportResult, ImportApplication, ImportApplicationFailure,
};
use bcode_session_import::contract;
use bcode_session_models::ClientId;
use bcode_session_search::application::{
    ApplicationSearchResult, SearchApplication, SearchApplicationFailure,
};
use std::sync::Arc;

/// Import/search access supplied by the host after caller context verification.
pub struct ImportSearchApplicationHandle<'a> {
    state: &'a Arc<ServerState>,
    client_id: ClientId,
}
impl<'a> ImportSearchApplicationHandle<'a> {
    /// Bind an already verified caller; does not create authority or canonical state.
    #[must_use]
    pub const fn new(state: &'a Arc<ServerState>, client_id: ClientId) -> Self {
        Self { state, client_id }
    }
    fn require_running(&self) -> Result<(), (&'static str, &'static str)> {
        if self
            .state
            .shutdown_requested
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(("application_stopped", "application is shutting down"));
        }
        Ok(())
    }
    /// Call one operation of the aggregated session-import contract.
    async fn import_service<E: bmux_plugin_sdk::TypedServiceEndpoint>(
        &self,
        request: &E::Request,
    ) -> Result<E::Response, ImportApplicationFailure> {
        self.require_running()
            .map_err(|(code, message)| import_failure(code, message))?;
        let state = self.state;
        bcode_plugin_sdk::call_endpoint::<E, _, _>(
            |request: bcode_plugin_sdk::ServiceRequest| async move {
                match Box::pin(crate::session_import::call_import_service(
                    state,
                    &request.operation,
                    &request.payload,
                ))
                .await
                {
                    Ok(response) => bcode_plugin_sdk::ServiceResponse {
                        payload: response.payload,
                        error: response.error.map(|error| bcode_plugin_sdk::ServiceError {
                            code: error.code,
                            message: error.message,
                        }),
                    },
                    Err(error) => {
                        bcode_plugin_sdk::ServiceResponse::error(error.code, error.message)
                    }
                }
            },
            request,
        )
        .await
        .map_err(|error| import_failure(&error.code, &error.message))
    }
    fn search_running(&self) -> Result<(), SearchApplicationFailure> {
        self.require_running()
            .map_err(|(code, message)| SearchApplicationFailure {
                code: code.into(),
                message: message.into(),
            })
    }
}
fn import_failure(code: &str, message: &str) -> ImportApplicationFailure {
    ImportApplicationFailure {
        code: code.into(),
        message: message.into(),
    }
}
fn search_failure(
    error: &bcode_session_search::SessionSearchServiceError,
) -> SearchApplicationFailure {
    let code = serde_json::to_value(error.code)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| "search_failed".into());
    SearchApplicationFailure {
        code,
        message: "session search operation failed; inspect provider status before retrying".into(),
    }
}
impl ImportApplication for ImportSearchApplicationHandle<'_> {
    async fn import_sources(
        &self,
    ) -> Result<bcode_session_import::ListImportSourcesResponse, ImportApplicationFailure> {
        self.import_service::<contract::client::ListSourcesEndpoint>(&())
            .await
    }
    async fn discover_importable_sessions(
        &self,
        request: bcode_session_import::DiscoverImportableSessionsRequest,
    ) -> Result<bcode_session_import::DiscoverImportableSessionsResponse, ImportApplicationFailure>
    {
        Ok(self
            .import_service::<contract::client::DiscoverSessionsEndpoint>(
                &contract::client::DiscoverSessionsRequest { request },
            )
            .await??)
    }
    async fn load_importable_session(
        &self,
        request: bcode_session_import::LoadImportableSessionRequest,
    ) -> Result<bcode_session_import::ImportableSession, ImportApplicationFailure> {
        Ok(self
            .import_service::<contract::client::LoadSessionEndpoint>(
                &contract::client::LoadSessionRequest { request },
            )
            .await??)
    }
    async fn import_session(
        &self,
        request: ApplicationImportRequest,
    ) -> Result<ApplicationImportResult, ImportApplicationFailure> {
        self.require_running()
            .map_err(|(code, message)| import_failure(code, message))?;
        if !request.working_directory.is_absolute() {
            return Err(import_failure(
                "invalid_working_directory",
                "import working directory must be absolute",
            ));
        }
        let (session_id, warnings) = crate::session_import::import_external_session(
            self.state,
            &request.source_id,
            &request.external_session_id,
            &request.working_directory,
        )
        .await
        .map_err(|error| import_failure(error.code, &error.message))?;
        crate::session_operations::require_selected_location(self.state, session_id)
            .await
            .map_err(|error| import_failure(&error.code, &error.message))?;
        if self
            .state
            .active_session_namespace_mismatch(session_id, self.client_id)
            .await
            .is_some()
        {
            return Err(import_failure(
                "session_incompatible_active_client",
                "imported session is active for an incompatible client",
            ));
        }
        let session = self
            .state
            .sessions
            .session_summary(session_id)
            .await
            .map_err(|_| {
                import_failure(
                    "session_import_failed",
                    "imported canonical summary is unavailable",
                )
            })?;
        self.state
            .session_catalog
            .upsert_native_session(session.clone())
            .await;
        Ok(ApplicationImportResult { session, warnings })
    }
}
impl ImportSearchApplicationHandle<'_> {
    /// Import one file the caller names through its source plugin, recording `origin`.
    ///
    /// A working directory recorded in the file takes precedence over `working_directory`.
    /// Importing the same external session again with identical content returns the existing
    /// session and ignores `origin`.
    ///
    /// # Errors
    ///
    /// * `application_stopped` during shutdown.
    /// * `invalid_working_directory` when `working_directory` is relative.
    /// * `session_import_disabled` when import is turned off.
    /// * `unknown_import_source` when no enabled plugin advertises `source_id`.
    /// * `invalid_import_path` when `path` is not an absolute path to a file.
    /// * `session_import_load_failed` when the plugin cannot read or decode the file.
    /// * `session_import_invalid_source` when the plugin answers for another source or file.
    /// * `session_import_conflict` when the external session was imported with other content.
    /// * `session_import_session_required` when the file holds several sessions and
    ///   `external_session_id` names none; the message lists them.
    /// * `session_import_incomplete` when an import of the same content by an earlier version
    ///   stopped partway; delete that session before importing again.
    /// * `session_import_catalog_unavailable` when the session catalog cannot be loaded.
    /// * `session_origin_invalid` or `session_import_failed` when session creation fails.
    pub async fn import_session_file(
        &self,
        source_id: &str,
        path: &std::path::Path,
        external_session_id: Option<&str>,
        working_directory: &std::path::Path,
        origin: Option<bcode_session_models::SessionOrigin>,
    ) -> Result<ApplicationImportResult, ImportApplicationFailure> {
        self.require_running()
            .map_err(|(code, message)| import_failure(code, message))?;
        if !working_directory.is_absolute() {
            return Err(import_failure(
                "invalid_working_directory",
                "import working directory must be absolute",
            ));
        }
        let (session_id, warnings, _created) = crate::session_import::import_session_file(
            self.state,
            source_id,
            path,
            external_session_id,
            working_directory,
            origin,
        )
        .await
        .map_err(|error| import_failure(error.code, &error.message))?;
        let session = self
            .state
            .sessions
            .session_summary(session_id)
            .await
            .map_err(|_| {
                import_failure(
                    "session_import_failed",
                    "imported canonical summary is unavailable",
                )
            })?;
        self.state
            .session_catalog
            .upsert_native_session(session.clone())
            .await;
        Ok(ApplicationImportResult { session, warnings })
    }
}

impl SearchApplication for ImportSearchApplicationHandle<'_> {
    async fn search_providers(
        &self,
    ) -> Result<bcode_session_search::ListSessionSearchProvidersResponse, SearchApplicationFailure>
    {
        self.search_running()?;
        Ok(crate::session_search::list_providers(self.state).await)
    }
    async fn explain_search(
        &self,
        request: bcode_session_search::SessionSearchRequest,
        policy: bcode_session_search::SessionSearchPlanPolicy,
        routes: Vec<bcode_session_search::SessionSearchContentRoute>,
    ) -> Result<bcode_session_search::SessionSearchPlan, SearchApplicationFailure> {
        self.search_running()?;
        Ok(
            bcode_session_search::plan_session_search_with_policy_and_routes(
                &request,
                crate::session_search::list_providers(self.state).await,
                &policy,
                &routes,
            ),
        )
    }
    async fn search(
        &self,
        request: bcode_session_search::SessionSearchRequest,
        policy: bcode_session_search::SessionSearchPlanPolicy,
        routes: Vec<bcode_session_search::SessionSearchContentRoute>,
        hydrate: bool,
    ) -> Result<ApplicationSearchResult, SearchApplicationFailure> {
        self.search_running()?;
        crate::session_search_operations::search(self.state, &request, &policy, &routes, hydrate)
            .await
            .map_err(|error| search_failure(&error))
    }
    async fn purge_search(
        &self,
        provider_id: String,
        confirmation: String,
    ) -> Result<bcode_session_search::SessionSearchMaintenanceResponse, SearchApplicationFailure>
    {
        self.search_running()?;
        crate::session_search::purge_provider(self.state, &provider_id, confirmation)
            .await
            .map_err(|error| search_failure(&error))
    }
    async fn rebuild_search(
        &self,
        provider_id: String,
        confirmation: String,
    ) -> Result<bcode_session_search::SessionSearchMaintenanceResponse, SearchApplicationFailure>
    {
        self.search_running()?;
        crate::session_search::rebuild_provider(self.state, &provider_id, confirmation)
            .await
            .map_err(|error| search_failure(&error))
    }
    async fn start_complete_search_backfill(
        &self,
        request: bcode_session_search::CompleteSessionSearchBackfillRequest,
    ) -> Result<bcode_session_search::StartSessionSearchBackfillResponse, SearchApplicationFailure>
    {
        self.search_running()?;
        crate::start_complete_session_search_backfill(Arc::clone(self.state), request)
            .await
            .map_err(|error| search_failure(&error))
    }
    async fn start_search_backfill(
        &self,
        request: bcode_session_search::BackfillSessionSearchRequest,
    ) -> Result<bcode_session_search::StartSessionSearchBackfillResponse, SearchApplicationFailure>
    {
        self.search_running()?;
        crate::start_session_search_backfill(Arc::clone(self.state), request)
            .await
            .map_err(|error| search_failure(&error))
    }
    async fn search_backfill_status(
        &self,
        operation_id: String,
    ) -> Result<bcode_session_search::SessionSearchBackfillOperationStatus, SearchApplicationFailure>
    {
        self.search_running()?;
        crate::session_search_backfill_status(self.state, &operation_id)
            .await
            .map_err(|error| search_failure(&error))
    }
    async fn wait_search_backfill(
        &self,
        operation_id: String,
        after_revision: u64,
        timeout_ms: u64,
    ) -> Result<bcode_session_search::SessionSearchBackfillOperationStatus, SearchApplicationFailure>
    {
        self.search_running()?;
        crate::wait_session_search_backfill(self.state, &operation_id, after_revision, timeout_ms)
            .await
            .map_err(|error| search_failure(&error))
    }
    async fn cancel_search_backfill(
        &self,
        operation_id: String,
    ) -> Result<bcode_session_search::SessionSearchBackfillOperationStatus, SearchApplicationFailure>
    {
        self.search_running()?;
        crate::cancel_session_search_backfill(self.state, &operation_id)
            .await
            .map_err(|error| search_failure(&error))
    }
    async fn backfill_search(
        &self,
        request: bcode_session_search::BackfillSessionSearchRequest,
    ) -> Result<bcode_session_search::SessionSearchBackfillResponse, SearchApplicationFailure> {
        self.search_running()?;
        crate::session_search::backfill_provider(self.state, request)
            .await
            .map_err(|error| search_failure(&error))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn search_failure_preserves_category_without_provider_diagnostics() {
        let error = super::search_failure(&bcode_session_search::SessionSearchServiceError {
            code: bcode_session_search::SearchErrorCode::FutureVersion,
            message: "secret-provider-output".into(),
            retryable: false,
        });
        assert_eq!(error.code, "future_version");
        assert!(!error.message.contains("secret-provider-output"));
    }
}

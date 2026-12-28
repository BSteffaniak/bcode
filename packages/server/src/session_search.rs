//! Session-search provider discovery and typed service routing.

use bcode_session_search::{
    ApplySearchRecordsRequest, ApplySearchRecordsResponse, BackfillSessionSearchRequest,
    FederatedProviderContribution, FederatedProviderReport, FederatedSessionSearchResponse,
    HydratedSessionSearchHit, ListSessionSearchProvidersResponse, MAX_BACKFILL_BATCHES_PER_SESSION,
    MAX_BACKFILL_SESSIONS, MAX_FEDERATED_PROVIDERS, PurgeSessionSearchRequest,
    RebuildSessionSearchRequest, RemoveSessionSearchRequest, SearchCanonicalGeneration,
    SearchErrorCode, SearchFeature, SearchHitHydrationOutcome, SessionSearchBackfillOutcome,
    SessionSearchBackfillResponse, SessionSearchBackfillSessionResult, SessionSearchCapabilities,
    SessionSearchContentRoute, SessionSearchMaintenanceResponse, SessionSearchProviderFailure,
    SessionSearchProviderInfo, SessionSearchRequest, SessionSearchResponse,
    SessionSearchServiceError, SessionSearchStatus, aggregate_federated_search,
    plan_session_search_with_policy_and_routes,
};
use futures::future::join_all;
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Notify, RwLock};

#[cfg(test)]
mod continuation_tests;
mod scope;

use crate::ServerState;
use bcode_session_search::contract::{self, client};
use bcode_session_search::projection::PROJECTION_REVISION;
use scope::{BriefTail, ScopeCoverage, SearchScope, SessionTails};

/// How long, and under which cancellation, one provider call may run.
#[derive(Clone, Copy)]
enum ProviderCall<'a> {
    Unbounded,
    Timeout(Duration),
    Cancellable(Duration, &'a bcode_plugin_sdk::ServiceCancellation),
}

/// Call one `session-search/v1` operation on `provider_id` with its checked frames and read the
/// provider's response into the domain type `D`. A response that is not `E`'s frame, or that
/// the domain cannot represent, is an `invalid_response` service error.
async fn call_provider<E, D>(
    state: &ServerState,
    provider_id: &str,
    request: &E::Request,
    call: ProviderCall<'_>,
) -> Result<D, bcode_plugin::PluginServiceCallError>
where
    E: bmux_plugin_sdk::TypedServiceEndpoint,
    D: TryFrom<E::Response>,
    D::Error: std::fmt::Display,
{
    let request = bcode_plugin::endpoint_service_request::<E>(request)?;
    let scope = bcode_plugin::PluginInvocationScope::Global;
    let response = match call {
        ProviderCall::Unbounded => {
            state
                .plugins
                .invoke_service(
                    provider_id,
                    request.interface_id,
                    request.operation,
                    request.payload,
                )
                .await?
        }
        ProviderCall::Timeout(timeout) => {
            state
                .plugins
                .invoke_service_scoped_with_timeout(
                    provider_id,
                    request.interface_id,
                    request.operation,
                    request.payload,
                    scope,
                    timeout,
                )
                .await?
        }
        ProviderCall::Cancellable(timeout, cancellation) => {
            state
                .plugins
                .invoke_service_response_with_authority_scoped_cancellable(
                    provider_id,
                    request.interface_id,
                    request.operation,
                    request.payload,
                    scope,
                    None,
                    timeout,
                    cancellation,
                )
                .await?
        }
    };
    let response = bcode_plugin::decode_endpoint_service_response::<E>(&response)?;
    D::try_from(response).map_err(|error| bcode_plugin::PluginServiceCallError::Service {
        code: INVALID_RESPONSE.to_owned(),
        message: error.to_string(),
    })
}

/// The service error code of a provider response that does not read back.
const INVALID_RESPONSE: &str = "invalid_response";

const MAX_DIRTY_SESSION_SEARCH_SESSIONS: usize = 1_024;
const MAX_INCREMENTAL_BATCHES_PER_SESSION: usize = 16;
const INCREMENTAL_RETRY_DELAY: Duration = Duration::from_millis(100);
/// Upper bound for per-session retry backoff after repeated retryable ingestion failures.
const INCREMENTAL_RETRY_MAX_DELAY: Duration = Duration::from_mins(1);
/// Consecutive retryable failures tolerated before a dirty session is parked until new commits.
const INCREMENTAL_RETRY_MAX_ATTEMPTS: u32 = 10;
const MAINTENANCE_TIMEOUT: Duration = Duration::from_secs(30);
const MAINTENANCE_PROVIDER_SLICES_BEFORE_YIELD: usize = 1;

/// Cooperative scheduler that prevents explicit maintenance from monopolizing provider work.
///
/// Maintenance is serialized by `maintenance_gate` and excludes ordinary work through the
/// write side of `work_gate`. Tokio's `RwLock` acquires fairly, so a pending writer already
/// blocks newly arriving readers; maintenance must not additionally spin waiting for the
/// ordinary-waiter count to reach zero. Ordinary ingestion legitimately requeues incomplete
/// and retryable work, so such a spin can livelock and never admit maintenance.
#[derive(Debug)]
pub(crate) struct SessionSearchWorkScheduler {
    maintenance_gate: Mutex<()>,
    work_gate: RwLock<()>,
    /// Maximum sessions selected per historical-backfill catalog page.
    ///
    /// Production uses the portable `MAX_BACKFILL_SESSIONS` bound. Tests lower it so multi-page
    /// traversal can be exercised without materializing hundreds of persistent sessions.
    backfill_page_size: usize,
}

impl Default for SessionSearchWorkScheduler {
    fn default() -> Self {
        Self::with_backfill_page_size(MAX_BACKFILL_SESSIONS)
    }
}

impl SessionSearchWorkScheduler {
    pub(crate) fn with_backfill_page_size(backfill_page_size: usize) -> Self {
        Self {
            maintenance_gate: Mutex::default(),
            work_gate: RwLock::default(),
            backfill_page_size: backfill_page_size.clamp(1, MAX_BACKFILL_SESSIONS),
        }
    }

    const fn backfill_page_size(&self) -> usize {
        self.backfill_page_size
    }

    async fn run_ordinary<T>(&self, work: impl std::future::Future<Output = T>) -> T {
        let guard = self.work_gate.read().await;
        let result = work.await;
        drop(guard);
        result
    }

    async fn run_maintenance<T>(&self, work: impl std::future::Future<Output = T>) -> T {
        let maintenance_guard = self.maintenance_gate.lock().await;
        let work_guard = self.work_gate.write().await;
        let result = work.await;
        drop(work_guard);
        drop(maintenance_guard);
        result
    }
}

/// Run an explicit provider-owned purge and return fresh provider status.
///
/// # Errors
///
/// Returns a normalized service error when the provider is unavailable, does not advertise purge,
/// rejects the confirmation, or returns invalid status after the operation.
pub async fn purge_provider(
    state: &ServerState,
    provider_id: &str,
    confirmation: String,
) -> Result<SessionSearchMaintenanceResponse, SessionSearchServiceError> {
    invoke_provider_maintenance::<client::PurgeEndpoint>(
        state,
        provider_id,
        SearchFeature::Purge,
        &client::PurgeRequest {
            request: PurgeSessionSearchRequest {
                provider_id: provider_id.to_owned(),
                confirmation,
            }
            .into(),
        },
    )
    .await
}

/// Run an explicit provider-owned rebuild and return fresh provider status.
///
/// Rebuild recreates empty derived state. Incremental ingestion is scheduled only for sessions
/// that subsequently commit canonical mutations; historical backfill remains a separate explicit
/// maintenance workflow.
///
/// # Errors
///
/// Returns a normalized service error when the provider is unavailable, does not advertise
/// rebuild, rejects the confirmation, or returns invalid status after the operation.
pub async fn rebuild_provider(
    state: &ServerState,
    provider_id: &str,
    confirmation: String,
) -> Result<SessionSearchMaintenanceResponse, SessionSearchServiceError> {
    invoke_provider_maintenance::<client::RebuildEndpoint>(
        state,
        provider_id,
        SearchFeature::Rebuild,
        &client::RebuildRequest {
            request: RebuildSessionSearchRequest {
                provider_id: provider_id.to_owned(),
                confirmation,
            }
            .into(),
        },
    )
    .await
}

pub(crate) fn merge_complete_backfill_issues(
    aggregate: &mut Vec<bcode_session_search::CompleteSessionSearchBackfillIssueSummary>,
    sessions: &[bcode_session_search::SessionSearchBackfillSessionResult],
) {
    for session in sessions {
        let Some(error) = &session.error else {
            continue;
        };
        if let Some(issue) = aggregate.iter_mut().find(|issue| issue.code == error.code) {
            issue.count = issue.count.saturating_add(1);
            if issue.sample_session_ids.len()
                < bcode_session_search::MAX_COMPLETE_BACKFILL_ISSUE_SAMPLES
            {
                issue.sample_session_ids.push(session.session_id);
            }
            continue;
        }
        if aggregate.len() >= bcode_session_search::MAX_COMPLETE_BACKFILL_ISSUE_SAMPLES {
            continue;
        }
        aggregate.push(
            bcode_session_search::CompleteSessionSearchBackfillIssueSummary {
                code: error.code,
                count: 1,
                retryable: error.retryable,
                sample_session_ids: vec![session.session_id],
                sample_message: Some(bounded_message(&error.message)),
            },
        );
    }
}

const MAX_COMPLETE_BACKFILL_CONVERGENCE_PASSES: usize =
    bcode_session_search::MAX_COMPLETE_BACKFILL_CONVERGENCE_PASSES;

fn complete_backfill_progress(
    provider_ids: &[String],
    current_provider_id: Option<&str>,
    catalog_revision_started: u64,
    convergence_pass: usize,
    completed_providers: &[bcode_session_search::CompleteSessionSearchBackfillProviderResult],
    current_provider: Option<&bcode_session_search::CompleteSessionSearchBackfillProviderResult>,
) -> bcode_session_search::CompleteSessionSearchBackfillProgress {
    let mut providers = completed_providers.to_vec();
    if let Some(current_provider) = current_provider {
        providers.push(current_provider.clone());
    }
    let selected_sessions = providers.iter().fold(0usize, |total, provider| {
        total.saturating_add(provider.selected_sessions)
    });
    let completed_sessions = providers.iter().fold(0usize, |total, provider| {
        total.saturating_add(provider.completed_sessions)
    });
    let incomplete_sessions = providers.iter().fold(0usize, |total, provider| {
        total.saturating_add(provider.incomplete_sessions)
    });
    let failed_sessions = providers.iter().fold(0usize, |total, provider| {
        total.saturating_add(provider.failed_sessions)
    });
    bcode_session_search::CompleteSessionSearchBackfillProgress {
        provider_ids: provider_ids.to_vec(),
        current_provider_id: current_provider_id.map(str::to_owned),
        catalog_revision_started,
        convergence_pass,
        providers_completed: completed_providers.len(),
        selected_sessions,
        visited_sessions: completed_sessions
            .saturating_add(incomplete_sessions)
            .saturating_add(failed_sessions),
        completed_sessions,
        incomplete_sessions,
        failed_sessions,
        providers,
    }
}

fn terminal_complete_backfill_response(
    provider_ids: &[String],
    revision_started: u64,
    revision_completed: u64,
    convergence_passes: usize,
    cancelled: bool,
    mut providers: Vec<bcode_session_search::CompleteSessionSearchBackfillProviderResult>,
) -> bcode_session_search::CompleteSessionSearchBackfillResponse {
    if cancelled {
        let completed_ids = providers
            .iter()
            .map(|provider| provider.provider_id.clone())
            .collect::<BTreeSet<_>>();
        providers.extend(
            provider_ids
                .iter()
                .filter(|provider_id| !completed_ids.contains(*provider_id))
                .map(|provider_id| {
                    bcode_session_search::CompleteSessionSearchBackfillProviderResult {
                        provider_id: provider_id.clone(),
                        selected_sessions: 0,
                        completed_sessions: 0,
                        incomplete_sessions: 0,
                        failed_sessions: 0,
                        catalog_pages: 0,
                        issues: Vec::new(),
                        error: None,
                    }
                }),
        );
    }
    bcode_session_search::CompleteSessionSearchBackfillResponse {
        provider_ids: provider_ids.to_vec(),
        catalog_revision_started: revision_started,
        catalog_revision_completed: revision_completed,
        convergence_passes,
        cancelled,
        providers,
    }
}

fn backfill_continuation_cursor(
    starting_cursor: Option<bcode_session_search::SessionSearchBackfillCursor>,
    summaries: &[bcode_session_models::SessionSummary],
    sessions: &[SessionSearchBackfillSessionResult],
    deadline_reached: bool,
    catalog_cursor: Option<bcode_session_search::SessionSearchBackfillCursor>,
) -> Option<bcode_session_search::SessionSearchBackfillCursor> {
    if !deadline_reached {
        return catalog_cursor;
    }
    sessions
        .iter()
        .rev()
        .find(|result| result.outcome == SessionSearchBackfillOutcome::Complete)
        .and_then(|result| {
            summaries
                .iter()
                .find(|summary| summary.id == result.session_id)
        })
        .map(
            |summary| bcode_session_search::SessionSearchBackfillCursor {
                updated_at_ms: summary.updated_at_ms,
                session_id: summary.id,
            },
        )
        .or(starting_cursor)
}

/// Run explicit complete historical backfill across every selected provider.
///
/// Provider and catalog work remains bounded by the existing single-provider request. Reissuing
/// this operation is safe because each provider owns durable sequence/text checkpoints.
///
/// # Errors
///
/// Returns a normalized error when selection is invalid, search is disabled, no eligible provider
/// exists or too many do, catalog discovery fails, or the final response fails validation.
pub fn complete_backfill<'a>(
    state: &'a ServerState,
    request: bcode_session_search::CompleteSessionSearchBackfillRequest,
    cancellation: &'a bcode_plugin_sdk::ServiceCancellation,
    progress: Option<
        &'a (dyn Fn(bcode_session_search::CompleteSessionSearchBackfillProgress) + Send + Sync),
    >,
) -> std::pin::Pin<
    Box<
        dyn std::future::Future<
                Output = Result<
                    bcode_session_search::CompleteSessionSearchBackfillResponse,
                    SessionSearchServiceError,
                >,
            > + Send
            + 'a,
    >,
> {
    Box::pin(complete_backfill_inner(
        state,
        request,
        cancellation,
        progress,
    ))
}

#[allow(clippy::too_many_lines)]
async fn complete_backfill_inner(
    state: &ServerState,
    request: bcode_session_search::CompleteSessionSearchBackfillRequest,
    cancellation: &bcode_plugin_sdk::ServiceCancellation,
    progress: Option<
        &(dyn Fn(bcode_session_search::CompleteSessionSearchBackfillProgress) + Send + Sync),
    >,
) -> Result<bcode_session_search::CompleteSessionSearchBackfillResponse, SessionSearchServiceError>
{
    request
        .validate()
        .map_err(|error| SessionSearchServiceError {
            code: SearchErrorCode::InvalidRequest,
            message: bounded_message(&error.to_string()),
            retryable: false,
        })?;
    if !state.session_search_enabled {
        return Err(SessionSearchServiceError {
            code: SearchErrorCode::ProviderUnavailable,
            message: "session search is globally disabled".to_owned(),
            retryable: false,
        });
    }
    let inventory = list_providers(state).await;
    let mut provider_ids = inventory
        .providers
        .into_iter()
        .filter(|provider| {
            provider
                .capabilities
                .features
                .contains(&SearchFeature::HistoricalBackfill)
                && request
                    .provider_id
                    .as_ref()
                    .is_none_or(|selected| selected == &provider.plugin_id)
        })
        .map(|provider| provider.plugin_id)
        .collect::<Vec<_>>();
    provider_ids.sort();
    if provider_ids.len() > bcode_session_search::MAX_COMPLETE_BACKFILL_PROVIDERS {
        return Err(SessionSearchServiceError {
            code: SearchErrorCode::QuotaExceeded,
            message: "too many enabled session-search providers for one complete backfill"
                .to_owned(),
            retryable: false,
        });
    }
    if provider_ids.is_empty() {
        return Err(SessionSearchServiceError {
            code: SearchErrorCode::ProviderUnavailable,
            message: request.provider_id.map_or_else(
                || "no enabled session-search provider supports historical backfill".to_owned(),
                |provider_id| {
                    format!("session-search provider '{provider_id}' is not enabled and ready")
                },
            ),
            retryable: false,
        });
    }

    state
        .sessions
        .wait_catalog_loaded()
        .await
        .map_err(|error| SessionSearchServiceError {
            code: SearchErrorCode::ProviderUnavailable,
            message: bounded_message(&error.to_string()),
            retryable: true,
        })?;
    let revision_started = state.session_catalog.revision();
    let mut pass_started_revision = revision_started;
    let mut convergence_passes = 0;
    let mut providers = Vec::new();
    loop {
        convergence_passes += 1;
        providers.clear();
        if let Some(progress) = progress {
            progress(complete_backfill_progress(
                &provider_ids,
                None,
                revision_started,
                convergence_passes,
                &providers,
                None,
            ));
        }
        for provider_id in &provider_ids {
            if let Some(progress) = progress {
                progress(complete_backfill_progress(
                    &provider_ids,
                    Some(provider_id),
                    revision_started,
                    convergence_passes,
                    &providers,
                    None,
                ));
            }
            let mut cursor = None;
            let mut aggregate = bcode_session_search::CompleteSessionSearchBackfillProviderResult {
                provider_id: provider_id.clone(),
                selected_sessions: 0,
                completed_sessions: 0,
                incomplete_sessions: 0,
                failed_sessions: 0,
                catalog_pages: 0,
                issues: Vec::new(),
                error: None,
            };
            let mut selected_session_ids = BTreeSet::new();
            let mut completed_session_ids = BTreeSet::new();
            let mut incomplete_session_ids = BTreeSet::new();
            let mut failed_session_ids = BTreeSet::new();
            loop {
                if cancellation.is_cancelled() {
                    break;
                }
                let response = Box::pin(state.session_search_work.run_maintenance(
                    backfill_provider_with_cancellation(
                        state,
                        BackfillSessionSearchRequest {
                            provider_id: provider_id.clone(),
                            session_ids: request.session_ids.clone(),
                            after_timestamp_ms: request.after_timestamp_ms,
                            before_timestamp_ms: request.before_timestamp_ms,
                            cursor,
                            deadline_ms: request.slice_deadline_ms,
                        },
                        Some(cancellation),
                    ),
                ))
                .await;
                if cancellation.is_cancelled() {
                    break;
                }
                match response {
                    Ok(response) => {
                        for session in &response.sessions {
                            selected_session_ids.insert(session.session_id);
                            match session.outcome {
                                SessionSearchBackfillOutcome::Complete => {
                                    completed_session_ids.insert(session.session_id);
                                    incomplete_session_ids.remove(&session.session_id);
                                    failed_session_ids.remove(&session.session_id);
                                }
                                SessionSearchBackfillOutcome::Incomplete => {
                                    if !completed_session_ids.contains(&session.session_id) {
                                        incomplete_session_ids.insert(session.session_id);
                                    }
                                    failed_session_ids.remove(&session.session_id);
                                }
                                SessionSearchBackfillOutcome::Failed => {
                                    if !completed_session_ids.contains(&session.session_id) {
                                        failed_session_ids.insert(session.session_id);
                                    }
                                    incomplete_session_ids.remove(&session.session_id);
                                }
                            }
                        }
                        aggregate.selected_sessions = selected_session_ids.len();
                        aggregate.completed_sessions = completed_session_ids.len();
                        aggregate.incomplete_sessions = incomplete_session_ids.len();
                        aggregate.failed_sessions = failed_session_ids.len();
                        merge_complete_backfill_issues(&mut aggregate.issues, &response.sessions);
                        aggregate.catalog_pages = aggregate.catalog_pages.saturating_add(1);
                        let needs_continuation = response.next_cursor.is_some()
                            || response.deadline_reached
                            || response.incomplete_sessions > 0;
                        let made_progress = response.sessions.iter().any(|session| {
                            session.batches_applied > 0
                                || matches!(session.outcome, SessionSearchBackfillOutcome::Complete)
                        });
                        cursor = response.next_cursor;
                        if needs_continuation && !made_progress {
                            aggregate.error = Some(SessionSearchServiceError {
                                code: SearchErrorCode::DeadlineExceeded,
                                message: "backfill slice reached its deadline before making progress; increase the per-slice deadline and explicitly re-invoke backfill"
                                    .to_owned(),
                                retryable: true,
                            });
                        }
                        if let Some(progress) = progress {
                            progress(complete_backfill_progress(
                                &provider_ids,
                                Some(provider_id),
                                revision_started,
                                convergence_passes,
                                &providers,
                                Some(&aggregate),
                            ));
                        }
                        if !needs_continuation || aggregate.error.is_some() {
                            break;
                        }
                        for _ in 0..MAINTENANCE_PROVIDER_SLICES_BEFORE_YIELD {
                            tokio::task::yield_now().await;
                        }
                    }
                    Err(error) => {
                        aggregate.error = Some(error);
                        if let Some(progress) = progress {
                            progress(complete_backfill_progress(
                                &provider_ids,
                                Some(provider_id),
                                revision_started,
                                convergence_passes,
                                &providers,
                                Some(&aggregate),
                            ));
                        }
                        break;
                    }
                }
            }
            providers.push(aggregate);
            if let Some(progress) = progress {
                progress(complete_backfill_progress(
                    &provider_ids,
                    None,
                    revision_started,
                    convergence_passes,
                    &providers,
                    None,
                ));
            }
            if cancellation.is_cancelled() {
                break;
            }
        }
        let revision_completed = state.session_catalog.revision();
        let terminal_provider_outcome = providers.iter().any(|provider| {
            provider.error.is_some()
                || provider.failed_sessions > 0
                || provider.incomplete_sessions > 0
        });
        if cancellation.is_cancelled()
            || terminal_provider_outcome
            || revision_completed == pass_started_revision
            || convergence_passes >= MAX_COMPLETE_BACKFILL_CONVERGENCE_PASSES
        {
            if !cancellation.is_cancelled()
                && !terminal_provider_outcome
                && revision_completed != pass_started_revision
            {
                for provider in &mut providers {
                    provider.error = Some(SessionSearchServiceError {
                        code: SearchErrorCode::StaleIndex,
                        message: "session catalog continued changing during bounded convergence; rerun explicit backfill"
                            .to_owned(),
                        retryable: true,
                    });
                }
            }
            let response = terminal_complete_backfill_response(
                &provider_ids,
                revision_started,
                revision_completed,
                convergence_passes,
                cancellation.is_cancelled(),
                providers,
            );
            response
                .validate()
                .map_err(|error| SessionSearchServiceError {
                    code: SearchErrorCode::Internal,
                    message: bounded_message(&error.to_string()),
                    retryable: false,
                })?;
            return Ok(response);
        }
        pass_started_revision = revision_completed;
    }
}

/// Explicitly backfill selected or bounded catalog sessions into one provider.
///
/// The daemon owns canonical selection and bounded forward reads. Progress resumes from the
/// provider's durable coverage checkpoints and no full-history work is started by normal paths.
///
/// # Errors
///
/// Returns a normalized service error for an invalid request, unavailable/incompatible provider,
/// catalog failure, or inability to obtain fresh terminal provider status.
#[allow(clippy::too_many_lines)]
pub async fn backfill_provider(
    state: &ServerState,
    request: BackfillSessionSearchRequest,
) -> Result<SessionSearchBackfillResponse, SessionSearchServiceError> {
    backfill_provider_with_cancellation(state, request, None).await
}

/// Run explicit historical backfill with caller-owned cancellation.
///
/// # Errors
///
/// Returns the same normalized errors as [`backfill_provider`].
#[allow(clippy::too_many_lines)]
pub async fn backfill_provider_with_cancellation(
    state: &ServerState,
    request: BackfillSessionSearchRequest,
    cancellation: Option<&bcode_plugin_sdk::ServiceCancellation>,
) -> Result<SessionSearchBackfillResponse, SessionSearchServiceError> {
    request
        .validate()
        .map_err(|error| SessionSearchServiceError {
            code: SearchErrorCode::InvalidRequest,
            message: bounded_message(&error.to_string()),
            retryable: false,
        })?;
    if !state.session_search_enabled {
        return Err(SessionSearchServiceError {
            code: SearchErrorCode::ProviderUnavailable,
            message: "session search is globally disabled".to_owned(),
            retryable: false,
        });
    }
    let inventory = list_providers(state).await;
    let provider = inventory
        .providers
        .into_iter()
        .find(|provider| provider.plugin_id == request.provider_id)
        .ok_or_else(|| SessionSearchServiceError {
            code: SearchErrorCode::ProviderUnavailable,
            message: format!(
                "session-search provider '{}' is not loaded and ready",
                request.provider_id
            ),
            retryable: false,
        })?;
    if !provider
        .capabilities
        .features
        .contains(&SearchFeature::IncrementalIngestion)
    {
        return Err(SessionSearchServiceError {
            code: SearchErrorCode::UnsupportedQuery,
            message: format!(
                "session-search provider '{}' does not support bounded ingestion",
                request.provider_id
            ),
            retryable: false,
        });
    }

    state
        .sessions
        .wait_catalog_loaded()
        .await
        .map_err(|error| SessionSearchServiceError {
            code: SearchErrorCode::ProviderUnavailable,
            message: bounded_message(&error.to_string()),
            retryable: true,
        })?;
    let starting_cursor = request.cursor.clone();
    let page_size = state.session_search_work.backfill_page_size();
    let mut summaries = state
        .sessions
        .session_summaries_page(
            &request.session_ids,
            request.after_timestamp_ms,
            request.before_timestamp_ms,
            request
                .cursor
                .as_ref()
                .map(|cursor| (cursor.updated_at_ms, cursor.session_id)),
            page_size,
        )
        .await;
    let selection_truncated = summaries.len() > page_size;
    summaries.truncate(page_size);
    let next_cursor = selection_truncated
        .then(|| summaries.last())
        .flatten()
        .map(
            |summary| bcode_session_search::SessionSearchBackfillCursor {
                updated_at_ms: summary.updated_at_ms,
                session_id: summary.id,
            },
        );

    let started = Instant::now();
    let deadline = started + Duration::from_millis(request.deadline_ms);
    let selected_sessions = summaries.len();
    let mut sessions = Vec::with_capacity(selected_sessions);
    for summary in &summaries {
        if cancellation.is_some_and(bcode_plugin_sdk::ServiceCancellation::is_cancelled)
            || Instant::now() >= deadline
        {
            break;
        }
        let session_id = summary.id;
        match state.sessions.session_health(session_id).await {
            bcode_session::SessionHealth::Migratable { source, target }
            | bcode_session::SessionHealth::BlockedOwner { source, target, .. } => {
                sessions.push(SessionSearchBackfillSessionResult {
                    session_id,
                    outcome: SessionSearchBackfillOutcome::Failed,
                    batches_applied: 0,
                    indexed_through_sequence: provider
                        .status
                        .coverage
                        .iter()
                        .find(|coverage| coverage.generation.session_id == session_id)
                        .and_then(|coverage| coverage.indexed_through_sequence),
                    canonical_tail_sequence: None,
                    error: Some(SessionSearchServiceError {
                        code: SearchErrorCode::MigrationRequired,
                        message: format!(
                            "canonical session writer epoch {source} requires explicit migration to {target} before search backfill"
                        ),
                        retryable: false,
                    }),
                });
                continue;
            }
            bcode_session::SessionHealth::WriterIncompatible { actual, expected } => {
                sessions.push(SessionSearchBackfillSessionResult {
                    session_id,
                    outcome: SessionSearchBackfillOutcome::Failed,
                    batches_applied: 0,
                    indexed_through_sequence: None,
                    canonical_tail_sequence: None,
                    error: Some(SessionSearchServiceError {
                        code: SearchErrorCode::FutureVersion,
                        message: format!(
                            "canonical session writer epoch {actual:?} is incompatible with expected epoch {expected}; upgrade Bcode before search backfill"
                        ),
                        retryable: false,
                    }),
                });
                continue;
            }
            bcode_session::SessionHealth::NotFound => {
                sessions.push(SessionSearchBackfillSessionResult {
                    session_id,
                    outcome: SessionSearchBackfillOutcome::Failed,
                    batches_applied: 0,
                    indexed_through_sequence: None,
                    canonical_tail_sequence: None,
                    error: Some(SessionSearchServiceError {
                        code: SearchErrorCode::ProviderUnavailable,
                        message: "canonical session is missing; locate or restore it before search backfill".to_owned(),
                        retryable: false,
                    }),
                });
                continue;
            }
            bcode_session::SessionHealth::Ready
            | bcode_session::SessionHealth::DegradedReadOnly { .. }
            | bcode_session::SessionHealth::ProjectionStale { .. }
            | bcode_session::SessionHealth::RepairRequired { .. } => {}
        }
        if state.session_migrations.is_active(session_id).await {
            sessions.push(SessionSearchBackfillSessionResult {
                session_id,
                outcome: SessionSearchBackfillOutcome::Failed,
                batches_applied: 0,
                indexed_through_sequence: provider
                    .status
                    .coverage
                    .iter()
                    .find(|coverage| coverage.generation.session_id == session_id)
                    .and_then(|coverage| coverage.indexed_through_sequence),
                canonical_tail_sequence: None,
                error: Some(SessionSearchServiceError {
                    code: SearchErrorCode::ProviderUnavailable,
                    message: "canonical session migration is active; retry backfill after migration reaches a terminal outcome".to_owned(),
                    retryable: true,
                }),
            });
            continue;
        }
        if let Some(root) = state.sessions.session_store_root()
            && bcode_session::lease::session_maintenance_is_active(&root, session_id).map_err(
                |error| SessionSearchServiceError {
                    code: SearchErrorCode::ProviderUnavailable,
                    message: bounded_message(&error.to_string()),
                    retryable: true,
                },
            )?
        {
            sessions.push(SessionSearchBackfillSessionResult {
                session_id,
                outcome: SessionSearchBackfillOutcome::Failed,
                batches_applied: 0,
                indexed_through_sequence: provider
                    .status
                    .coverage
                    .iter()
                    .find(|coverage| coverage.generation.session_id == session_id)
                    .and_then(|coverage| coverage.indexed_through_sequence),
                canonical_tail_sequence: None,
                error: Some(SessionSearchServiceError {
                    code: SearchErrorCode::ProviderUnavailable,
                    message: "canonical session maintenance is active; retry backfill after repair/reindex reaches a terminal outcome".to_owned(),
                    retryable: true,
                }),
            });
            continue;
        }
        let result = ingest_provider_pages(
            state,
            session_id,
            summary,
            &provider,
            MAX_BACKFILL_BATCHES_PER_SESSION,
            Some(deadline),
            false,
            cancellation,
        )
        .await;
        let session_result = match result {
            Ok(progress) => SessionSearchBackfillSessionResult {
                session_id,
                outcome: if progress.complete {
                    SessionSearchBackfillOutcome::Complete
                } else {
                    SessionSearchBackfillOutcome::Incomplete
                },
                batches_applied: progress.batches_applied,
                indexed_through_sequence: progress.indexed_through_sequence,
                canonical_tail_sequence: progress.canonical_tail_sequence,
                error: None,
            },
            Err(error) => {
                let indexed_before = provider
                    .status
                    .coverage
                    .iter()
                    .find(|coverage| coverage.generation.session_id == session_id)
                    .and_then(|coverage| coverage.indexed_through_sequence);
                failed_backfill_result(
                    state,
                    session_id,
                    &request.provider_id,
                    indexed_before,
                    error,
                )
                .await
            }
        };
        let incomplete = session_result.outcome == SessionSearchBackfillOutcome::Incomplete;
        sessions.push(session_result);
        if incomplete {
            break;
        }
    }
    let deadline_reached = sessions.len() < selected_sessions || Instant::now() >= deadline;
    let continuation_cursor = backfill_continuation_cursor(
        starting_cursor,
        &summaries,
        &sessions,
        deadline_reached,
        next_cursor,
    );
    let next_cursor = continuation_cursor;
    let completed_sessions = sessions
        .iter()
        .filter(|result| result.outcome == SessionSearchBackfillOutcome::Complete)
        .count();
    let incomplete_sessions = sessions
        .iter()
        .filter(|result| result.outcome == SessionSearchBackfillOutcome::Incomplete)
        .count()
        .saturating_add(selected_sessions.saturating_sub(sessions.len()));
    let failed_sessions = sessions
        .iter()
        .filter(|result| result.outcome == SessionSearchBackfillOutcome::Failed)
        .count();
    state.metrics.record_histogram(
        "server.session_search.backfill_selected_sessions",
        u64::try_from(selected_sessions).unwrap_or(u64::MAX),
    );
    state.metrics.record_histogram(
        "server.session_search.backfill_elapsed_ms",
        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    );
    if deadline_reached {
        state
            .metrics
            .increment_counter("server.session_search.backfill_deadline_total");
    }
    let status = provider_status(state, &request.provider_id).await?;
    Ok(SessionSearchBackfillResponse {
        provider_id: request.provider_id,
        selected_sessions,
        selection_truncated,
        next_cursor,
        completed_sessions,
        incomplete_sessions,
        failed_sessions,
        deadline_reached,
        elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        sessions,
        status,
    })
}

/// Describe one session whose ingestion ended with `error`, keeping the batches applied before it.
///
/// A provider call that ran into the deadline may still have been applied, so that case reads the
/// provider's durable checkpoint again.
async fn failed_backfill_result(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
    provider_id: &str,
    indexed_before: Option<u64>,
    error: IngestionError,
) -> SessionSearchBackfillSessionResult {
    let (batches_applied, confirmed) = error.confirmed.map_or((0, indexed_before), |confirmed| {
        (
            confirmed.batches_applied,
            confirmed.indexed_through_sequence,
        )
    });
    if !error.deadline_reached() {
        return SessionSearchBackfillSessionResult {
            session_id,
            outcome: SessionSearchBackfillOutcome::Failed,
            batches_applied,
            indexed_through_sequence: confirmed,
            canonical_tail_sequence: None,
            error: Some(SessionSearchServiceError {
                code: if error.retryable_error() {
                    SearchErrorCode::ProviderUnavailable
                } else {
                    SearchErrorCode::InvalidRequest
                },
                message: bounded_message(&error.to_string()),
                retryable: error.retryable_error(),
            }),
        };
    }
    let durable = provider_status(state, provider_id)
        .await
        .ok()
        .and_then(|status| {
            status
                .coverage
                .into_iter()
                .find(|coverage| coverage.generation.session_id == session_id)
                .and_then(|coverage| coverage.indexed_through_sequence)
        });
    SessionSearchBackfillSessionResult {
        session_id,
        outcome: SessionSearchBackfillOutcome::Incomplete,
        batches_applied: batches_applied.saturating_add(usize::from(durable > confirmed)),
        indexed_through_sequence: durable.or(confirmed),
        canonical_tail_sequence: canonical_session_tail(state, session_id)
            .await
            .ok()
            .flatten(),
        error: None,
    }
}

async fn invoke_provider_maintenance<E>(
    state: &ServerState,
    provider_id: &str,
    required_feature: SearchFeature,
    request: &E::Request,
) -> Result<SessionSearchMaintenanceResponse, SessionSearchServiceError>
where
    E: bmux_plugin_sdk::TypedServiceEndpoint,
{
    let operation_id = E::OPERATION;
    let operation = operation_id.as_str();
    if !state.session_search_enabled {
        return Err(SessionSearchServiceError {
            code: SearchErrorCode::ProviderUnavailable,
            message: "session search is globally disabled".to_owned(),
            retryable: false,
        });
    }
    let capabilities = provider_capabilities(state, provider_id).await?;
    if !capabilities.features.contains(&required_feature) {
        return Err(SessionSearchServiceError {
            code: SearchErrorCode::UnsupportedQuery,
            message: format!(
                "session-search provider '{provider_id}' does not support {operation} maintenance"
            ),
            retryable: false,
        });
    }
    call_provider::<E, E::Response>(
        state,
        provider_id,
        request,
        ProviderCall::Timeout(MAINTENANCE_TIMEOUT),
    )
    .await
    .map_err(|error| maintenance_call_error(&error))?;
    let status = provider_status(state, provider_id).await?;
    Ok(SessionSearchMaintenanceResponse {
        provider_id: provider_id.to_owned(),
        operation: operation.to_owned(),
        status,
    })
}

async fn provider_capabilities(
    state: &ServerState,
    provider_id: &str,
) -> Result<SessionSearchCapabilities, SessionSearchServiceError> {
    let registered = state
        .plugins
        .registry()
        .service_registry()
        .providers_for(contract::INTERFACE_ID_STR)
        .is_some_and(|providers| providers.contains(provider_id));
    if !registered {
        return Err(SessionSearchServiceError {
            code: SearchErrorCode::ProviderUnavailable,
            message: format!("session-search provider '{provider_id}' is not loaded"),
            retryable: false,
        });
    }
    let capabilities: SessionSearchCapabilities = call_provider::<client::CapabilitiesEndpoint, _>(
        state,
        provider_id,
        &(),
        ProviderCall::Unbounded,
    )
    .await
    .map_err(|error| maintenance_call_error(&error))?;
    if capabilities.provider_id != provider_id {
        return Err(SessionSearchServiceError {
            code: SearchErrorCode::InvalidRequest,
            message: "provider capability identity does not match selected plugin".to_owned(),
            retryable: false,
        });
    }
    capabilities
        .validate()
        .map_err(|error| SessionSearchServiceError {
            code: SearchErrorCode::FutureVersion,
            message: bounded_message(&error.to_string()),
            retryable: false,
        })?;
    Ok(capabilities)
}

async fn provider_status(
    state: &ServerState,
    provider_id: &str,
) -> Result<SessionSearchStatus, SessionSearchServiceError> {
    let status: SessionSearchStatus = call_provider::<client::StatusEndpoint, _>(
        state,
        provider_id,
        &(),
        ProviderCall::Unbounded,
    )
    .await
    .map_err(|error| maintenance_call_error(&error))?;
    if status.provider_id != provider_id {
        return Err(SessionSearchServiceError {
            code: SearchErrorCode::InvalidRequest,
            message: "provider status identity does not match selected plugin".to_owned(),
            retryable: false,
        });
    }
    status
        .validate()
        .map_err(|error| SessionSearchServiceError {
            code: SearchErrorCode::FutureVersion,
            message: bounded_message(&error.to_string()),
            retryable: false,
        })?;
    Ok(status)
}

fn maintenance_call_error(
    error: &bcode_plugin::PluginServiceCallError,
) -> SessionSearchServiceError {
    let (code, retryable) = match &error {
        bcode_plugin::PluginServiceCallError::ResponseDecode(_) => {
            (SearchErrorCode::FutureVersion, false)
        }
        bcode_plugin::PluginServiceCallError::Service { code, .. } if code == INVALID_RESPONSE => {
            (SearchErrorCode::FutureVersion, false)
        }
        bcode_plugin::PluginServiceCallError::RequestEncode(_) => {
            (SearchErrorCode::InvalidRequest, false)
        }
        bcode_plugin::PluginServiceCallError::Service { code, .. }
            if code == "confirmation_required" =>
        {
            (SearchErrorCode::InvalidRequest, false)
        }
        bcode_plugin::PluginServiceCallError::Invoke(
            bcode_plugin::PluginLoadError::ServiceInvocationTimeout { .. },
        ) => (SearchErrorCode::DeadlineExceeded, true),
        bcode_plugin::PluginServiceCallError::Service { .. }
        | bcode_plugin::PluginServiceCallError::Invoke(_) => {
            (SearchErrorCode::ProviderUnavailable, true)
        }
    };
    SessionSearchServiceError {
        code,
        message: bounded_message(&error.to_string()),
        retryable,
    }
}

/// Remove the records that earlier projection revisions left for a deleted session.
///
/// The caller removes the current ones last, because a provider rejects late ingestion of the
/// generation that was removed last. Returns their fingerprint.
async fn remove_outdated_projection(
    state: &ServerState,
    provider_id: &str,
    session_id: bcode_session_models::SessionId,
    canonical: &str,
) -> String {
    for earlier in earlier_generation_fingerprints(canonical) {
        // The provider refuses this when it holds another generation, which is removed later.
        let _refused = call_provider::<client::RemoveSessionEndpoint, ()>(
            state,
            provider_id,
            &client::RemoveSessionRequest {
                request: RemoveSessionSearchRequest {
                    session_id,
                    expected_generation_fingerprint: Some(earlier),
                }
                .into(),
            },
            ProviderCall::Unbounded,
        )
        .await;
    }
    projected_generation_fingerprint(canonical)
}

pub(crate) async fn remove_session_from_providers(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
    expected_generation_fingerprint: Option<String>,
) {
    if !state.session_search_enabled {
        return;
    }
    let provider_ids = state
        .plugins
        .registry()
        .service_registry()
        .providers_for(contract::INTERFACE_ID_STR)
        .cloned()
        .unwrap_or_default();
    for provider_id in provider_ids {
        let expected_generation_fingerprint = match &expected_generation_fingerprint {
            Some(canonical) => {
                Some(remove_outdated_projection(state, &provider_id, session_id, canonical).await)
            }
            None => None,
        };
        let request = match bcode_plugin::endpoint_service_request::<client::RemoveSessionEndpoint>(
            &client::RemoveSessionRequest {
                request: RemoveSessionSearchRequest {
                    session_id,
                    expected_generation_fingerprint: expected_generation_fingerprint.clone(),
                }
                .into(),
            },
        ) {
            Ok(request) => request,
            Err(error) => {
                tracing::warn!(
                    target: "bcode_server::session_search",
                    %session_id,
                    provider_id,
                    error = %bounded_message(&error.to_string()),
                    "canonical session was deleted but provider cleanup request could not encode"
                );
                continue;
            }
        };
        let result = state
            .plugins
            .invoke_service(
                &provider_id,
                request.interface_id,
                request.operation,
                request.payload,
            )
            .await;
        match result {
            Ok(response) if response.error.is_none() => state
                .metrics
                .increment_counter("server.session_search.remove_session_completed_total"),
            Ok(response) => {
                state
                    .metrics
                    .increment_counter("server.session_search.remove_session_failed_total");
                let error = response.error.map_or_else(
                    || "unknown provider error".to_owned(),
                    |error| format!("{}: {}", error.code, error.message),
                );
                tracing::warn!(
                    target: "bcode_server::session_search",
                    %session_id,
                    provider_id,
                    error = %bounded_message(&error),
                    "canonical session was deleted but provider cleanup was rejected"
                );
            }
            Err(error) => {
                state
                    .metrics
                    .increment_counter("server.session_search.remove_session_failed_total");
                tracing::warn!(
                    target: "bcode_server::session_search",
                    %session_id,
                    provider_id,
                    error = %bounded_message(&error.to_string()),
                    "canonical session was deleted but provider cleanup failed"
                );
            }
        }
    }
}

pub(crate) fn generation_fingerprint(summary: &bcode_session_models::SessionSummary) -> String {
    canonical_generation_fingerprint(summary)
}

#[derive(Debug, Default)]
struct DirtySessionSearchState {
    sessions: BTreeSet<bcode_session_models::SessionId>,
    rescan_required: bool,
    /// Retry backoff for sessions whose most recent ingestion attempt failed retryably.
    retries: BTreeMap<bcode_session_models::SessionId, DirtySessionRetry>,
}

#[derive(Debug, Clone, Copy)]
struct DirtySessionRetry {
    attempts: u32,
    not_before: Instant,
}

/// Bounded, coalescing handoff from committed canonical mutations to asynchronous search work.
#[derive(Debug, Default)]
pub(crate) struct SessionSearchDirtyQueue {
    state: Mutex<DirtySessionSearchState>,
    notify: std::sync::Arc<Notify>,
    /// Where the sessions end, as far as this process has looked.
    tails: SessionTails,
}

impl SessionSearchDirtyQueue {
    pub(crate) async fn mark_committed(&self, session_id: bcode_session_models::SessionId) {
        let mut state = self.state.lock().await;
        // A new canonical commit invalidates any retry backoff accumulated for this session.
        state.retries.remove(&session_id);
        Self::enqueue_locked(&mut state, session_id);
        drop(state);
        self.notify.notify_one();
    }

    /// Requeue a session after a retryable ingestion failure with exponential backoff.
    ///
    /// Returns the delay before the session becomes due again, or `None` when the session has
    /// exhausted its retry budget and is parked until the next canonical commit re-marks it.
    async fn mark_retry(&self, session_id: bcode_session_models::SessionId) -> Option<Duration> {
        let mut state = self.state.lock().await;
        let attempts = state
            .retries
            .get(&session_id)
            .map_or(1, |retry| retry.attempts.saturating_add(1));
        if attempts > INCREMENTAL_RETRY_MAX_ATTEMPTS {
            state.retries.remove(&session_id);
            return None;
        }
        let delay = incremental_retry_delay(attempts);
        state.retries.insert(
            session_id,
            DirtySessionRetry {
                attempts,
                not_before: Instant::now() + delay,
            },
        );
        Self::enqueue_locked(&mut state, session_id);
        drop(state);
        let notify = std::sync::Arc::clone(&self.notify);
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            notify.notify_one();
        });
        Some(delay)
    }

    async fn mark_ingested(&self, session_id: bcode_session_models::SessionId) {
        self.state.lock().await.retries.remove(&session_id);
    }

    fn enqueue_locked(
        state: &mut DirtySessionSearchState,
        session_id: bcode_session_models::SessionId,
    ) {
        if state.sessions.contains(&session_id) {
            return;
        }
        if state.sessions.len() >= MAX_DIRTY_SESSION_SEARCH_SESSIONS {
            state.rescan_required = true;
            return;
        }
        state.sessions.insert(session_id);
    }

    /// Have the worker compare every indexed session with its history again, because commits can
    /// have gone unnoticed: at the start of the daemon, and when notifications were lost.
    pub(crate) async fn mark_rescan_required(&self) {
        self.state.lock().await.rescan_required = true;
        self.notify.notify_one();
    }

    pub(crate) async fn take_rescan_required(&self) -> bool {
        std::mem::take(&mut self.state.lock().await.rescan_required)
    }

    /// Drain the sessions that are due now; sessions still inside a retry backoff stay queued.
    async fn take(&self) -> Vec<bcode_session_models::SessionId> {
        let now = Instant::now();
        let mut state = self.state.lock().await;
        let (due, deferred): (BTreeSet<_>, BTreeSet<_>) = std::mem::take(&mut state.sessions)
            .into_iter()
            .partition(|session_id| {
                state
                    .retries
                    .get(session_id)
                    .is_none_or(|retry| retry.not_before <= now)
            });
        state.sessions = deferred;
        drop(state);
        due.into_iter().collect()
    }

    pub(crate) async fn notified(&self) {
        self.notify.notified().await;
    }

    #[cfg(test)]
    async fn snapshot(&self) -> (Vec<bcode_session_models::SessionId>, bool) {
        let state = self.state.lock().await;
        (
            state.sessions.iter().copied().collect(),
            state.rescan_required,
        )
    }

    #[cfg(test)]
    async fn retry_attempts(&self, session_id: bcode_session_models::SessionId) -> u32 {
        self.state
            .lock()
            .await
            .retries
            .get(&session_id)
            .map_or(0, |retry| retry.attempts)
    }
}

/// Exponential backoff for repeated retryable ingestion failures of one session.
///
/// The first retry keeps the historical 100 ms delay; each further consecutive failure doubles it
/// up to [`INCREMENTAL_RETRY_MAX_DELAY`], so a provider that stays unavailable costs bounded work
/// instead of a hot loop of discovery, canonical reads, and failed applies.
fn incremental_retry_delay(attempt: u32) -> Duration {
    let multiplier = 1_u32 << attempt.saturating_sub(1).min(16);
    INCREMENTAL_RETRY_DELAY
        .saturating_mul(multiplier)
        .min(INCREMENTAL_RETRY_MAX_DELAY)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IngestionErrorKind {
    Retryable,
    Permanent,
    Deadline,
}

#[derive(Debug)]
struct IngestionError {
    message: String,
    kind: IngestionErrorKind,
    /// Batches that the provider had confirmed before the failure, when ingestion had begun.
    confirmed: Option<ConfirmedIngestion>,
}

/// Progress that a provider confirmed for one session.
#[derive(Debug, Clone, Copy)]
struct ConfirmedIngestion {
    batches_applied: usize,
    indexed_through_sequence: Option<u64>,
}

impl IngestionError {
    fn retryable(error: impl std::fmt::Display) -> Self {
        Self {
            message: error.to_string(),
            kind: IngestionErrorKind::Retryable,
            confirmed: None,
        }
    }

    fn permanent(error: impl std::fmt::Display) -> Self {
        Self {
            message: error.to_string(),
            kind: IngestionErrorKind::Permanent,
            confirmed: None,
        }
    }

    fn deadline(error: impl std::fmt::Display) -> Self {
        Self {
            message: error.to_string(),
            kind: IngestionErrorKind::Deadline,
            confirmed: None,
        }
    }

    const fn after(mut self, confirmed: ConfirmedIngestion) -> Self {
        self.confirmed = Some(confirmed);
        self
    }

    const fn retryable_error(&self) -> bool {
        matches!(
            self.kind,
            IngestionErrorKind::Retryable | IngestionErrorKind::Deadline
        )
    }

    const fn deadline_reached(&self) -> bool {
        matches!(self.kind, IngestionErrorKind::Deadline)
    }
}

impl std::fmt::Display for IngestionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

fn classify_ingestion_call_error(error: bcode_plugin::PluginServiceCallError) -> IngestionError {
    match &error {
        bcode_plugin::PluginServiceCallError::Invoke(
            bcode_plugin::PluginLoadError::ServiceInvocationTimeout { .. },
        ) => IngestionError::deadline(error),
        bcode_plugin::PluginServiceCallError::Service { code, .. }
            if matches!(
                code.as_str(),
                "stale_generation"
                    | "checkpoint_conflict"
                    | "quota_exceeded"
                    | "content_disabled"
                    | "invalid_request"
                    | INVALID_RESPONSE
            ) =>
        {
            IngestionError::permanent(error)
        }
        bcode_plugin::PluginServiceCallError::RequestEncode(_)
        | bcode_plugin::PluginServiceCallError::ResponseDecode(_) => {
            IngestionError::permanent(error)
        }
        bcode_plugin::PluginServiceCallError::Service { .. }
        | bcode_plugin::PluginServiceCallError::Invoke(_) => IngestionError::retryable(error),
    }
}

pub(crate) async fn process_dirty_sessions(state: &ServerState) {
    let session_ids = state.session_search_dirty.take().await;
    if session_ids.is_empty() {
        return;
    }
    state.metrics.record_histogram(
        "server.session_search.dirty_batch_sessions",
        u64::try_from(session_ids.len()).unwrap_or(u64::MAX),
    );
    for session_id in session_ids {
        let started = Instant::now();
        match ingest_session_tail(state, session_id).await {
            Ok(()) => {
                state.session_search_dirty.mark_ingested(session_id).await;
                state
                    .metrics
                    .increment_counter("server.session_search.ingestion_session_completed_total");
            }
            Err(error) => {
                state
                    .metrics
                    .increment_counter("server.session_search.ingestion_session_failed_total");
                if error.retryable_error() {
                    // Backoff is tracked per session and honored by `take`, so a persistently
                    // failing provider never blocks this worker or hot-loops canonical reads.
                    if let Some(delay) = state.session_search_dirty.mark_retry(session_id).await {
                        tracing::warn!(
                            target: "bcode_server::session_search",
                            %session_id,
                            retry_in_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                            error = %bounded_message(&error.to_string()),
                            "asynchronous session-search ingestion failed; retry scheduled"
                        );
                        state.metrics.increment_counter(
                            "server.session_search.ingestion_session_requeued_total",
                        );
                    } else {
                        tracing::warn!(
                            target: "bcode_server::session_search",
                            %session_id,
                            error = %bounded_message(&error.to_string()),
                            "asynchronous session-search ingestion exhausted retries; parked until the next canonical commit"
                        );
                        state.metrics.increment_counter(
                            "server.session_search.ingestion_session_parked_total",
                        );
                    }
                } else {
                    tracing::warn!(
                        target: "bcode_server::session_search",
                        %session_id,
                        retryable = false,
                        error = %bounded_message(&error.to_string()),
                        "asynchronous session-search ingestion failed"
                    );
                    state.metrics.increment_counter(
                        "server.session_search.ingestion_session_terminal_failed_total",
                    );
                }
            }
        }
        state.metrics.record_histogram(
            "server.session_search.ingestion_session_duration_ms",
            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        );
    }
}

/// Whether new commits belong into the index of this provider.
fn takes_commits(provider: &SessionSearchProviderInfo) -> bool {
    provider
        .capabilities
        .features
        .contains(&SearchFeature::IncrementalIngestion)
        && provider.status.state != bcode_session_search::SearchProviderState::Disabled
}

/// Whether the provider can ingest now. One that is degraded or rebuilding cannot.
const fn accepts_writes(provider: &SessionSearchProviderInfo) -> bool {
    matches!(
        provider.status.state,
        bcode_session_search::SearchProviderState::Ready
            | bcode_session_search::SearchProviderState::CatchingUp
            | bcode_session_search::SearchProviderState::Stale
    )
}

#[allow(clippy::too_many_lines)]
async fn ingest_session_tail(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
) -> Result<(), IngestionError> {
    let inventory = list_providers(state).await;
    // A provider that is skipped or fails misses this commit, so the session stays queued. The
    // others ingest it now.
    let mut missed = inventory
        .failures
        .iter()
        .find(|failure| failure.error.retryable)
        .map(|failure| {
            IngestionError::retryable(format!(
                "session-search provider {} did not answer: {}",
                failure.plugin_id, failure.error.message
            ))
        });
    let providers = inventory
        .providers
        .into_iter()
        .filter(takes_commits)
        .filter(|provider| {
            // A provider that already reports itself unable to accept writes cannot ingest this
            // batch; skipping it avoids paying canonical reads and a failing apply to learn that.
            let accepts_writes = accepts_writes(provider);
            if !accepts_writes {
                missed = Some(IngestionError::retryable(format!(
                    "session-search provider {} is {:?}{}",
                    provider.plugin_id,
                    provider.status.state,
                    provider
                        .status
                        .degraded_reason
                        .as_ref()
                        .map_or_default(|reason| format!(": {reason}"))
                )));
            }
            accepts_writes
        })
        .collect::<Vec<_>>();
    if providers.is_empty() {
        return missed.map_or(Ok(()), Err);
    }
    let summary = state
        .sessions
        .session_summary(session_id)
        .await
        .map_err(IngestionError::retryable)?;
    match state.sessions.session_health(session_id).await {
        bcode_session::SessionHealth::Ready
        | bcode_session::SessionHealth::DegradedReadOnly { .. } => {}
        bcode_session::SessionHealth::Migratable { source, target }
        | bcode_session::SessionHealth::BlockedOwner { source, target, .. } => {
            return Err(IngestionError::permanent(format!(
                "canonical session writer epoch {source} requires explicit migration to {target} before search ingestion"
            )));
        }
        bcode_session::SessionHealth::WriterIncompatible { actual, expected } => {
            return Err(IngestionError::permanent(format!(
                "canonical session writer epoch {actual:?} is incompatible with expected epoch {expected}; upgrade Bcode before search ingestion"
            )));
        }
        bcode_session::SessionHealth::NotFound => {
            return Err(IngestionError::permanent(
                "canonical session is missing; locate or restore it before search ingestion",
            ));
        }
        bcode_session::SessionHealth::ProjectionStale { .. }
        | bcode_session::SessionHealth::RepairRequired { .. } => {
            return Err(IngestionError::permanent(
                "canonical session requires explicit repair or reindex before search ingestion",
            ));
        }
    }
    for provider in providers {
        let result = state
            .session_search_work
            .run_ordinary(ingest_provider_pages(
                state,
                session_id,
                &summary,
                &provider,
                MAX_INCREMENTAL_BATCHES_PER_SESSION,
                None,
                true,
                None,
            ))
            .await;
        if let Err(error) = result
            && missed
                .as_ref()
                .is_none_or(|missed| !missed.retryable_error())
        {
            missed = Some(error);
        }
    }
    missed.map_or(Ok(()), Err)
}

/// Sessions whose history one slice of a [`ChangeCheck`] looks up.
const CHANGE_CHECK_SLICE: usize = 32;
/// Time after which a slice of a [`ChangeCheck`] starts no further read, because new commits wait
/// for its end.
const CHANGE_CHECK_SLICE_TIME: Duration = Duration::from_secs(1);
/// Pause between two slices of a [`ChangeCheck`].
const CHANGE_CHECK_PAUSE: Duration = Duration::from_millis(250);
/// First and longest pause before a [`ChangeCheck`] comes back to what it could not check. The
/// pause doubles each time.
const CHANGE_CHECK_RETRY_PAUSE: Duration = Duration::from_secs(1);
const CHANGE_CHECK_MAX_RETRY_PAUSE: Duration = Duration::from_mins(5);

/// One pass over the indexed sessions that looks for commits which no notification announced.
///
/// The daemon can have been stopped before it ingested a commit or in the middle of a long
/// session, and another daemon can have written to a session. An indexed session that goes on after
/// its checkpoint is queued again. A session that no provider holds stays with the explicit
/// backfill.
///
/// The pass ends when it has compared every indexed session of every provider once. It comes back
/// to what it could not compare, such as the sessions of a provider that did not answer or that
/// does not accept writes now.
#[derive(Debug, Default)]
pub(crate) struct ChangeCheck {
    /// What is compared, by provider and session.
    checked: BTreeSet<(String, bcode_session_models::SessionId)>,
    /// Sessions that were busy since the last retry pause.
    busy: BTreeSet<bcode_session_models::SessionId>,
    retries: u32,
}

impl ChangeCheck {
    /// Check the next few sessions. Returns the pause before the next call, or `None` when the
    /// pass is over.
    pub(crate) async fn advance(&mut self, state: &ServerState) -> Option<Duration> {
        if state.sessions.wait_catalog_loaded().await.is_err() {
            return Some(self.retry_pause());
        }
        let inventory = list_providers(state).await;
        let mut unanswered = inventory
            .failures
            .iter()
            .any(|failure| failure.error.retryable);
        // The checkpoints that are not compared yet, by session.
        let mut open = BTreeMap::<_, Vec<(String, Option<u64>)>>::new();
        for provider in inventory.providers.into_iter().filter(takes_commits) {
            // It could not ingest what it lacks, and may not know its checkpoints.
            if !accepts_writes(&provider) {
                unanswered = true;
                continue;
            }
            for coverage in provider.status.coverage {
                let session_id = coverage.generation.session_id;
                let key = (provider.plugin_id.clone(), session_id);
                if !self.busy.contains(&session_id) && !self.checked.contains(&key) {
                    open.entry(session_id)
                        .or_default()
                        .push((key.0, coverage.indexed_through_sequence));
                }
            }
        }
        let started = Instant::now();
        for (looked_up, (session_id, checkpoints)) in open.into_iter().enumerate() {
            if looked_up == CHANGE_CHECK_SLICE || started.elapsed() >= CHANGE_CHECK_SLICE_TIME {
                return Some(CHANGE_CHECK_PAUSE);
            }
            match scope::read_tail_briefly(state, session_id, scope::TAIL_READ_PATIENCE).await {
                BriefTail::Read(tail) => {
                    if checkpoints.iter().any(|(_, through)| tail > *through) {
                        state.session_search_dirty.mark_committed(session_id).await;
                    }
                }
                BriefTail::Busy => {
                    self.busy.insert(session_id);
                    continue;
                }
                // Ingestion could not read it either.
                BriefTail::Unreadable => {}
            }
            self.checked.extend(
                checkpoints
                    .into_iter()
                    .map(|(plugin_id, _)| (plugin_id, session_id)),
            );
        }
        (unanswered || !self.busy.is_empty()).then(|| self.retry_pause())
    }

    fn retry_pause(&mut self) -> Duration {
        self.busy.clear();
        let pause = CHANGE_CHECK_RETRY_PAUSE.saturating_mul(2_u32.saturating_pow(self.retries));
        self.retries = self.retries.saturating_add(1);
        pause.min(CHANGE_CHECK_MAX_RETRY_PAUSE)
    }
}

#[derive(Debug)]
struct ProviderIngestionProgress {
    batches_applied: usize,
    indexed_through_sequence: Option<u64>,
    canonical_tail_sequence: Option<u64>,
    complete: bool,
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn ingest_provider_pages(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
    summary: &bcode_session_models::SessionSummary,
    provider: &SessionSearchProviderInfo,
    max_batches: usize,
    deadline: Option<Instant>,
    requeue_incomplete: bool,
    cancellation: Option<&bcode_plugin_sdk::ServiceCancellation>,
) -> Result<ProviderIngestionProgress, IngestionError> {
    if state.session_migrations.is_active(session_id).await {
        return Err(IngestionError::permanent(
            "canonical session migration is active; retry search ingestion after migration reaches a terminal outcome",
        ));
    }
    let checkpoint = provider
        .status
        .coverage
        .iter()
        .find(|coverage| coverage.generation.session_id == session_id);
    let canonical = canonical_generation_fingerprint(summary);
    let generation = projected_generation_fingerprint(&canonical);
    let outdated_projection = checkpoint
        .map(|coverage| &coverage.generation.fingerprint)
        .filter(|fingerprint| {
            earlier_generation_fingerprints(&canonical).any(|earlier| earlier == **fingerprint)
                && provider
                    .capabilities
                    .features
                    .contains(&SearchFeature::RemoveSession)
        });
    if outdated_projection.is_none()
        && checkpoint.is_some_and(|coverage| coverage.generation.fingerprint != generation)
    {
        return Err(IngestionError::permanent(
            "provider checkpoint generation differs from canonical session identity; explicit rebuild is required",
        ));
    }
    let canonical_tail_before_ingestion = canonical_session_tail(state, session_id).await?;
    if checkpoint.is_some_and(|coverage| {
        coverage.indexed_through_sequence.is_some_and(|indexed| {
            canonical_tail_before_ingestion.is_none_or(|canonical_tail| indexed > canonical_tail)
        })
    }) {
        return Err(IngestionError::permanent(
            "provider checkpoint is ahead of the canonical session tail; explicit rebuild is required after canonical repair or truncation",
        ));
    }
    let checkpoint = if let Some(earlier_generation) = outdated_projection {
        // The index lacks records that the projection now derives. Only this session starts over,
        // in the same bounded batches and slices as any other ingestion.
        invoke_remove_session(
            state,
            provider,
            session_id,
            earlier_generation.clone(),
            deadline,
            cancellation,
        )
        .await?;
        state
            .metrics
            .increment_counter("server.session_search.ingestion_projection_upgrade_total");
        None
    } else {
        checkpoint
    };
    let mut previous_text_bytes = checkpoint.map_or(0, |coverage| coverage.indexed_text_bytes);
    let mut confirmed = ConfirmedIngestion {
        batches_applied: 0,
        indexed_through_sequence: checkpoint.and_then(|coverage| coverage.indexed_through_sequence),
    };
    for _ in 0..max_batches {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            break;
        }
        let Some((indexed_through_sequence, indexed_text_bytes)) = ingest_provider_page(
            state,
            session_id,
            summary,
            provider,
            &generation,
            confirmed.indexed_through_sequence,
            previous_text_bytes,
            deadline,
            cancellation,
        )
        .await
        .map_err(|error| error.after(confirmed))?
        else {
            let canonical_tail_sequence = canonical_session_tail(state, session_id)
                .await
                .map_err(|error| error.after(confirmed))?;
            return Ok(ProviderIngestionProgress {
                batches_applied: confirmed.batches_applied,
                indexed_through_sequence: confirmed.indexed_through_sequence,
                canonical_tail_sequence,
                complete: confirmed.indexed_through_sequence == canonical_tail_sequence,
            });
        };
        confirmed.batches_applied += 1;
        confirmed.indexed_through_sequence = Some(indexed_through_sequence);
        previous_text_bytes = indexed_text_bytes;
    }
    let canonical_tail_sequence = canonical_session_tail(state, session_id)
        .await
        .map_err(|error| error.after(confirmed))?;
    let complete = confirmed.indexed_through_sequence == canonical_tail_sequence;
    if !complete && requeue_incomplete {
        state.session_search_dirty.mark_committed(session_id).await;
        state
            .metrics
            .increment_counter("server.session_search.ingestion_slice_requeued_total");
    }
    Ok(ProviderIngestionProgress {
        batches_applied: confirmed.batches_applied,
        indexed_through_sequence: confirmed.indexed_through_sequence,
        canonical_tail_sequence,
        complete,
    })
}

/// Query for the last event of a session.
const fn last_event_query() -> bcode_session_models::SessionHistoryQuery {
    bcode_session_models::SessionHistoryQuery {
        cursor: None,
        limit: 1,
        direction: bcode_session_models::SessionHistoryDirection::Backward,
    }
}

async fn canonical_session_tail(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
) -> Result<Option<u64>, IngestionError> {
    // Taken before the read, so that an event appended meanwhile makes the stamp outdated.
    let stamp = scope::read_stamp(state, session_id).await;
    let tail = state
        .sessions
        .session_history_page(session_id, last_event_query())
        .await
        .map_err(IngestionError::retryable)?
        .events
        .last()
        .map(|event| event.sequence);
    state
        .session_search_dirty
        .tails
        .remember(session_id, stamp, tail)
        .await;
    Ok(tail)
}

fn canonical_generation_fingerprint(summary: &bcode_session_models::SessionSummary) -> String {
    let mut digest = Sha256::new();
    digest.update(b"bcode-session-search-generation-v1\0");
    digest.update(summary.id.to_string().as_bytes());
    digest.update(summary.created_at_ms.to_le_bytes());
    digest.update(bcode_session_models::CURRENT_SESSION_STORAGE_WRITER_EPOCH.to_le_bytes());
    digest.update(bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION.to_le_bytes());
    digest.update(bcode_session_search::CURRENT_SEARCH_RECORD_VERSION.to_le_bytes());
    digest.update(bcode_session_search::CURRENT_NORMALIZATION_VERSION.to_le_bytes());
    digest.update(bcode_session_search::CURRENT_SEARCH_POLICY_VERSION.to_le_bytes());
    if let Some(import) = &summary.import {
        digest.update(b"import\0");
        digest.update(import.source_id.as_bytes());
        digest.update(b"\0");
        digest.update(import.external_session_id.as_bytes());
        digest.update(import.imported_at_ms.to_le_bytes());
    } else {
        digest.update(b"native\0");
    }
    hex::encode(digest.finalize())
}

/// Fingerprint of the records that the current projection derives from a canonical session.
fn projected_generation_fingerprint(canonical: &str) -> String {
    revision_fingerprint(canonical, PROJECTION_REVISION)
}

fn revision_fingerprint(canonical: &str, revision: u16) -> String {
    let mut digest = Sha256::new();
    digest.update(b"bcode-session-search-projection-revision\0");
    digest.update(revision.to_le_bytes());
    digest.update(canonical.as_bytes());
    hex::encode(digest.finalize())
}

/// Fingerprints of the records that earlier revisions derived. The first one used the canonical
/// fingerprint itself.
fn earlier_generation_fingerprints(canonical: &str) -> impl Iterator<Item = String> + '_ {
    std::iter::once(canonical.to_owned())
        .chain((2..PROJECTION_REVISION).map(|revision| revision_fingerprint(canonical, revision)))
}

/// Identity of the batch that starts at `first_sequence`.
///
/// Providers remember applied batch identities, so a re-ingested projection needs its own.
fn ingestion_batch_id(
    session_id: bcode_session_models::SessionId,
    first_sequence: u64,
    last_sequence: u64,
) -> String {
    format!("{session_id}:r{PROJECTION_REVISION}:{first_sequence}:{last_sequence}")
}

fn apply_session_summary_attributes(
    mut record: bcode_session_search::SessionSearchRecord,
    summary: &bcode_session_models::SessionSummary,
) -> bcode_session_search::SessionSearchRecord {
    record.attributes.insert(
        "working_directory".to_owned(),
        summary.working_directory.to_string_lossy().into_owned(),
    );
    if let Some(import) = &summary.import {
        record
            .attributes
            .insert("source".to_owned(), import.source_id.clone());
    }
    record
}

fn projected_event_fits_batch(
    records: &[bcode_session_search::SessionSearchRecord],
    prior_records: usize,
    prior_text_bytes: usize,
    capabilities: &bcode_session_search::SessionSearchCapabilities,
) -> Result<bool, IngestionError> {
    let text_bytes = records.iter().fold(0_usize, |total, record| {
        total.saturating_add(usize::try_from(record.indexed_bytes).unwrap_or(usize::MAX))
    });
    if records.len() > capabilities.max_batch_records
        || text_bytes > capabilities.max_batch_text_bytes
    {
        return Err(IngestionError::permanent(format!(
            "provider '{}' cannot ingest canonical event atomically: requires {} records and {text_bytes} text bytes; configured capacity is {} records and {} text bytes; increase provider batch capacity before retrying (checkpoint preserved)",
            capabilities.provider_id,
            records.len(),
            capabilities.max_batch_records,
            capabilities.max_batch_text_bytes,
        )));
    }
    Ok(
        prior_records.saturating_add(records.len()) <= capabilities.max_batch_records
            && prior_text_bytes.saturating_add(text_bytes) <= capabilities.max_batch_text_bytes,
    )
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn ingest_provider_page(
    state: &ServerState,
    session_id: bcode_session_models::SessionId,
    summary: &bcode_session_models::SessionSummary,
    provider: &SessionSearchProviderInfo,
    generation: &str,
    previous_sequence: Option<u64>,
    previous_text_bytes: u64,
    deadline: Option<Instant>,
    cancellation: Option<&bcode_plugin_sdk::ServiceCancellation>,
) -> Result<Option<(u64, u64)>, IngestionError> {
    let first_sequence = previous_sequence.map_or(0, |sequence| sequence.saturating_add(1));
    let page = state
        .sessions
        .session_history_page(
            session_id,
            bcode_session_models::SessionHistoryQuery {
                cursor: Some(bcode_session_models::SessionHistoryCursor {
                    sequence: first_sequence,
                }),
                limit: provider.capabilities.max_batch_records,
                direction: bcode_session_models::SessionHistoryDirection::Forward,
            },
        )
        .await
        .map_err(IngestionError::retryable)?;
    state.metrics.record_histogram(
        "server.session_search.ingestion_page_events",
        u64::try_from(page.events.len()).unwrap_or(u64::MAX),
    );
    if page.events.is_empty() {
        return Ok(None);
    }
    let canonical_tail = state
        .sessions
        .session_history_page(
            session_id,
            bcode_session_models::SessionHistoryQuery {
                cursor: None,
                limit: 1,
                direction: bcode_session_models::SessionHistoryDirection::Backward,
            },
        )
        .await
        .map_err(IngestionError::retryable)?
        .events
        .last()
        .map(|event| event.sequence);
    let generation = generation.to_owned();
    let projection_policy =
        bcode_session_search::projection::SearchProjectionPolicy::for_content_kinds(
            &provider.capabilities.content_kinds,
        );
    let mut records = Vec::new();
    let mut batch_text_bytes = 0_usize;
    // The page may hold more text than one batch. The checkpoint then covers only the events that
    // this batch really took, and the next batch starts with the first event left over.
    let mut consumed_through = None;
    for event in &page.events {
        let projected =
            match bcode_session_search::projection::project_event(event, &projection_policy)
                .map_err(IngestionError::retryable)?
            {
                bcode_session_search::projection::EventProjection::Records(projected) => projected
                    .into_iter()
                    .filter(|record| {
                        provider
                            .capabilities
                            .content_kinds
                            .contains(&record.content_kind)
                    })
                    .map(|record| apply_session_summary_attributes(record, summary))
                    .collect::<Vec<_>>(),
                bcode_session_search::projection::EventProjection::Excluded(_) => {
                    consumed_through = Some(event.sequence);
                    continue;
                }
            };
        let projected_text_bytes = projected.iter().fold(0_usize, |total, record| {
            total.saturating_add(usize::try_from(record.indexed_bytes).unwrap_or(usize::MAX))
        });
        if !projected_event_fits_batch(
            &projected,
            records.len(),
            batch_text_bytes,
            &provider.capabilities,
        )? {
            break;
        }
        records.extend(projected);
        batch_text_bytes = batch_text_bytes.saturating_add(projected_text_bytes);
        consumed_through = Some(event.sequence);
    }
    if records.is_empty() {
        let Some(indexed_through_sequence) = page.events.last().map(|event| event.sequence) else {
            return Ok(None);
        };
        let request = ApplySearchRecordsRequest {
            provider_id: provider.plugin_id.clone(),
            batch_id: ingestion_batch_id(session_id, first_sequence, indexed_through_sequence),
            generation: SearchCanonicalGeneration {
                session_id,
                fingerprint: generation.clone(),
                last_sequence: canonical_tail,
            },
            expected_previous_sequence: previous_sequence,
            expected_previous_session_text_bytes: previous_text_bytes,
            indexed_through_sequence: Some(indexed_through_sequence),
            records,
        };
        request.validate().map_err(IngestionError::permanent)?;
        invoke_apply_batch(state, provider, &request, deadline, cancellation).await?;
        return Ok(Some((indexed_through_sequence, previous_text_bytes)));
    }
    let last_sequence = records.last().map(|record| record.locator.sequence);
    let request = ApplySearchRecordsRequest {
        provider_id: provider.plugin_id.clone(),
        batch_id: ingestion_batch_id(session_id, first_sequence, last_sequence.unwrap_or(0)),
        generation: SearchCanonicalGeneration {
            session_id,
            fingerprint: generation,
            last_sequence: canonical_tail,
        },
        expected_previous_sequence: previous_sequence,
        expected_previous_session_text_bytes: previous_text_bytes,
        indexed_through_sequence: consumed_through,
        records,
    };
    request.validate().map_err(IngestionError::permanent)?;
    let indexed_through_sequence = request.indexed_through_sequence.unwrap_or(0);
    state.metrics.record_histogram(
        "server.session_search.ingestion_batch_records",
        u64::try_from(request.records.len()).unwrap_or(u64::MAX),
    );
    state.metrics.record_histogram(
        "server.session_search.ingestion_batch_text_bytes",
        u64::try_from(batch_text_bytes).unwrap_or(u64::MAX),
    );
    let indexed_text_bytes =
        previous_text_bytes.saturating_add(request.records.iter().fold(0_u64, |total, record| {
            total.saturating_add(record.normalized_bytes)
        }));
    invoke_apply_batch(state, provider, &request, deadline, cancellation).await?;
    Ok(Some((indexed_through_sequence, indexed_text_bytes)))
}

fn ingestion_call(
    deadline: Option<Instant>,
    cancellation: Option<&bcode_plugin_sdk::ServiceCancellation>,
) -> Result<ProviderCall<'_>, IngestionError> {
    let Some(deadline) = deadline else {
        return Ok(ProviderCall::Unbounded);
    };
    let Some(timeout) = deadline.checked_duration_since(Instant::now()) else {
        return Err(IngestionError::deadline(
            "historical backfill deadline reached",
        ));
    };
    Ok(
        cancellation.map_or(ProviderCall::Timeout(timeout), |cancellation| {
            ProviderCall::Cancellable(timeout, cancellation)
        }),
    )
}

async fn invoke_remove_session(
    state: &ServerState,
    provider: &SessionSearchProviderInfo,
    session_id: bcode_session_models::SessionId,
    expected_generation_fingerprint: String,
    deadline: Option<Instant>,
    cancellation: Option<&bcode_plugin_sdk::ServiceCancellation>,
) -> Result<(), IngestionError> {
    call_provider::<client::RemoveSessionEndpoint, ()>(
        state,
        &provider.plugin_id,
        &client::RemoveSessionRequest {
            request: RemoveSessionSearchRequest {
                session_id,
                expected_generation_fingerprint: Some(expected_generation_fingerprint),
            }
            .into(),
        },
        ingestion_call(deadline, cancellation)?,
    )
    .await
    .map_err(classify_ingestion_call_error)
}

async fn invoke_apply_batch(
    state: &ServerState,
    provider: &SessionSearchProviderInfo,
    request: &ApplySearchRecordsRequest,
    deadline: Option<Instant>,
    cancellation: Option<&bcode_plugin_sdk::ServiceCancellation>,
) -> Result<ApplySearchRecordsResponse, IngestionError> {
    let response = call_provider::<client::ApplyBatchEndpoint, ApplySearchRecordsResponse>(
        state,
        &provider.plugin_id,
        &client::ApplyBatchRequest {
            request: request.clone().into(),
        },
        ingestion_call(deadline, cancellation)?,
    )
    .await
    .map_err(classify_ingestion_call_error)?;
    validate_apply_batch_response(request, response)
}

fn validate_apply_batch_response(
    request: &ApplySearchRecordsRequest,
    response: ApplySearchRecordsResponse,
) -> Result<ApplySearchRecordsResponse, IngestionError> {
    let expected_sequence = request.indexed_through_sequence.unwrap_or_else(|| {
        request
            .records
            .last()
            .map_or(0, |record| record.locator.sequence)
    });
    if response.batch_id != request.batch_id
        || response.indexed_through_sequence != expected_sequence
    {
        return Err(IngestionError::permanent(
            "provider apply-batch acknowledgment does not match the requested batch",
        ));
    }
    match response.outcome {
        bcode_session_search::ApplyBatchOutcome::Applied
            if response.applied_records == request.records.len() => {}
        bcode_session_search::ApplyBatchOutcome::Duplicate if response.applied_records == 0 => {}
        bcode_session_search::ApplyBatchOutcome::ConflictingDuplicate => {
            return Err(IngestionError::permanent(
                "provider rejected a conflicting duplicate batch identity",
            ));
        }
        bcode_session_search::ApplyBatchOutcome::Applied
        | bcode_session_search::ApplyBatchOutcome::Duplicate => {
            return Err(IngestionError::permanent(
                "provider apply-batch acknowledgment has inconsistent record accounting",
            ));
        }
    }
    Ok(response)
}

/// Discover loaded session-search providers and query their typed capabilities/status.
///
/// Provider-local failures are returned as normalized entries so one malformed or unavailable
/// provider does not conceal healthy providers.
#[allow(clippy::too_many_lines)]
pub async fn list_providers(state: &ServerState) -> ListSessionSearchProvidersResponse {
    list_providers_cancellable(state, &bcode_plugin_sdk::ServiceCancellation::default()).await
}

pub(super) async fn list_providers_cancellable(
    state: &ServerState,
    cancellation: &bcode_plugin_sdk::ServiceCancellation,
) -> ListSessionSearchProvidersResponse {
    if !state.session_search_enabled {
        return ListSessionSearchProvidersResponse {
            providers: Vec::new(),
            failures: Vec::new(),
        };
    }
    let provider_ids = state
        .plugins
        .registry()
        .service_registry()
        .providers_for(contract::INTERFACE_ID_STR)
        .cloned()
        .unwrap_or_default();
    let mut providers = Vec::new();
    let mut failures = Vec::new();
    for plugin_id in provider_ids.iter().cloned() {
        if cancellation.is_cancelled() {
            failures.push(provider_failure(
                plugin_id,
                SearchErrorCode::ProviderUnavailable,
                "provider discovery cancelled before completion",
                true,
            ));
            break;
        }
        let capabilities =
            match discover_provider_capabilities(state, &plugin_id, cancellation).await {
                Ok(capabilities) => capabilities,
                Err(failure) => {
                    failures.push(failure);
                    continue;
                }
            };
        let status = call_provider::<client::StatusEndpoint, SessionSearchStatus>(
            state,
            &plugin_id,
            &(),
            ProviderCall::Cancellable(Duration::from_secs(5), cancellation),
        )
        .await;
        match status {
            Ok(status) if status.provider_id == plugin_id => {
                if let Err(error) = status.validate() {
                    failures.push(provider_failure(
                        plugin_id,
                        SearchErrorCode::FutureVersion,
                        &error.to_string(),
                        false,
                    ));
                    continue;
                }
                providers.push(SessionSearchProviderInfo {
                    plugin_id,
                    capabilities,
                    status,
                });
            }
            Ok(_) => failures.push(provider_failure(
                plugin_id,
                SearchErrorCode::InvalidRequest,
                "provider status identity does not match plugin registration",
                false,
            )),
            Err(error) => {
                let (code, retryable) = classify_provider_call_error(&error);
                failures.push(provider_failure(
                    plugin_id,
                    code,
                    &error.to_string(),
                    retryable,
                ));
            }
        }
    }
    failures.extend(unloaded_provider_failures(state, &provider_ids));
    failures.sort_by(|left, right| left.plugin_id.cmp(&right.plugin_id));
    ListSessionSearchProvidersResponse {
        providers,
        failures,
    }
}

fn unloaded_provider_failures(
    state: &ServerState,
    provider_ids: &BTreeSet<String>,
) -> Vec<SessionSearchProviderFailure> {
    let mut failures = Vec::new();
    for plugin_id in &state.plugins.selection().disabled {
        if !provider_ids.contains(plugin_id)
            && looks_like_session_search_provider(plugin_id, state.plugins.configs().get(plugin_id))
        {
            failures.push(provider_failure(
                plugin_id.clone(),
                SearchErrorCode::ProviderUnavailable,
                "session-search provider is explicitly disabled by configuration",
                false,
            ));
        }
    }
    for plugin_id in &state.plugins.selection().enabled {
        if !provider_ids.contains(plugin_id)
            && !state.plugins.plugin_ids().contains(plugin_id)
            && looks_like_session_search_provider(plugin_id, state.plugins.configs().get(plugin_id))
        {
            failures.push(provider_failure(
                plugin_id.clone(),
                SearchErrorCode::ProviderUnavailable,
                "configured session-search provider is unavailable or failed to load",
                true,
            ));
        }
    }
    failures
}

async fn discover_provider_capabilities(
    state: &ServerState,
    plugin_id: &str,
    cancellation: &bcode_plugin_sdk::ServiceCancellation,
) -> Result<SessionSearchCapabilities, SessionSearchProviderFailure> {
    let capabilities = call_provider::<client::CapabilitiesEndpoint, SessionSearchCapabilities>(
        state,
        plugin_id,
        &(),
        ProviderCall::Cancellable(Duration::from_secs(5), cancellation),
    )
    .await
    .map_err(|error| {
        let (code, retryable) = classify_provider_call_error(&error);
        provider_failure(plugin_id.to_owned(), code, &error.to_string(), retryable)
    })?;
    if capabilities.provider_id != plugin_id {
        return Err(provider_failure(
            plugin_id.to_owned(),
            SearchErrorCode::InvalidRequest,
            "provider capability identity does not match plugin registration",
            false,
        ));
    }
    capabilities.validate().map_err(|error| {
        provider_failure(
            plugin_id.to_owned(),
            SearchErrorCode::InvalidRequest,
            &error.to_string(),
            false,
        )
    })?;
    Ok(capabilities)
}

fn classify_provider_call_error(
    error: &bcode_plugin::PluginServiceCallError,
) -> (SearchErrorCode, bool) {
    match error {
        bcode_plugin::PluginServiceCallError::ResponseDecode(_) => {
            (SearchErrorCode::FutureVersion, false)
        }
        bcode_plugin::PluginServiceCallError::Service { code, .. }
            if code.as_str() == INVALID_RESPONSE =>
        {
            (SearchErrorCode::FutureVersion, false)
        }
        bcode_plugin::PluginServiceCallError::RequestEncode(_) => {
            (SearchErrorCode::InvalidRequest, false)
        }
        bcode_plugin::PluginServiceCallError::Service { .. }
        | bcode_plugin::PluginServiceCallError::Invoke(_) => {
            (SearchErrorCode::ProviderUnavailable, true)
        }
    }
}

fn looks_like_session_search_provider(
    plugin_id: &str,
    config: Option<&bcode_plugin::ResolvedPluginConfig>,
) -> bool {
    plugin_id.contains("session-search")
        || config.is_some_and(|config| {
            config
                .config
                .get("session_search_provider")
                .is_some_and(|value| matches!(value, serde_json::Value::Bool(true)))
        })
}

/// Invoke one exact provider through the backend-neutral search contract.
///
/// # Errors
///
/// Returns a normalized service error when validation fails, the selected plugin is not a loaded
/// session-search provider, invocation fails, or the response identity/bounds are invalid.
pub async fn search_provider(
    state: &ServerState,
    plugin_id: &str,
    request: &SessionSearchRequest,
) -> Result<SessionSearchResponse, SessionSearchServiceError> {
    search_provider_with_timeout(state, plugin_id, request, Duration::from_secs(30)).await
}

async fn search_provider_with_timeout(
    state: &ServerState,
    plugin_id: &str,
    request: &SessionSearchRequest,
    timeout: Duration,
) -> Result<SessionSearchResponse, SessionSearchServiceError> {
    if !state.session_search_enabled {
        return Err(SessionSearchServiceError {
            code: SearchErrorCode::ProviderUnavailable,
            message: "session search is globally disabled".to_owned(),
            retryable: false,
        });
    }
    request
        .validate()
        .map_err(|error| SessionSearchServiceError {
            code: SearchErrorCode::InvalidRequest,
            message: error.to_string(),
            retryable: false,
        })?;
    let registered = state
        .plugins
        .registry()
        .service_registry()
        .providers_for(contract::INTERFACE_ID_STR)
        .is_some_and(|providers| providers.contains(plugin_id));
    if !registered {
        return Err(SessionSearchServiceError {
            code: SearchErrorCode::ProviderUnavailable,
            message: format!("session-search provider '{plugin_id}' is not loaded"),
            retryable: false,
        });
    }
    let capabilities: SessionSearchCapabilities = call_provider::<client::CapabilitiesEndpoint, _>(
        state,
        plugin_id,
        &(),
        ProviderCall::Unbounded,
    )
    .await
    .map_err(|error| SessionSearchServiceError {
        code: SearchErrorCode::ProviderUnavailable,
        message: bounded_message(&error.to_string()),
        retryable: true,
    })?;
    if capabilities.provider_id != plugin_id {
        return Err(SessionSearchServiceError {
            code: SearchErrorCode::InvalidRequest,
            message: "provider capability identity does not match selected plugin".to_owned(),
            retryable: false,
        });
    }
    capabilities
        .supports_request(request)
        .map_err(|error| SessionSearchServiceError {
            code: SearchErrorCode::UnsupportedQuery,
            message: bounded_message(&error.to_string()),
            retryable: false,
        })?;
    let response: SessionSearchResponse = call_provider::<client::SearchEndpoint, _>(
        state,
        plugin_id,
        &client::SearchRequest {
            request: request.clone().into(),
        },
        ProviderCall::Timeout(timeout),
    )
    .await
    .map_err(|error| search_call_error(&error))?;
    validate_provider_response(plugin_id, request, &response)?;
    Ok(response)
}

fn search_call_error(error: &bcode_plugin::PluginServiceCallError) -> SessionSearchServiceError {
    let (code, retryable) = match error {
        bcode_plugin::PluginServiceCallError::Invoke(
            bcode_plugin::PluginLoadError::ServiceInvocationTimeout { .. },
        ) => (SearchErrorCode::DeadlineExceeded, true),
        // The provider answered that this request, or its cursor, can never be served.
        bcode_plugin::PluginServiceCallError::Service { code, .. }
            if matches!(code.as_str(), "invalid_request" | "invalid_cursor") =>
        {
            (SearchErrorCode::InvalidRequest, false)
        }
        bcode_plugin::PluginServiceCallError::Service { code, .. }
            if code == "unsupported_query" =>
        {
            (SearchErrorCode::UnsupportedQuery, false)
        }
        _ => (SearchErrorCode::ProviderUnavailable, true),
    };
    SessionSearchServiceError {
        code,
        message: bounded_message(&error.to_string()),
        retryable,
    }
}

fn validate_provider_response(
    plugin_id: &str,
    request: &SessionSearchRequest,
    response: &SessionSearchResponse,
) -> Result<(), SessionSearchServiceError> {
    if response.provider_id != plugin_id {
        return Err(SessionSearchServiceError {
            code: SearchErrorCode::InvalidRequest,
            message: "provider response identity does not match selected plugin".to_owned(),
            retryable: false,
        });
    }
    if response.hits.len() > request.limit {
        return Err(SessionSearchServiceError {
            code: SearchErrorCode::InvalidRequest,
            message: format!(
                "provider returned {} hits for requested limit {}",
                response.hits.len(),
                request.limit
            ),
            retryable: false,
        });
    }
    validate_provider_hits(plugin_id, response)?;
    validate_provider_diagnostics_and_cursor(plugin_id, response)?;
    Ok(())
}

fn validate_provider_hits(
    plugin_id: &str,
    response: &SessionSearchResponse,
) -> Result<(), SessionSearchServiceError> {
    if response.hits.iter().any(|hit| hit.provider_id != plugin_id) {
        return Err(SessionSearchServiceError {
            code: SearchErrorCode::InvalidRequest,
            message: "provider returned a hit owned by another provider".to_owned(),
            retryable: false,
        });
    }
    if response.hits.iter().any(|hit| {
        hit.preview
            .as_ref()
            .is_some_and(|preview| preview.len() > bcode_session_search::MAX_HIT_PREVIEW_BYTES)
    }) {
        return Err(SessionSearchServiceError {
            code: SearchErrorCode::InvalidRequest,
            message: "provider returned an oversized hit preview".to_owned(),
            retryable: false,
        });
    }
    for (index, hit) in response.hits.iter().enumerate() {
        if hit.provider_rank == 0
            || usize::try_from(hit.provider_rank).map_or(true, |rank| rank > response.hits.len())
        {
            return Err(SessionSearchServiceError {
                code: SearchErrorCode::InvalidRequest,
                message: "provider returned an invalid hit rank".to_owned(),
                retryable: false,
            });
        }
        if index > 0 && hit.provider_rank <= response.hits[index - 1].provider_rank {
            return Err(SessionSearchServiceError {
                code: SearchErrorCode::InvalidRequest,
                message: "provider hit ranks are not strictly increasing".to_owned(),
                retryable: false,
            });
        }
        if hit.provider_score.as_ref().is_some_and(|score| {
            score.is_empty() || score.len() > bcode_session_search::MAX_CURSOR_BYTES
        }) {
            return Err(SessionSearchServiceError {
                code: SearchErrorCode::InvalidRequest,
                message: "provider returned an invalid opaque score".to_owned(),
                retryable: false,
            });
        }
        if hit.locator.record_id.as_ref().is_some_and(|record_id| {
            record_id.is_empty() || record_id.len() > bcode_session_search::MAX_CURSOR_BYTES
        }) {
            return Err(SessionSearchServiceError {
                code: SearchErrorCode::InvalidRequest,
                message: "provider returned an invalid record identity".to_owned(),
                retryable: false,
            });
        }
    }
    Ok(())
}

fn validate_provider_diagnostics_and_cursor(
    plugin_id: &str,
    response: &SessionSearchResponse,
) -> Result<(), SessionSearchServiceError> {
    if response
        .message
        .as_ref()
        .is_some_and(|message| message.len() > bcode_session_search::MAX_HIT_PREVIEW_BYTES)
    {
        return Err(SessionSearchServiceError {
            code: SearchErrorCode::InvalidRequest,
            message: "provider returned an oversized diagnostic message".to_owned(),
            retryable: false,
        });
    }
    if response
        .next_cursor
        .as_ref()
        .is_some_and(|cursor| cursor.provider_id != plugin_id)
    {
        return Err(SessionSearchServiceError {
            code: SearchErrorCode::InvalidRequest,
            message: "provider returned a cursor owned by another provider".to_owned(),
            retryable: false,
        });
    }
    if response.next_cursor.as_ref().is_some_and(|cursor| {
        cursor.query_fingerprint.is_empty()
            || cursor.query_fingerprint.len() > bcode_session_search::MAX_CURSOR_BYTES
            || cursor.value.is_empty()
            || cursor.value.len() > bcode_session_search::MAX_CURSOR_BYTES
    }) {
        return Err(SessionSearchServiceError {
            code: SearchErrorCode::InvalidRequest,
            message: "provider returned an invalid cursor payload".to_owned(),
            retryable: false,
        });
    }
    Ok(())
}

/// Execute one bounded terminal federated search using deterministic grouped provider ordering.
///
/// Canonical hit hydration is intentionally separate: this function returns provider locators and
/// bounded previews only. Per-provider timeouts propagate cancellation through the generic plugin
/// runtime and ABI. This terminal aggregate does not claim durable resume semantics.
///
/// # Errors
///
/// Returns an invalid-request error when the portable request is invalid. Provider-specific
/// failures are retained in the successful aggregate response.
pub async fn search_federated(
    state: &ServerState,
    request: &SessionSearchRequest,
) -> Result<FederatedSessionSearchResponse, SessionSearchServiceError> {
    search_federated_with_routes(state, request, &[]).await
}

/// Execute a bounded terminal federated search using explicit backend-neutral content routes.
///
/// # Errors
///
/// Returns an invalid-request error when the request is invalid; provider failures remain in the
/// terminal aggregate.
pub async fn search_federated_with_routes(
    state: &ServerState,
    request: &SessionSearchRequest,
    routes: &[SessionSearchContentRoute],
) -> Result<FederatedSessionSearchResponse, SessionSearchServiceError> {
    search_federated_with_policy_and_routes(
        state,
        request,
        &bcode_session_search::SessionSearchPlanPolicy::default(),
        routes,
    )
    .await
}

/// Execute a bounded terminal federated search with explicit execution/freshness policy.
///
/// # Errors
///
/// Returns an invalid-request error when the request is invalid; plan policy and provider failures
/// remain in the terminal aggregate.
pub async fn search_federated_with_policy_and_routes(
    state: &ServerState,
    request: &SessionSearchRequest,
    policy: &bcode_session_search::SessionSearchPlanPolicy,
    routes: &[SessionSearchContentRoute],
) -> Result<FederatedSessionSearchResponse, SessionSearchServiceError> {
    request
        .validate()
        .map_err(|error| SessionSearchServiceError {
            code: SearchErrorCode::InvalidRequest,
            message: bounded_message(&error.to_string()),
            retryable: false,
        })?;
    let discovery = list_providers(state).await;
    let discovered = discovery
        .providers
        .iter()
        .map(|provider| (provider.plugin_id.clone(), provider.clone()))
        .collect::<BTreeMap<_, _>>();
    let excluded_content = content_left_to_deep_search(request, &discovery, policy);
    let plan = plan_session_search_with_policy_and_routes(request, discovery, policy, routes);
    let per_provider_deadline = Duration::from_millis(plan.per_provider_deadline_ms.max(1));
    let mut failures = plan.failures;
    let mut providers = plan.providers;
    if providers.len() > MAX_FEDERATED_PROVIDERS {
        for provider in providers.drain(MAX_FEDERATED_PROVIDERS..) {
            failures.push(provider_failure(
                provider.plugin_id,
                SearchErrorCode::QuotaExceeded,
                "federated provider concurrency limit exceeded",
                false,
            ));
        }
    }
    let deadline = Duration::from_millis(request.deadline_ms.unwrap_or(5_000).max(1));
    let started = Instant::now();
    let step_deadline = provider_step_deadline(deadline.min(per_provider_deadline));
    let calls = providers.into_iter().map(|provider| {
        let provider_request = SessionSearchRequest {
            deadline_ms: Some(step_deadline),
            ..request_for_provider(request, &provider, policy)
        };
        async move {
            let provider_started = Instant::now();
            let remaining = deadline.saturating_sub(started.elapsed());
            let call_deadline = remaining.min(per_provider_deadline);
            let result = if call_deadline.is_zero() {
                Err(timeout_error())
            } else {
                state
                    .session_search_work
                    .run_ordinary(search_provider_with_timeout(
                        state,
                        &provider.plugin_id,
                        &provider_request,
                        call_deadline,
                    ))
                    .await
            };
            (
                provider.plugin_id,
                u64::try_from(provider_started.elapsed().as_millis()).unwrap_or(u64::MAX),
                result,
            )
        }
    });
    let (mut completed, scope) = tokio::join!(
        join_all(calls),
        SearchScope::load(state, &request.filters, deadline.min(per_provider_deadline))
    );
    completed.sort_by(|left, right| left.0.cmp(&right.0));

    let mut contributions = Vec::new();
    for (provider_id, elapsed_ms, result) in completed {
        match result {
            Ok(response) => {
                let coverage = discovered
                    .get(&provider_id)
                    .map_or_default(|provider| scope.coverage(provider));
                contributions.push(provider_contribution(
                    provider_id,
                    elapsed_ms,
                    response,
                    coverage,
                ));
            }
            Err(error) => failures.push(SessionSearchProviderFailure {
                plugin_id: provider_id,
                error,
                stage: bcode_session_search::SessionSearchProviderStage::Execution,
                elapsed_ms,
                content: provider_request_content_for_failure(request),
            }),
        }
    }
    Ok(FederatedSessionSearchResponse {
        excluded_content,
        ..aggregate_federated_search(contributions, failures)
    })
}

fn provider_contribution(
    provider_id: String,
    elapsed_ms: u64,
    response: SessionSearchResponse,
    coverage: ScopeCoverage,
) -> FederatedProviderContribution {
    let mut omissions = coverage.omissions;
    omissions.extend(response.omissions);
    FederatedProviderContribution {
        report: FederatedProviderReport {
            provider_id,
            outcome: response.outcome,
            elapsed_ms,
            query_complete: response.query_complete,
            coverage_complete: response.coverage_complete && omissions.is_empty(),
            next_cursor: response.next_cursor,
            searched_content: response.searched_content,
            excluded_content: response.excluded_content,
            indexed_sessions: coverage.indexed_sessions,
            progress: response.progress,
            omissions,
        },
        hits: response.hits,
    }
}

/// Time for one provider step within `call_deadline`, after which the host gives up on the call.
///
/// The provider ends its step first, because a call that the host gives up on loses the hits and
/// the cursor of that step.
fn provider_step_deadline(call_deadline: Duration) -> u64 {
    u64::try_from(call_deadline.as_millis())
        .unwrap_or(u64::MAX)
        .saturating_mul(3)
        .saturating_div(4)
        .max(1)
}

/// Command and tool output that a local provider holds and that this search does not read, because
/// the request neither names it nor asks for a deep search. Content without any record that can pass
/// the filters is not among it, because a deep search finds nothing there either.
fn content_left_to_deep_search(
    request: &SessionSearchRequest,
    discovery: &ListSessionSearchProvidersResponse,
    policy: &bcode_session_search::SessionSearchPlanPolicy,
) -> Vec<bcode_session_search::SearchContentKind> {
    if policy.is_deep() || !request.filters.content_kinds.is_empty() {
        return Vec::new();
    }
    discovery
        .providers
        .iter()
        .flat_map(|provider| provider.capabilities.content_kinds.iter().copied())
        .filter(|kind| {
            kind.is_large_output()
                && bcode_session_search::projection::content_can_pass(*kind, &request.filters)
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Add a stale-index failure to `response` for each provider with a hit that did not hydrate.
///
/// A response with any failure is also marked as having incomplete query and coverage.
pub fn report_hydration_outcomes(
    response: &mut FederatedSessionSearchResponse,
    hydrated_hits: &[HydratedSessionSearchHit],
    elapsed_ms: u64,
) {
    use bcode_session_search::SessionSearchProviderStage;

    let mut affected = std::collections::BTreeMap::<
        String,
        std::collections::BTreeSet<bcode_session_search::SearchContentKind>,
    >::new();
    for hydrated in hydrated_hits {
        if hydrated.outcome != SearchHitHydrationOutcome::Hydrated {
            affected
                .entry(hydrated.hit.provider_id.clone())
                .or_default()
                .insert(hydrated.hit.content_kind);
        }
    }
    for (provider_id, content) in affected {
        response.failures.push(SessionSearchProviderFailure {
            plugin_id: provider_id,
            error: SessionSearchServiceError {
                code: SearchErrorCode::StaleIndex,
                message: "one or more provider locators could not be hydrated canonically"
                    .to_owned(),
                retryable: false,
            },
            stage: SessionSearchProviderStage::Hydration,
            elapsed_ms,
            content: content.into_iter().collect(),
        });
    }
    if !response.failures.is_empty() {
        response.query_complete = false;
        response.coverage_complete = false;
    }
    response.failures.sort_by(|left, right| {
        left.plugin_id
            .cmp(&right.plugin_id)
            .then(left.stage.cmp(&right.stage))
    });
}

/// Hydrate provider locators through exact bounded canonical reads.
///
/// Hits are grouped by session and read through bounded inclusive sequence ranges, with gaps split
/// so sparse locators cannot widen one read into unbounded canonical work. A missing exact sequence
/// is stale and never substituted with another event. The returned vector preserves the order of
/// `hits`.
pub async fn hydrate_hits(
    state: &ServerState,
    hits: Vec<bcode_session_search::SessionSearchHit>,
) -> Vec<HydratedSessionSearchHit> {
    const MAX_HYDRATION_RANGE_SPAN: u64 = 64;
    let mut hydrated = vec![None; hits.len()];
    let mut by_session = BTreeMap::<bcode_session_models::SessionId, Vec<(usize, u64)>>::new();
    for (index, hit) in hits.iter().enumerate() {
        by_session
            .entry(hit.locator.session_id)
            .or_default()
            .push((index, hit.locator.sequence));
    }
    for (session_id, mut locators) in by_session {
        locators.sort_by_key(|(_, sequence)| *sequence);
        let mut start = 0;
        while start < locators.len() {
            let range_start = locators[start].1;
            let mut end = start + 1;
            while end < locators.len()
                && locators[end].1.saturating_sub(range_start) <= MAX_HYDRATION_RANGE_SPAN
            {
                end += 1;
            }
            let range_end = locators[end - 1].1;
            match state
                .sessions
                .session_events_range(session_id, range_start, range_end, end - start)
                .await
            {
                Ok(events) => {
                    let events = events
                        .into_iter()
                        .map(|event| (event.sequence, event))
                        .collect::<BTreeMap<_, _>>();
                    for &(index, sequence) in &locators[start..end] {
                        let hit = hits[index].clone();
                        hydrated[index] = Some(if let Some(event) = events.get(&sequence) {
                            HydratedSessionSearchHit {
                                hit,
                                outcome: SearchHitHydrationOutcome::Hydrated,
                                event: Some(Box::new(event.clone())),
                                message: None,
                            }
                        } else {
                            stale_hydration(hit)
                        });
                    }
                }
                Err(error) => {
                    for &(index, _) in &locators[start..end] {
                        hydrated[index] = Some(hydration_error(hits[index].clone(), &error));
                    }
                }
            }
            start = end;
        }
    }
    hydrated
        .into_iter()
        .zip(hits)
        .map(|(hydrated, hit)| hydrated.unwrap_or_else(|| stale_hydration(hit)))
        .collect()
}

fn stale_hydration(hit: bcode_session_search::SessionSearchHit) -> HydratedSessionSearchHit {
    HydratedSessionSearchHit {
        hit,
        outcome: SearchHitHydrationOutcome::StaleLocator,
        event: None,
        message: Some("canonical event locator is no longer present".to_owned()),
    }
}

fn hydration_error(
    hit: bcode_session_search::SessionSearchHit,
    error: &bcode_session::SessionError,
) -> HydratedSessionSearchHit {
    let outcome = match error {
        bcode_session::SessionError::NotFound(_) => SearchHitHydrationOutcome::SessionMissing,
        bcode_session::SessionError::ProjectionStale { .. }
        | bcode_session::SessionError::Db(
            bcode_session::db::SessionDbError::ProjectionStale { .. }
            | bcode_session::db::SessionDbError::MigrationHistoryIncompatible { .. }
            | bcode_session::db::SessionDbError::InvalidCanonicalSequence { .. }
            | bcode_session::db::SessionDbError::InvalidCompactionMarker { .. }
            | bcode_session::db::SessionDbError::InvalidRow { .. },
        )
        | bcode_session::SessionError::DbUnavailable(_) => {
            SearchHitHydrationOutcome::RepairRequired
        }
        bcode_session::SessionError::StorageMigrationRequired { .. }
        | bcode_session::SessionError::Db(
            bcode_session::db::SessionDbError::ProjectionIncompatible { .. }
            | bcode_session::db::SessionDbError::WriterIncompatible { .. }
            | bcode_session::db::SessionDbError::PersistedEvent(
                bcode_session::persisted::PersistedSessionEventError::UnsupportedSchemaVersion {
                    ..
                }
                | bcode_session::persisted::PersistedSessionEventError::UnsupportedEventKind {
                    ..
                },
            ),
        )
        | bcode_session::SessionError::Lease(_) => SearchHitHydrationOutcome::Incompatible,
        bcode_session::SessionError::Db(_) => SearchHitHydrationOutcome::RepairRequired,
        _ => SearchHitHydrationOutcome::Unavailable,
    };
    HydratedSessionSearchHit {
        hit,
        outcome,
        event: None,
        message: Some(bounded_message(&error.to_string())),
    }
}

fn provider_request_content_for_failure(
    request: &SessionSearchRequest,
) -> Vec<bcode_session_search::SearchContentKind> {
    request.filters.content_kinds.iter().copied().collect()
}

fn request_for_provider(
    request: &SessionSearchRequest,
    provider: &SessionSearchProviderInfo,
    policy: &bcode_session_search::SessionSearchPlanPolicy,
) -> SessionSearchRequest {
    let mut provider_request = request.clone();
    if request.filters.content_kinds.is_empty() {
        provider_request.filters.content_kinds = provider
            .capabilities
            .content_kinds
            .iter()
            .copied()
            .filter(|content| policy.is_deep() || !content.is_large_output())
            .collect();
    } else {
        provider_request.filters.content_kinds = request
            .filters
            .content_kinds
            .intersection(&provider.capabilities.content_kinds)
            .copied()
            .collect();
    }
    provider_request
}

fn timeout_error() -> SessionSearchServiceError {
    SessionSearchServiceError {
        code: SearchErrorCode::DeadlineExceeded,
        message: "session-search provider deadline exceeded".to_owned(),
        retryable: true,
    }
}

fn provider_failure(
    plugin_id: String,
    code: SearchErrorCode,
    message: &str,
    retryable: bool,
) -> SessionSearchProviderFailure {
    SessionSearchProviderFailure {
        plugin_id,
        error: SessionSearchServiceError {
            code,
            message: bounded_message(message),
            retryable,
        },
        stage: bcode_session_search::SessionSearchProviderStage::Discovery,
        elapsed_ms: 0,
        content: Vec::new(),
    }
}

fn bounded_message(message: &str) -> String {
    bcode_model_provider_runtime::sanitize_provider_diagnostic(message)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use bcode_session_models::SessionId;
    use bcode_session_search::{
        CURRENT_NORMALIZATION_VERSION, CURRENT_SEARCH_POLICY_VERSION,
        CURRENT_SEARCH_RECORD_VERSION, ProviderSearchOutcome, SearchContentKind,
        SearchExecutionKind, SearchFeature, SearchField, SearchProviderState,
        SessionSearchCapabilities, SessionSearchContentRoute, SessionSearchHit,
        SessionSearchLocator, SessionSearchPlanPolicy, SessionSearchRouteMode, SessionSearchStatus,
    };
    use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
    use std::collections::{BTreeMap, BTreeSet};
    use std::future::Future;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};
    use switchy::database::query::FilterableQuery as _;

    const FAST_PROVIDER_ID: &str = "test.fast-session-search";
    const SLOW_PROVIDER_ID: &str = "test.slow-session-search";
    const MALFORMED_PROVIDER_ID: &str = "test.malformed-session-search";
    const FUTURE_PROVIDER_ID: &str = "test.future-session-search";
    const FUTURE_CAPABILITY_PROVIDER_ID: &str = "test.future-capability-session-search";
    const CRASH_PROVIDER_ID: &str = "test.crash-session-search";
    const UNAVAILABLE_PROVIDER_ID: &str = "test.unavailable-session-search";
    const FAST_PROVIDER_MANIFEST: &str = concat!(
        "id = \"test.fast-session-search\"\n",
        "name = \"Session Search Integration Provider\"\n",
        "version = \"0.0.1\"\n\n",
        "[[services]]\n",
        "interface_id = \"session-search/v1\"\n",
        "name = \"Session Search Integration Provider\"\n\n",
        "[concurrency]\n",
        "type = \"concurrent\"\n\n",
        "[runtime]\n",
        "type = \"native\"\n",
        "library = \"libsession_search_integration_provider.dylib\"\n",
        "abi_version = 5\n",
    );
    const SLOW_PROVIDER_MANIFEST: &str = concat!(
        "id = \"test.slow-session-search\"\n",
        "name = \"Session Search Integration Provider\"\n",
        "version = \"0.0.1\"\n\n",
        "[[services]]\n",
        "interface_id = \"session-search/v1\"\n",
        "name = \"Session Search Integration Provider\"\n\n",
        "[concurrency]\n",
        "type = \"concurrent\"\n\n",
        "[runtime]\n",
        "type = \"native\"\n",
        "library = \"libsession_search_integration_provider.dylib\"\n",
        "abi_version = 5\n",
    );
    const MALFORMED_PROVIDER_MANIFEST: &str = concat!(
        "id = \"test.malformed-session-search\"\n",
        "name = \"Session Search Integration Provider\"\n",
        "version = \"0.0.1\"\n\n",
        "[[services]]\n",
        "interface_id = \"session-search/v1\"\n",
        "name = \"Session Search Integration Provider\"\n\n",
        "[concurrency]\n",
        "type = \"concurrent\"\n\n",
        "[runtime]\n",
        "type = \"native\"\n",
        "library = \"libsession_search_integration_provider.dylib\"\n",
        "abi_version = 5\n",
    );
    const FAST_SEQUENCE: u64 = 11;
    static SLOW_SEARCH_STARTED: AtomicBool = AtomicBool::new(false);
    static SLOW_SEARCH_CANCELLED: AtomicBool = AtomicBool::new(false);
    static SLOW_SEARCH_FINISHED: AtomicBool = AtomicBool::new(false);
    static APPLY_BATCH_CALLS: AtomicUsize = AtomicUsize::new(0);
    static SLOW_APPLY_STARTED: AtomicBool = AtomicBool::new(false);
    static SLOW_APPLY_CANCELLED: AtomicBool = AtomicBool::new(false);
    static SLOW_APPLY_ACK: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<bool>>> =
        std::sync::Mutex::new(None);
    static REMOVE_SESSION_CALLS: AtomicUsize = AtomicUsize::new(0);
    static SEARCH_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    const FUTURE_PROVIDER_MANIFEST: &str = concat!(
        "id = \"test.future-session-search\"\n",
        "name = \"Session Search Future Provider\"\n",
        "version = \"0.0.1\"\n\n",
        "[[services]]\n",
        "interface_id = \"session-search/v1\"\n",
        "name = \"Session Search Future Provider\"\n\n",
        "[concurrency]\n",
        "type = \"concurrent\"\n\n",
        "[runtime]\n",
        "type = \"native\"\n",
        "library = \"libsession_search_future_provider.dylib\"\n",
        "abi_version = 5\n",
    );
    const FUTURE_CAPABILITY_PROVIDER_MANIFEST: &str = concat!(
        "id = \"test.future-capability-session-search\"\n",
        "name = \"Session Search Future Capability Provider\"\n",
        "version = \"0.0.1\"\n\n",
        "[[services]]\n",
        "interface_id = \"session-search/v1\"\n",
        "name = \"Session Search Future Capability Provider\"\n\n",
        "[concurrency]\n",
        "type = \"concurrent\"\n\n",
        "[runtime]\n",
        "type = \"native\"\n",
        "library = \"libsession_search_future_capability_provider.dylib\"\n",
        "abi_version = 5\n",
    );
    const CRASH_PROVIDER_MANIFEST: &str = concat!(
        "id = \"test.crash-session-search\"\n",
        "name = \"Session Search Crash Provider\"\n",
        "version = \"0.0.1\"\n\n",
        "[[services]]\n",
        "interface_id = \"session-search/v1\"\n",
        "name = \"Session Search Crash Provider\"\n\n",
        "[concurrency]\n",
        "type = \"concurrent\"\n\n",
        "[runtime]\n",
        "type = \"native\"\n",
        "library = \"libsession_search_crash_provider.dylib\"\n",
        "abi_version = 5\n",
    );

    const UNAVAILABLE_PROVIDER_MANIFEST: &str = concat!(
        "id = \"test.unavailable-session-search\"\n",
        "name = \"Session Search Unavailable Provider\"\n",
        "version = \"0.0.1\"\n\n",
        "[[services]]\n",
        "interface_id = \"session-search/v1\"\n",
        "name = \"Session Search Unavailable Provider\"\n\n",
        "[concurrency]\n",
        "type = \"concurrent\"\n\n",
        "[runtime]\n",
        "type = \"native\"\n",
        "library = \"libsession_search_unavailable_provider.dylib\"\n",
        "abi_version = 5\n",
    );

    #[derive(Debug, Clone, Copy)]
    pub enum TestProviderBehavior {
        Fast,
        Slow,
        Malformed,
        FutureStatus,
        FutureCapability,
        Crash,
        RejectCleanup,
        Stateful,
        UnavailableApply,
        QuotaApply,
        CorruptApply,
        StaleApply,
        IncompatiblePolicy,
        #[cfg_attr(
            not(unix),
            expect(dead_code, reason = "only Unix-socket IPC readiness tests gate status")
        )]
        GatedStatus,
    }

    pub static STATUS_STARTED: AtomicBool = AtomicBool::new(false);
    pub static STATUS_RELEASE: AtomicBool = AtomicBool::new(false);
    pub static STATUS_CANCELLED: AtomicBool = AtomicBool::new(false);

    #[derive(Debug, Clone)]
    struct StatefulProviderCheckpoint {
        generation: SearchCanonicalGeneration,
        indexed_through_sequence: u64,
        indexed_text_bytes: u64,
    }

    static STATEFUL_CHECKPOINTS: std::sync::LazyLock<
        std::sync::Mutex<BTreeMap<&'static str, StatefulProviderCheckpoint>>,
    > = std::sync::LazyLock::new(|| std::sync::Mutex::new(BTreeMap::new()));
    static STATEFUL_APPLY_PUBLISHED: AtomicBool = AtomicBool::new(false);
    static STATEFUL_APPLY_RELEASE: std::sync::LazyLock<tokio::sync::watch::Sender<bool>> =
        std::sync::LazyLock::new(|| tokio::sync::watch::Sender::new(false));

    fn provider_capabilities(provider_id: &str) -> SessionSearchCapabilities {
        SessionSearchCapabilities {
            provider_id: provider_id.to_owned(),
            execution: SearchExecutionKind::Indexed,
            content_kinds: BTreeSet::from([SearchContentKind::UserMessage]),
            features: BTreeSet::from([
                SearchFeature::Terms,
                SearchFeature::StructuredFilters,
                SearchFeature::RelevanceSort,
                SearchFeature::IncrementalIngestion,
                SearchFeature::HistoricalBackfill,
                SearchFeature::Rebuild,
                SearchFeature::Purge,
            ]),
            max_hits: bcode_session_search::MAX_SEARCH_HITS,
            max_batch_records: bcode_session_search::MAX_INGEST_RECORDS,
            max_batch_text_bytes: bcode_session_search::MAX_INGEST_TEXT_BYTES,
        }
    }

    fn provider_status(provider_id: &str) -> SessionSearchStatus {
        SessionSearchStatus {
            provider_id: provider_id.to_owned(),
            state: SearchProviderState::Ready,
            record_schema_version: CURRENT_SEARCH_RECORD_VERSION,
            normalization_version: CURRENT_NORMALIZATION_VERSION,
            policy_version: CURRENT_SEARCH_POLICY_VERSION,
            index_bytes: 0,
            quota_bytes: 1,
            document_count: 0,
            pending_sessions: 0,
            coverage: Vec::new(),
            degraded_reason: None,
        }
    }

    fn provider_search_response(
        provider_id: &str,
        request: &SessionSearchRequest,
    ) -> SessionSearchResponse {
        SessionSearchResponse {
            provider_id: provider_id.to_owned(),
            outcome: ProviderSearchOutcome::Complete,
            hits: vec![SessionSearchHit {
                locator: SessionSearchLocator {
                    session_id: SessionId::new(),
                    sequence: FAST_SEQUENCE,
                    record_id: Some(format!("{provider_id}-record")),
                },
                content_kind: SearchContentKind::UserMessage,
                matched_field: SearchField::Text,
                provider_id: provider_id.to_owned(),
                provider_rank: 1,
                provider_score: Some("opaque".to_owned()),
                preview: Some("needle".to_owned()),
                preview_truncated: false,
            }],
            next_cursor: None,
            query_complete: true,
            coverage_complete: true,
            searched_content: request.filters.content_kinds.iter().copied().collect(),
            excluded_content: Vec::new(),
            message: None,
            progress: None,
            omissions: Vec::new(),
        }
    }

    /// Behaviors selected for the providers loaded by the current test.
    static PROVIDER_BEHAVIORS: std::sync::Mutex<BTreeMap<&'static str, TestProviderBehavior>> =
        std::sync::Mutex::new(BTreeMap::new());

    /// The provider `PROVIDER_IDS[INDEX]`, whose behavior is selected by its plugin identity.
    #[derive(Default)]
    struct TestProvider<const INDEX: usize>;

    impl<const INDEX: usize> TestProvider<INDEX> {
        const ID: &'static str = PROVIDER_IDS[INDEX];

        fn behavior() -> TestProviderBehavior {
            *PROVIDER_BEHAVIORS
                .lock()
                .expect("provider behaviors")
                .get(Self::ID)
                .expect("selected test provider behavior")
        }
    }

    impl<const INDEX: usize> Plugin for TestProvider<INDEX> {
        fn declare(d: &mut Declarations<Self>) {
            d.provide::<dyn contract::v1::SessionSearch>();
        }
    }

    fn unavailable() -> author::Error {
        author::Error::service("plugin_unavailable", "plugin service invocation failed")
    }

    /// How long a slow provider holds a call that the host does not cancel. Long enough that a
    /// busy machine finishes in the meantime whatever must not wait for the provider.
    pub const SLOW_PROVIDER_HOLD: Duration = Duration::from_secs(60);

    /// Wait for the call's cancellation: the slow provider's one answer.
    async fn slow_answer(cx: &Call, cancelled: &AtomicBool) -> author::Error {
        let waiter = crate::fixture_plugin::cancelled(cx.cancellation());
        let observed = tokio::time::timeout(SLOW_PROVIDER_HOLD, waiter)
            .await
            .is_ok();
        cancelled.store(observed, Ordering::SeqCst);
        if observed {
            author::Error::service("cancelled", "cancelled by host")
        } else {
            author::Error::service("not_cancelled", "host cancellation was not observed")
        }
    }

    /// Store the checkpoint a batch publishes, then wait for the test to release the
    /// response. Whether the batch was already published.
    async fn stateful_apply(
        provider_id: &'static str,
        request: &ApplySearchRecordsRequest,
    ) -> bool {
        {
            let mut checkpoints = STATEFUL_CHECKPOINTS.lock().expect("stateful checkpoints");
            if checkpoints.get(provider_id).is_some_and(|checkpoint| {
                checkpoint.generation.fingerprint == request.generation.fingerprint
                    && request
                        .indexed_through_sequence
                        .is_some_and(|sequence| sequence <= checkpoint.indexed_through_sequence)
            }) {
                return true;
            }
            checkpoints.insert(
                provider_id,
                StatefulProviderCheckpoint {
                    generation: request.generation.clone(),
                    indexed_through_sequence: request.indexed_through_sequence.unwrap_or(0),
                    indexed_text_bytes: request
                        .expected_previous_session_text_bytes
                        .saturating_add(
                            request
                                .records
                                .iter()
                                .map(|record| record.indexed_bytes)
                                .sum(),
                        ),
                },
            );
        }
        let mut release = STATEFUL_APPLY_RELEASE.subscribe();
        STATEFUL_APPLY_PUBLISHED.store(true, Ordering::SeqCst);
        release
            .wait_for(|released| *released)
            .await
            .expect("stateful apply release");
        false
    }

    impl<const INDEX: usize> contract::v1::SessionSearch for TestProvider<INDEX> {
        async fn search(
            &self,
            cx: &Call,
            request: contract::SessionSearchRequest,
        ) -> author::Result<contract::SessionSearchResponse> {
            match Self::behavior() {
                TestProviderBehavior::Slow => {
                    SLOW_SEARCH_STARTED.store(true, Ordering::SeqCst);
                    let answer = slow_answer(cx, &SLOW_SEARCH_CANCELLED).await;
                    SLOW_SEARCH_FINISHED.store(true, Ordering::SeqCst);
                    Err(answer)
                }
                TestProviderBehavior::Crash => Err(unavailable()),
                _ => SessionSearchRequest::try_from(request)
                    .map(|request| provider_search_response(Self::ID, &request).into())
                    .map_err(|error| author::Error::service("invalid_request", error.to_string())),
            }
        }

        fn capabilities(
            &self,
            _cx: &Call,
        ) -> impl Future<Output = author::Result<contract::SessionSearchCapabilities>> + Send
        {
            std::future::ready(Ok(provider_capabilities(Self::ID).into()))
        }

        async fn status(&self, cx: &Call) -> author::Result<contract::SessionSearchStatus> {
            let behavior = Self::behavior();
            if matches!(behavior, TestProviderBehavior::GatedStatus) {
                STATUS_STARTED.store(true, Ordering::SeqCst);
                let released = tokio::time::timeout(Duration::from_secs(5), async {
                    while !STATUS_RELEASE.load(Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                });
                let cancelled = crate::fixture_plugin::cancelled(cx.cancellation());
                tokio::select! {
                    _ = released => {}
                    () = cancelled => {
                        STATUS_CANCELLED.store(true, Ordering::SeqCst);
                        return Err(author::Error::service(
                            "cancelled",
                            "status bootstrap cancelled",
                        ));
                    }
                }
            }
            let mut status = provider_status(Self::ID);
            if matches!(behavior, TestProviderBehavior::IncompatiblePolicy) {
                status.state = SearchProviderState::Degraded;
                status.degraded_reason = Some(
                    "configured content policy is incompatible; explicit rebuild required"
                        .to_owned(),
                );
            }
            if matches!(behavior, TestProviderBehavior::FutureStatus) {
                status.record_schema_version = CURRENT_SEARCH_RECORD_VERSION.saturating_add(1);
            }
            if matches!(behavior, TestProviderBehavior::Stateful)
                && let Some(checkpoint) = STATEFUL_CHECKPOINTS
                    .lock()
                    .expect("stateful checkpoints")
                    .get(Self::ID)
                    .cloned()
            {
                status.document_count = 1;
                status.coverage = vec![bcode_session_search::SessionSearchCoverage {
                    generation: checkpoint.generation,
                    content_kinds: BTreeSet::from([SearchContentKind::UserMessage]),
                    indexed_through_sequence: Some(checkpoint.indexed_through_sequence),
                    complete: true,
                    indexed_text_bytes: checkpoint.indexed_text_bytes,
                    skipped_records: 0,
                    truncated_records: 0,
                    exclusions: Vec::new(),
                }];
            }
            Ok(status.into())
        }

        async fn apply_batch(
            &self,
            cx: &Call,
            request: contract::ApplySearchRecordsRequest,
        ) -> author::Result<contract::ApplySearchRecordsResponse> {
            let behavior = Self::behavior();
            if let Some((code, message)) = match behavior {
                TestProviderBehavior::UnavailableApply => return Err(unavailable()),
                TestProviderBehavior::QuotaApply => {
                    Some(("quota_exceeded", "provider quota exhausted"))
                }
                TestProviderBehavior::CorruptApply => {
                    Some(("corrupt_index", "provider index is corrupt"))
                }
                TestProviderBehavior::StaleApply => {
                    Some(("stale_generation", "provider generation is stale"))
                }
                TestProviderBehavior::IncompatiblePolicy => Some((
                    "content_disabled",
                    "provider content policy is incompatible; explicit rebuild required",
                )),
                _ => None,
            } {
                return Err(author::Error::service(code, message));
            }
            let request = ApplySearchRecordsRequest::from(request);
            if matches!(behavior, TestProviderBehavior::Slow) {
                SLOW_APPLY_STARTED.store(true, Ordering::SeqCst);
                let answer = slow_answer(cx, &SLOW_APPLY_CANCELLED).await;
                let acknowledgment = SLOW_APPLY_ACK.lock().unwrap().take();
                if let Some(acknowledgment) = acknowledgment {
                    let _ = acknowledgment.send(SLOW_APPLY_CANCELLED.load(Ordering::SeqCst));
                }
                return Err(answer);
            }
            assert!(request.records.iter().all(|record| {
                matches!(
                    record.content_kind,
                    SearchContentKind::SessionTitle
                        | SearchContentKind::UserMessage
                        | SearchContentKind::AssistantMessage
                        | SearchContentKind::SystemMessage
                        | SearchContentKind::ShellCommand
                        | SearchContentKind::ToolError
                        | SearchContentKind::Compaction
                )
            }));
            APPLY_BATCH_CALLS.fetch_add(1, Ordering::SeqCst);
            let duplicate = matches!(behavior, TestProviderBehavior::Stateful)
                && stateful_apply(Self::ID, &request).await;
            Ok(ApplySearchRecordsResponse {
                batch_id: request.batch_id,
                outcome: if duplicate {
                    bcode_session_search::ApplyBatchOutcome::Duplicate
                } else {
                    bcode_session_search::ApplyBatchOutcome::Applied
                },
                applied_records: request.records.len(),
                indexed_through_sequence: request.indexed_through_sequence.unwrap_or_else(|| {
                    request
                        .records
                        .last()
                        .map_or(0, |record| record.locator.sequence)
                }),
            }
            .into())
        }

        fn remove_session(
            &self,
            _cx: &Call,
            _request: contract::RemoveSessionSearchRequest,
        ) -> impl Future<Output = author::Result<()>> + Send {
            REMOVE_SESSION_CALLS.fetch_add(1, Ordering::SeqCst);
            std::future::ready(
                if matches!(Self::behavior(), TestProviderBehavior::RejectCleanup) {
                    Err(author::Error::service(
                        "cleanup_rejected",
                        "credential=super-secret cleanup rejection",
                    ))
                } else {
                    Ok(())
                },
            )
        }

        fn purge(
            &self,
            _cx: &Call,
            request: contract::PurgeSessionSearchRequest,
        ) -> impl Future<Output = author::Result<()>> + Send {
            std::future::ready(confirmed::<INDEX>(
                &request.provider_id,
                &request.confirmation,
                "purge",
            ))
        }

        fn rebuild(
            &self,
            _cx: &Call,
            request: contract::RebuildSessionSearchRequest,
        ) -> impl Future<Output = author::Result<contract::RebuildSessionSearchResponse>> + Send
        {
            std::future::ready(
                confirmed::<INDEX>(&request.provider_id, &request.confirmation, "rebuild").map(
                    |()| contract::RebuildSessionSearchResponse {
                        provider_id: Self::ID.to_owned(),
                        record_schema_version: CURRENT_SEARCH_RECORD_VERSION,
                        normalization_version: bcode_session_search::CURRENT_NORMALIZATION_VERSION,
                        policy_version: bcode_session_search::CURRENT_SEARCH_POLICY_VERSION,
                    },
                ),
            )
        }
    }

    fn confirmed<const INDEX: usize>(
        provider_id: &str,
        confirmation: &str,
        expected: &str,
    ) -> author::Result<()> {
        if provider_id == PROVIDER_IDS[INDEX] && confirmation == expected {
            Ok(())
        } else {
            Err(author::Error::service(
                "confirmation_required",
                "exact confirmation required",
            ))
        }
    }

    /// A provider built from another contract: capabilities with a feature this host does not
    /// know (`FUTURE_CAPABILITY_PROVIDER_ID`), and a search answer that is no contract message.
    fn foreign_provider(
        _call: bmux_plugin_sdk::definition::PluginCallContext,
        context: &bmux_plugin_sdk::NativeServiceContext,
    ) -> bmux_plugin_sdk::definition::PluginFuture<
        'static,
        author::Result<bmux_plugin_sdk::ServiceResponse>,
    > {
        fn framed(value: &impl serde::Serialize) -> bmux_plugin_sdk::ServiceResponse {
            let payload = bmux_plugin_sdk::encode_service_message(value)
                .expect("test service response encodes");
            bmux_plugin_sdk::ServiceResponse::ok(
                bmux_plugin_sdk::service_contract::encode_response(&payload),
            )
        }
        let provider_id = context.plugin_id.as_str();
        let operation = context.request.operation.as_str();
        let response = if operation == contract::OP_CAPABILITIES.as_str() {
            let capabilities =
                contract::SessionSearchCapabilities::from(provider_capabilities(provider_id));
            if provider_id == FUTURE_CAPABILITY_PROVIDER_ID {
                let mut value = serde_json::to_value(capabilities).expect("capabilities encode");
                value["features"] = serde_json::json!(["terms", "future_semantic_search"]);
                framed(&value)
            } else {
                framed(&capabilities)
            }
        } else if operation == contract::OP_STATUS.as_str() {
            framed(&contract::SessionSearchStatus::from(provider_status(
                provider_id,
            )))
        } else if operation == contract::OP_SEARCH.as_str() {
            bmux_plugin_sdk::ServiceResponse::ok(b"not-json".to_vec())
        } else {
            bmux_plugin_sdk::ServiceResponse::error("unused", "nothing else is asked")
        };
        Box::pin(std::future::ready(Ok(response)))
    }

    fn provider_registration(provider_id: &str) -> bcode_plugin::StaticBundledPlugin {
        type Definition = fn() -> bcode_plugin_sdk::definition::PluginDefinition;
        fn definition<const INDEX: usize>() -> bcode_plugin_sdk::definition::PluginDefinition {
            fixture_definition!(
                TestProvider<INDEX>,
                PROVIDER_MANIFESTS[INDEX],
                [(
                    contract::SERVICE_DESCRIPTOR,
                    bcode_session_search::bpdl::SERVICE_PACKAGES
                )]
            )
        }
        fn foreign<const INDEX: usize>() -> bcode_plugin_sdk::definition::PluginDefinition {
            crate::fixture_plugin::raw_definition(PROVIDER_MANIFESTS[INDEX], foreign_provider)
        }
        let index = PROVIDER_IDS
            .iter()
            .position(|id| *id == provider_id)
            .expect("known test provider");
        let definitions: [Definition; 7] = [
            definition::<0>,
            definition::<1>,
            foreign::<2>,
            definition::<3>,
            foreign::<4>,
            definition::<5>,
            definition::<6>,
        ];
        bcode_plugin::StaticBundledPlugin::from_definition(
            PROVIDER_MANIFESTS[index],
            definitions[index],
        )
    }

    const PROVIDER_IDS: [&str; 7] = [
        FAST_PROVIDER_ID,
        SLOW_PROVIDER_ID,
        MALFORMED_PROVIDER_ID,
        FUTURE_PROVIDER_ID,
        FUTURE_CAPABILITY_PROVIDER_ID,
        CRASH_PROVIDER_ID,
        UNAVAILABLE_PROVIDER_ID,
    ];

    const PROVIDER_MANIFESTS: [&str; 7] = [
        FAST_PROVIDER_MANIFEST,
        SLOW_PROVIDER_MANIFEST,
        MALFORMED_PROVIDER_MANIFEST,
        FUTURE_PROVIDER_MANIFEST,
        FUTURE_CAPABILITY_PROVIDER_MANIFEST,
        CRASH_PROVIDER_MANIFEST,
        UNAVAILABLE_PROVIDER_MANIFEST,
    ];

    pub async fn lock_search_tests() -> tokio::sync::MutexGuard<'static, ()> {
        SEARCH_TEST_LOCK.lock().await
    }

    pub fn slow_apply_started() -> bool {
        SLOW_APPLY_STARTED.load(Ordering::SeqCst)
    }

    pub fn reset_slow_apply_state() {
        SLOW_APPLY_STARTED.store(false, Ordering::SeqCst);
        SLOW_APPLY_CANCELLED.store(false, Ordering::SeqCst);
    }

    pub fn state_with_providers(
        providers: &[(&'static str, TestProviderBehavior)],
    ) -> crate::ServerState {
        let mut behaviors = PROVIDER_BEHAVIORS.lock().expect("provider behaviors");
        behaviors.clear();
        behaviors.extend(providers.iter().copied());
        drop(behaviors);
        let registrations = providers
            .iter()
            .map(|(provider_id, _)| provider_registration(provider_id))
            .collect::<Vec<_>>();
        let plugins = crate::tests::load_test_plugins(
            &bcode_plugin::PluginSelection::all_enabled(),
            &registrations,
        )
        .expect("load test providers");
        crate::tests::test_server_state_with_plugins(
            bcode_session::SessionManager::persistent_lazy(
                tempfile::tempdir().expect("session root").keep(),
            ),
            plugins,
        )
    }

    fn parallel_routes() -> Vec<SessionSearchContentRoute> {
        vec![SessionSearchContentRoute {
            content_kinds: BTreeSet::from([SearchContentKind::UserMessage]),
            mode: SessionSearchRouteMode::Parallel,
            provider_ids: vec![FAST_PROVIDER_ID.to_owned(), SLOW_PROVIDER_ID.to_owned()],
        }]
    }

    fn reset_slow_provider_state() {
        SLOW_SEARCH_STARTED.store(false, Ordering::SeqCst);
        SLOW_SEARCH_CANCELLED.store(false, Ordering::SeqCst);
        SLOW_SEARCH_FINISHED.store(false, Ordering::SeqCst);
    }

    async fn wait_for_slow_provider_to_finish() {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !SLOW_SEARCH_FINISHED.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn request() -> SessionSearchRequest {
        SessionSearchRequest {
            query: bcode_session_search::SessionSearchQuery::Text {
                text: "needle".to_owned(),
                mode: bcode_session_search::TextMatchMode::Terms,
                fields: std::collections::BTreeSet::new(),
            },
            filters: bcode_session_search::SessionSearchFilters::default(),
            sort: bcode_session_search::SessionSearchSort::ProviderRelevance,
            limit: 2,
            cursor: None,
            deadline_ms: Some(100),
        }
    }

    fn response() -> SessionSearchResponse {
        SessionSearchResponse {
            provider_id: "provider".to_owned(),
            outcome: ProviderSearchOutcome::Complete,
            hits: vec![SessionSearchHit {
                locator: SessionSearchLocator {
                    session_id: SessionId::new(),
                    sequence: 1,
                    record_id: Some("record-1".to_owned()),
                },
                content_kind: SearchContentKind::UserMessage,
                matched_field: SearchField::Text,
                provider_id: "provider".to_owned(),
                provider_rank: 1,
                provider_score: Some("opaque".to_owned()),
                preview: Some("match".to_owned()),
                preview_truncated: false,
            }],
            next_cursor: None,
            query_complete: true,
            coverage_complete: true,
            searched_content: vec![SearchContentKind::UserMessage],
            excluded_content: Vec::new(),
            message: None,
            progress: None,
            omissions: Vec::new(),
        }
    }

    #[test]
    fn ordinary_empty_content_request_excludes_large_output_from_provider_payload() {
        let mut provider = bcode_session_search::SessionSearchProviderInfo {
            plugin_id: "provider".to_owned(),
            capabilities: provider_capabilities("provider"),
            status: provider_status("provider"),
        };
        provider
            .capabilities
            .content_kinds
            .insert(SearchContentKind::ShellOutput);
        provider
            .capabilities
            .content_kinds
            .insert(SearchContentKind::ToolOutput);
        let ordinary =
            request_for_provider(&request(), &provider, &SessionSearchPlanPolicy::default());
        assert!(
            !ordinary
                .filters
                .content_kinds
                .contains(&SearchContentKind::ShellOutput)
        );
        assert!(
            !ordinary
                .filters
                .content_kinds
                .contains(&SearchContentKind::ToolOutput)
        );
        assert!(
            ordinary
                .filters
                .content_kinds
                .contains(&SearchContentKind::UserMessage)
        );

        let deep = request_for_provider(
            &request(),
            &provider,
            &SessionSearchPlanPolicy {
                execution_class: bcode_session_search::SessionSearchExecutionClass::Deep,
                ..SessionSearchPlanPolicy::default()
            },
        );
        assert!(
            deep.filters
                .content_kinds
                .contains(&SearchContentKind::ShellOutput)
        );
        assert!(
            deep.filters
                .content_kinds
                .contains(&SearchContentKind::ToolOutput)
        );
    }

    #[test]
    fn a_deep_search_is_advised_only_for_content_that_can_pass_the_filters() {
        let mut provider = bcode_session_search::SessionSearchProviderInfo {
            plugin_id: "provider".to_owned(),
            capabilities: provider_capabilities("provider"),
            status: provider_status("provider"),
        };
        provider.capabilities.content_kinds.extend([
            SearchContentKind::ShellOutput,
            SearchContentKind::ToolOutput,
        ]);
        let discovery = bcode_session_search::ListSessionSearchProvidersResponse {
            providers: vec![provider],
            failures: Vec::new(),
        };
        let left = |request: &SessionSearchRequest| {
            content_left_to_deep_search(request, &discovery, &SessionSearchPlanPolicy::default())
        };
        let mut request = request();
        assert_eq!(
            left(&request).into_iter().collect::<BTreeSet<_>>(),
            BTreeSet::from([
                SearchContentKind::ShellOutput,
                SearchContentKind::ToolOutput
            ])
        );
        request.filters.tool_statuses = BTreeSet::from(["failed".to_owned()]);
        assert_eq!(left(&request), [SearchContentKind::ShellOutput]);
        request.filters.tool_statuses.clear();
        request.filters.roles = BTreeSet::from([bcode_session_search::SearchMessageRole::User]);
        assert_eq!(left(&request), []);
    }

    #[test]
    fn ordinary_plan_never_invokes_scan_provider_without_explicit_deep_intent() {
        let mut indexed = bcode_session_search::SessionSearchProviderInfo {
            plugin_id: "indexed".to_owned(),
            capabilities: provider_capabilities("indexed"),
            status: provider_status("indexed"),
        };
        indexed
            .capabilities
            .content_kinds
            .insert(SearchContentKind::UserMessage);
        let mut scan = bcode_session_search::SessionSearchProviderInfo {
            plugin_id: "bcode.compressed-session-search".to_owned(),
            capabilities: provider_capabilities("bcode.compressed-session-search"),
            status: provider_status("bcode.compressed-session-search"),
        };
        scan.capabilities.execution = SearchExecutionKind::Scan;
        scan.capabilities.content_kinds = BTreeSet::from([
            SearchContentKind::ShellOutput,
            SearchContentKind::ToolOutput,
        ]);
        let discovery = bcode_session_search::ListSessionSearchProvidersResponse {
            providers: vec![indexed, scan],
            failures: Vec::new(),
        };

        let ordinary_request = request();
        let ordinary = bcode_session_search::plan_session_search_with_policy_and_routes(
            &ordinary_request,
            discovery.clone(),
            &SessionSearchPlanPolicy {
                per_provider_deadline_ms: 100,
                ..SessionSearchPlanPolicy::default()
            },
            &[],
        );
        assert!(
            ordinary
                .providers
                .iter()
                .all(|provider| provider.plugin_id != "bcode.compressed-session-search")
        );
        assert!(
            ordinary
                .failures
                .iter()
                .all(|failure| failure.plugin_id != "indexed")
        );
        assert!(
            ordinary
                .failures
                .iter()
                .all(|failure| failure.plugin_id != "bcode.compressed-session-search"),
            "deep-only providers are intentionally ineligible, not ordinary query failures"
        );

        let mut deep_request = request();
        deep_request.filters.content_kinds = BTreeSet::from([
            SearchContentKind::ShellOutput,
            SearchContentKind::ToolOutput,
        ]);
        let deep = bcode_session_search::plan_session_search_with_policy_and_routes(
            &deep_request,
            discovery,
            &SessionSearchPlanPolicy {
                execution_class: bcode_session_search::SessionSearchExecutionClass::Deep,
                per_provider_deadline_ms: 100,
                ..SessionSearchPlanPolicy::default()
            },
            &[],
        );
        assert!(
            deep.providers
                .iter()
                .any(|provider| { provider.plugin_id == "bcode.compressed-session-search" }),
            "providers={:?}, failures={:?}",
            deep.providers,
            deep.failures
        );
    }

    #[test]
    fn malformed_provider_response_fields_are_rejected() {
        let request = request();
        let mut malformed = response();
        malformed.hits[0].provider_rank = 0;
        assert!(validate_provider_response("provider", &request, &malformed).is_err());

        let mut malformed = response();
        malformed.hits[0].provider_score =
            Some("x".repeat(bcode_session_search::MAX_CURSOR_BYTES + 1));
        assert!(validate_provider_response("provider", &request, &malformed).is_err());

        let mut malformed = response();
        malformed.message = Some("x".repeat(bcode_session_search::MAX_HIT_PREVIEW_BYTES + 1));
        assert!(validate_provider_response("provider", &request, &malformed).is_err());

        let mut malformed = response();
        malformed.next_cursor = Some(bcode_session_search::SearchCursor {
            provider_id: "provider".to_owned(),
            query_fingerprint: String::new(),
            value: "cursor".to_owned(),
        });
        assert!(validate_provider_response("provider", &request, &malformed).is_err());
    }

    #[test]
    fn valid_provider_response_is_accepted() {
        assert_eq!(
            validate_provider_response("provider", &request(), &response()),
            Ok(())
        );
    }

    #[test]
    fn stale_hydration_is_reported_as_provider_failure() {
        let provider_response = response();
        let hit = provider_response.hits[0].clone();
        let mut aggregate = bcode_session_search::FederatedSessionSearchResponse {
            hits: vec![hit.clone()],
            query_complete: true,
            coverage_complete: true,
            providers: Vec::new(),
            failures: Vec::new(),
            excluded_content: Vec::new(),
        };
        let hydrated = vec![HydratedSessionSearchHit {
            hit,
            outcome: SearchHitHydrationOutcome::StaleLocator,
            event: None,
            message: Some("stale".to_owned()),
        }];
        report_hydration_outcomes(&mut aggregate, &hydrated, 12);
        assert!(!aggregate.query_complete);
        assert!(!aggregate.coverage_complete);
        assert_eq!(aggregate.failures.len(), 1);
        assert_eq!(
            aggregate.failures[0].stage,
            bcode_session_search::SessionSearchProviderStage::Hydration
        );
        assert_eq!(aggregate.failures[0].elapsed_ms, 12);
        assert_eq!(
            aggregate.failures[0].content,
            vec![SearchContentKind::UserMessage]
        );
    }

    #[test]
    fn configured_session_search_provider_inventory_is_identified_conservatively() {
        let config = bcode_plugin::ResolvedPluginConfig::new(
            serde_json::json!({"session_search_provider": true}),
            serde_json::json!({"session_search_provider": true}),
        );
        assert!(looks_like_session_search_provider(
            "custom.provider",
            Some(&config)
        ));
        assert!(looks_like_session_search_provider(
            "example.session-search",
            None
        ));
        assert!(!looks_like_session_search_provider(
            "unrelated.plugin",
            None
        ));
    }

    #[tokio::test]
    async fn explicit_provider_maintenance_requires_capability_and_confirmation() {
        let _guard = SEARCH_TEST_LOCK.lock().await;
        let state = state_with_providers(&[(FAST_PROVIDER_ID, TestProviderBehavior::Fast)]);

        let error = purge_provider(&state, FAST_PROVIDER_ID, "wrong".to_owned())
            .await
            .expect_err("wrong confirmation must fail");
        assert_eq!(error.code, SearchErrorCode::InvalidRequest);

        let purged = purge_provider(&state, FAST_PROVIDER_ID, "purge".to_owned())
            .await
            .expect("purge succeeds");
        assert_eq!(purged.provider_id, FAST_PROVIDER_ID);
        assert_eq!(purged.operation, contract::OP_PURGE.as_str());
        assert_eq!(purged.status.state, SearchProviderState::Ready);

        let rebuilt = rebuild_provider(&state, FAST_PROVIDER_ID, "rebuild".to_owned())
            .await
            .expect("rebuild succeeds");
        drop(state);
        assert_eq!(rebuilt.provider_id, FAST_PROVIDER_ID);
        assert_eq!(rebuilt.operation, contract::OP_REBUILD.as_str());
    }

    #[tokio::test]
    async fn global_search_disablement_prevents_inventory_ingestion_query_and_maintenance() {
        let _guard = SEARCH_TEST_LOCK.lock().await;
        APPLY_BATCH_CALLS.store(0, Ordering::SeqCst);
        let mut state = state_with_providers(&[(FAST_PROVIDER_ID, TestProviderBehavior::Fast)]);
        state.session_search_enabled = false;

        let inventory = list_providers(&state).await;
        assert_eq!(
            inventory.providers,
            [] as [bcode_session_search::SessionSearchProviderInfo; 0]
        );
        assert_eq!(
            inventory.failures,
            [] as [bcode_session_search::SessionSearchProviderFailure; 0]
        );

        let error = search_provider(&state, FAST_PROVIDER_ID, &request())
            .await
            .expect_err("query must be disabled");
        assert_eq!(error.code, SearchErrorCode::ProviderUnavailable);
        assert!(!error.retryable);

        let error = purge_provider(&state, FAST_PROVIDER_ID, "purge".to_owned())
            .await
            .expect_err("maintenance must be disabled");
        assert_eq!(error.code, SearchErrorCode::ProviderUnavailable);

        state
            .session_search_dirty
            .mark_committed(SessionId::new())
            .await;
        process_dirty_sessions(&state).await;
        drop(state);
        assert_eq!(APPLY_BATCH_CALLS.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn federated_runtime_preserves_fast_results_when_slow_provider_times_out() {
        let _guard = SEARCH_TEST_LOCK.lock().await;
        reset_slow_provider_state();
        let state = state_with_providers(&[
            (FAST_PROVIDER_ID, TestProviderBehavior::Fast),
            (SLOW_PROVIDER_ID, TestProviderBehavior::Slow),
        ]);
        let mut request = request();
        request.deadline_ms = Some(250);
        let policy = SessionSearchPlanPolicy {
            per_provider_deadline_ms: 40,
            ..SessionSearchPlanPolicy::default()
        };

        let started = std::time::Instant::now();
        let response =
            search_federated_with_policy_and_routes(&state, &request, &policy, &parallel_routes())
                .await
                .expect("federated search");

        let elapsed = started.elapsed();
        drop(state);
        assert!(elapsed < Duration::from_millis(200));
        assert!(SLOW_SEARCH_STARTED.load(Ordering::SeqCst));
        wait_for_slow_provider_to_finish().await;
        assert!(SLOW_SEARCH_CANCELLED.load(Ordering::SeqCst));
        assert!(SLOW_SEARCH_FINISHED.load(Ordering::SeqCst));
        assert_eq!(response.hits.len(), 1);
        assert_eq!(response.hits[0].provider_id, FAST_PROVIDER_ID);
        assert!(response.providers.iter().any(|provider| {
            provider.provider_id == FAST_PROVIDER_ID
                && provider.outcome == ProviderSearchOutcome::Complete
        }));
        assert!(response.failures.iter().any(|failure| {
            failure.plugin_id == SLOW_PROVIDER_ID
                && failure.error.code == SearchErrorCode::DeadlineExceeded
                && failure.stage == bcode_session_search::SessionSearchProviderStage::Execution
        }));
        assert!(!response.query_complete);
        assert!(!response.coverage_complete);
    }

    #[tokio::test]
    async fn federated_runtime_rejects_malformed_provider_without_losing_healthy_results() {
        let _guard = SEARCH_TEST_LOCK.lock().await;
        let state = state_with_providers(&[
            (FAST_PROVIDER_ID, TestProviderBehavior::Fast),
            (MALFORMED_PROVIDER_ID, TestProviderBehavior::Malformed),
        ]);
        let mut routes = parallel_routes();
        routes[0].provider_ids[1] = MALFORMED_PROVIDER_ID.to_owned();
        let response = search_federated_with_policy_and_routes(
            &state,
            &request(),
            &SessionSearchPlanPolicy {
                per_provider_deadline_ms: 100,
                ..SessionSearchPlanPolicy::default()
            },
            &routes,
        )
        .await
        .expect("federated search");
        drop(state);

        assert_eq!(response.hits.len(), 1);
        assert_eq!(response.hits[0].provider_id, FAST_PROVIDER_ID);
        assert!(response.failures.iter().any(|failure| {
            failure.plugin_id == MALFORMED_PROVIDER_ID
                && failure.error.code == SearchErrorCode::ProviderUnavailable
        }));
        assert!(!response.query_complete);
        assert!(!response.coverage_complete);
    }

    #[test]
    fn canonical_hydration_classifies_future_and_damaged_storage_without_guessing() {
        let hit = response().hits.remove(0);
        let future = hydration_error(
            hit.clone(),
            &bcode_session::SessionError::Db(bcode_session::db::SessionDbError::PersistedEvent(
                bcode_session::persisted::PersistedSessionEventError::UnsupportedSchemaVersion {
                    actual: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION
                        .saturating_add(1),
                    current: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
                },
            )),
        );
        assert_eq!(future.outcome, SearchHitHydrationOutcome::Incompatible);
        assert!(future.event.is_none());

        let damaged = hydration_error(
            hit,
            &bcode_session::SessionError::Db(
                bcode_session::db::SessionDbError::MigrationHistoryIncompatible {
                    reason: "unknown migration tail".to_owned(),
                },
            ),
        );
        assert_eq!(damaged.outcome, SearchHitHydrationOutcome::RepairRequired);
        assert!(damaged.event.is_none());
    }

    #[tokio::test]
    async fn canonical_deletion_cleanup_is_explicit_and_provider_scoped() {
        let _guard = SEARCH_TEST_LOCK.lock().await;
        REMOVE_SESSION_CALLS.store(0, Ordering::SeqCst);
        let state = state_with_providers(&[(FAST_PROVIDER_ID, TestProviderBehavior::Fast)]);
        let session_id = SessionId::new();
        remove_session_from_providers(&state, session_id, Some("generation".to_owned())).await;
        // One call for the records of each projection.
        assert_eq!(
            REMOVE_SESSION_CALLS.load(Ordering::SeqCst),
            usize::from(PROJECTION_REVISION)
        );
    }

    #[tokio::test]
    async fn provider_cleanup_rejection_is_non_fatal() {
        let _guard = SEARCH_TEST_LOCK.lock().await;
        REMOVE_SESSION_CALLS.store(0, Ordering::SeqCst);
        let state =
            state_with_providers(&[(FAST_PROVIDER_ID, TestProviderBehavior::RejectCleanup)]);
        remove_session_from_providers(&state, SessionId::new(), Some("generation".to_owned()))
            .await;
        // One call for the records of each projection.
        assert_eq!(
            REMOVE_SESSION_CALLS.load(Ordering::SeqCst),
            usize::from(PROJECTION_REVISION)
        );
    }

    #[test]
    fn projected_records_use_canonical_summary_scope_without_source_persistence_details() {
        let session_id = SessionId::new();
        let summary = bcode_session_models::SessionSummary {
            origin: None,
            automatic_title: None,
            automatic_title_source_sequence: None,
            parent_id: None,
            id: session_id,
            name: None,
            explicit_name: None,
            derived_title: None,
            title_source: bcode_session_models::SessionTitleSource::EmptyDraft,
            client_count: 0,
            created_at_ms: 10,
            updated_at_ms: 20,
            working_directory: std::path::PathBuf::from("/workspace/imported"),
            import: Some(bcode_session_models::SessionImportSummary {
                content_digest: None,
                source_id: "opencode".to_owned(),
                source_display_name: "OpenCode".to_owned(),
                external_session_id: "source-native-id".to_owned(),
                imported_at_ms: 30,
            }),
            execution: None,
            location: None,
        };
        let record = bcode_session_search::SessionSearchRecord {
            schema_version: CURRENT_SEARCH_RECORD_VERSION,
            record_id: "1:user-message:0".to_owned(),
            locator: SessionSearchLocator {
                session_id,
                sequence: 1,
                record_id: Some("1:user-message:0".to_owned()),
            },
            timestamp_ms: 1,
            content_kind: SearchContentKind::UserMessage,
            field: Some(SearchField::Text),
            text: Some("hello".to_owned()),
            attributes: std::collections::BTreeMap::new(),
            source_bytes: 5,
            normalized_bytes: 5,
            indexed_bytes: 5,
            truncated: false,
            source_range_start: Some(0),
            source_range_end: Some(5),
            chunk_ordinal: None,
            chunk_count: None,
            normalization_version: CURRENT_NORMALIZATION_VERSION,
            policy_version: CURRENT_SEARCH_POLICY_VERSION,
        };

        let record = apply_session_summary_attributes(record, &summary);

        assert_eq!(
            record
                .attributes
                .get("working_directory")
                .map(String::as_str),
            Some("/workspace/imported")
        );
        assert_eq!(
            record.attributes.get("source").map(String::as_str),
            Some("opencode")
        );
        assert!(
            !record
                .attributes
                .values()
                .any(|value| value == "source-native-id")
        );
        assert!(!record.attributes.contains_key("source_database"));
        assert!(!record.attributes.contains_key("source_path"));
    }

    #[test]
    fn canonical_generation_fingerprint_binds_identity_import_and_fork_but_not_mutable_metadata() {
        let session_id = SessionId::new();
        let mut summary = bcode_session_models::SessionSummary {
            origin: None,
            automatic_title: None,
            automatic_title_source_sequence: None,
            parent_id: None,
            id: session_id,
            name: None,
            explicit_name: None,
            derived_title: None,
            title_source: bcode_session_models::SessionTitleSource::EmptyDraft,
            client_count: 0,
            created_at_ms: 10,
            updated_at_ms: 20,
            working_directory: std::path::PathBuf::new(),
            import: None,
            execution: None,
            location: None,
        };
        let native = canonical_generation_fingerprint(&summary);
        summary.updated_at_ms = 999;
        summary.name = Some("renamed".to_owned());
        summary.explicit_name = Some("renamed".to_owned());
        summary.derived_title = Some("derived".to_owned());
        summary.working_directory = std::path::PathBuf::from("/renamed/workspace");
        assert_eq!(canonical_generation_fingerprint(&summary), native);
        summary.import = Some(bcode_session_models::SessionImportSummary {
            content_digest: None,
            source_id: "source".to_owned(),
            source_display_name: "Source".to_owned(),
            external_session_id: "external".to_owned(),
            imported_at_ms: 30,
        });
        let imported = canonical_generation_fingerprint(&summary);
        assert_ne!(imported, native);
    }

    #[tokio::test]
    async fn dirty_session_processing_projects_bounded_records_and_applies_provider_batch() {
        let _guard = SEARCH_TEST_LOCK.lock().await;
        APPLY_BATCH_CALLS.store(0, Ordering::SeqCst);
        let state = state_with_providers(&[(FAST_PROVIDER_ID, TestProviderBehavior::Fast)]);
        let working_directory = tempfile::tempdir().expect("workspace");
        let session = state
            .sessions
            .create_session(
                Some("ingestion".to_owned()),
                working_directory.path().to_path_buf(),
            )
            .await
            .expect("create session");
        state
            .sessions
            .append_context_compacted(session.id, "searchable bounded summary".to_owned(), 0)
            .await
            .expect("append event");
        state.session_search_dirty.mark_committed(session.id).await;

        process_dirty_sessions(&state).await;

        assert_eq!(APPLY_BATCH_CALLS.load(Ordering::SeqCst), 1);
        assert_eq!(
            state.session_search_dirty.snapshot().await.0,
            [] as [bcode_session_models::SessionId; 0]
        );
        drop(state);
    }

    #[tokio::test]
    async fn grouped_hydration_preserves_order_and_splits_sparse_session_ranges() {
        let state = state_with_providers(&[]);
        let working_directory = tempfile::tempdir().expect("workspace");
        let session = state
            .sessions
            .create_session(
                Some("grouped hydration".to_owned()),
                working_directory.path().to_path_buf(),
            )
            .await
            .expect("create session");
        for sequence in 0..70 {
            state
                .sessions
                .append_context_compacted(session.id, format!("event {sequence}"), 0)
                .await
                .expect("append event");
        }
        let sequences = [70, 2, 69, 10_000];
        let hits = sequences
            .into_iter()
            .enumerate()
            .map(|(rank, sequence)| SessionSearchHit {
                locator: SessionSearchLocator {
                    session_id: session.id,
                    sequence,
                    record_id: Some(format!("record-{sequence}")),
                },
                content_kind: SearchContentKind::Compaction,
                matched_field: SearchField::Text,
                provider_id: FAST_PROVIDER_ID.to_owned(),
                provider_rank: u32::try_from(rank + 1).expect("rank"),
                provider_score: None,
                preview: None,
                preview_truncated: false,
            })
            .collect();

        let hydrated = hydrate_hits(&state, hits).await;
        drop(state);

        assert_eq!(
            hydrated
                .iter()
                .map(|hit| hit.hit.locator.sequence)
                .collect::<Vec<_>>(),
            sequences
        );
        assert_eq!(hydrated[0].outcome, SearchHitHydrationOutcome::Hydrated);
        assert_eq!(hydrated[1].outcome, SearchHitHydrationOutcome::Hydrated);
        assert_eq!(hydrated[2].outcome, SearchHitHydrationOutcome::Hydrated);
        assert_eq!(hydrated[3].outcome, SearchHitHydrationOutcome::StaleLocator);
    }

    #[tokio::test]
    #[ignore = "manual canonical hydration performance baseline"]
    async fn benchmark_canonical_hit_hydration() {
        const DEFAULT_EVENTS: usize = 200;
        const MAX_EVENTS: usize = 100_000;
        const HITS: usize = 20;
        const RUNS: usize = 20;
        const HYDRATION_P95_BUDGET_US: u128 = 100_000;

        let events = std::env::var("BCODE_SESSION_SEARCH_HYDRATION_EVENTS")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(DEFAULT_EVENTS);
        assert!(events > 0 && events <= MAX_EVENTS);
        let state = state_with_providers(&[]);
        let working_directory = tempfile::tempdir().expect("workspace");
        let session = state
            .sessions
            .create_session(
                Some("hydration benchmark".to_owned()),
                working_directory.path().to_path_buf(),
            )
            .await
            .expect("create session");
        for sequence in 0..events {
            state
                .sessions
                .append_context_compacted(
                    session.id,
                    format!("hydration benchmark event {sequence}"),
                    0,
                )
                .await
                .expect("append event");
        }
        let tail = state
            .sessions
            .session_history_page(
                session.id,
                bcode_session_models::SessionHistoryQuery {
                    cursor: None,
                    limit: HITS,
                    direction: bcode_session_models::SessionHistoryDirection::Backward,
                },
            )
            .await
            .expect("read hydration locators");
        assert_eq!(tail.events.len(), HITS);
        let hits = tail
            .events
            .into_iter()
            .enumerate()
            .map(|(index, event)| SessionSearchHit {
                locator: SessionSearchLocator {
                    session_id: session.id,
                    sequence: event.sequence,
                    record_id: Some(format!("hydration-{index}")),
                },
                content_kind: SearchContentKind::Compaction,
                matched_field: SearchField::Text,
                provider_id: FAST_PROVIDER_ID.to_owned(),
                provider_rank: u32::try_from(index + 1).unwrap_or(u32::MAX),
                provider_score: None,
                preview: None,
                preview_truncated: false,
            })
            .collect::<Vec<_>>();
        let mut durations = Vec::with_capacity(RUNS);
        for _ in 0..RUNS {
            let started = Instant::now();
            let hydrated = hydrate_hits(&state, hits.clone()).await;
            durations.push(started.elapsed().as_micros());
            assert!(hydrated.iter().all(|hit| {
                hit.outcome == SearchHitHydrationOutcome::Hydrated && hit.event.is_some()
            }));
        }
        drop(state);
        durations.sort_unstable();
        let p50_us = durations[RUNS / 2];
        let p95_us = durations[(RUNS * 95 / 100).min(RUNS - 1)];
        let p99_us = durations[(RUNS * 99 / 100).min(RUNS - 1)];
        println!(
            "session_search_hydration_benchmark events={events} hits={HITS} runs={RUNS} p50_us={p50_us} p95_us={p95_us} p99_us={p99_us}"
        );
        assert!(
            p95_us <= HYDRATION_P95_BUDGET_US,
            "canonical hydration p95 {p95_us} us exceeds 100 ms budget"
        );
    }

    #[test]
    fn apply_batch_acknowledgment_rejects_conflicts_and_mismatches() {
        let request = ApplySearchRecordsRequest {
            provider_id: "provider".to_owned(),
            batch_id: "batch".to_owned(),
            generation: SearchCanonicalGeneration {
                session_id: SessionId::new(),
                fingerprint: "generation".to_owned(),
                last_sequence: Some(1),
            },
            expected_previous_sequence: None,
            expected_previous_session_text_bytes: 0,
            indexed_through_sequence: Some(1),
            records: Vec::new(),
        };
        let valid_duplicate = ApplySearchRecordsResponse {
            batch_id: "batch".to_owned(),
            outcome: bcode_session_search::ApplyBatchOutcome::Duplicate,
            applied_records: 0,
            indexed_through_sequence: 1,
        };
        assert!(validate_apply_batch_response(&request, valid_duplicate).is_ok());

        let conflict = ApplySearchRecordsResponse {
            batch_id: "batch".to_owned(),
            outcome: bcode_session_search::ApplyBatchOutcome::ConflictingDuplicate,
            applied_records: 0,
            indexed_through_sequence: 1,
        };
        assert!(validate_apply_batch_response(&request, conflict).is_err());

        let wrong_batch = ApplySearchRecordsResponse {
            batch_id: "other".to_owned(),
            outcome: bcode_session_search::ApplyBatchOutcome::Duplicate,
            applied_records: 0,
            indexed_through_sequence: 1,
        };
        assert!(validate_apply_batch_response(&request, wrong_batch).is_err());
    }

    #[test]
    fn deadline_continuation_resumes_after_last_complete_session() {
        let first = bcode_session_models::SessionSummary {
            origin: None,
            automatic_title: None,
            automatic_title_source_sequence: None,
            parent_id: None,
            id: SessionId::new(),
            name: Some("first".to_owned()),
            explicit_name: None,
            derived_title: None,
            title_source: bcode_session_models::SessionTitleSource::Explicit,
            client_count: 0,
            created_at_ms: 1,
            updated_at_ms: 10,
            working_directory: "/tmp".into(),
            import: None,
            execution: None,
            location: None,
        };
        let second = bcode_session_models::SessionSummary {
            origin: None,
            automatic_title: None,
            automatic_title_source_sequence: None,
            parent_id: None,
            id: SessionId::new(),
            name: Some("second".to_owned()),
            explicit_name: None,
            derived_title: None,
            title_source: bcode_session_models::SessionTitleSource::Explicit,
            client_count: 0,
            created_at_ms: 2,
            updated_at_ms: 20,
            working_directory: "/tmp".into(),
            import: None,
            execution: None,
            location: None,
        };
        let results = vec![
            SessionSearchBackfillSessionResult {
                session_id: first.id,
                outcome: SessionSearchBackfillOutcome::Complete,
                batches_applied: 1,
                indexed_through_sequence: Some(1),
                canonical_tail_sequence: Some(1),
                error: None,
            },
            SessionSearchBackfillSessionResult {
                session_id: second.id,
                outcome: SessionSearchBackfillOutcome::Incomplete,
                batches_applied: 1,
                indexed_through_sequence: Some(1),
                canonical_tail_sequence: Some(2),
                error: None,
            },
        ];

        assert_eq!(
            backfill_continuation_cursor(None, &[first.clone(), second], &results, true, None),
            Some(bcode_session_search::SessionSearchBackfillCursor {
                updated_at_ms: first.updated_at_ms,
                session_id: first.id,
            })
        );
    }

    #[test]
    fn cancellation_before_first_provider_produces_valid_terminal_aggregates() {
        let provider_ids = vec!["first".to_owned(), "second".to_owned()];
        let response =
            terminal_complete_backfill_response(&provider_ids, 1, 1, 1, true, Vec::new());
        assert!(response.cancelled);
        assert_eq!(response.providers.len(), 2);
        assert!(response.validate().is_ok());
    }

    #[tokio::test]
    async fn maintenance_scheduler_yields_to_waiting_ordinary_work_between_slices() {
        let scheduler = std::sync::Arc::new(SessionSearchWorkScheduler::default());
        let first_slice_started = std::sync::Arc::new(Notify::new());
        let release_first_slice = std::sync::Arc::new(Notify::new());
        let order = std::sync::Arc::new(Mutex::new(Vec::new()));

        let maintenance_scheduler = std::sync::Arc::clone(&scheduler);
        let maintenance_started = std::sync::Arc::clone(&first_slice_started);
        let maintenance_release = std::sync::Arc::clone(&release_first_slice);
        let maintenance_order = std::sync::Arc::clone(&order);
        let first = tokio::spawn(async move {
            maintenance_scheduler
                .run_maintenance(async {
                    maintenance_order.lock().await.push("maintenance-1");
                    maintenance_started.notify_waiters();
                    maintenance_release.notified().await;
                })
                .await;
        });
        first_slice_started.notified().await;

        let ordinary_scheduler = std::sync::Arc::clone(&scheduler);
        let ordinary_order = std::sync::Arc::clone(&order);
        let ordinary = tokio::spawn(async move {
            ordinary_scheduler
                .run_ordinary(async {
                    ordinary_order.lock().await.push("ordinary");
                })
                .await;
        });
        tokio::task::yield_now().await;
        release_first_slice.notify_waiters();
        first.await.expect("first maintenance slice");

        scheduler
            .run_maintenance(async {
                order.lock().await.push("maintenance-2");
            })
            .await;
        ordinary.await.expect("ordinary work");

        assert_eq!(
            *order.lock().await,
            vec!["maintenance-1", "ordinary", "maintenance-2"]
        );
    }

    #[tokio::test]
    async fn complete_backfill_selects_all_enabled_providers_deterministically() {
        let _guard = SEARCH_TEST_LOCK.lock().await;
        APPLY_BATCH_CALLS.store(0, Ordering::SeqCst);
        let state = state_with_providers(&[
            (SLOW_PROVIDER_ID, TestProviderBehavior::Fast),
            (FAST_PROVIDER_ID, TestProviderBehavior::Fast),
        ]);
        let workspace = tempfile::tempdir().expect("workspace");
        let session = state
            .sessions
            .create_session(
                Some("complete all providers".to_owned()),
                workspace.path().to_path_buf(),
            )
            .await
            .expect("create session");
        state
            .sessions
            .append_context_compacted(session.id, "index me".to_owned(), 0)
            .await
            .expect("append event");
        let cancellation = bcode_plugin_sdk::ServiceCancellation::default();
        let progress = std::sync::Mutex::new(Vec::new());
        let collect_progress = |update| progress.lock().expect("progress").push(update);

        let response = complete_backfill(
            &state,
            bcode_session_search::CompleteSessionSearchBackfillRequest {
                provider_id: None,
                session_ids: BTreeSet::from([session.id]),
                after_timestamp_ms: None,
                before_timestamp_ms: None,
                slice_deadline_ms: 5_000,
            },
            &cancellation,
            Some(&collect_progress),
        )
        .await
        .expect("complete backfill");
        drop(state);

        assert_eq!(
            response.provider_ids,
            vec![FAST_PROVIDER_ID.to_owned(), SLOW_PROVIDER_ID.to_owned()]
        );
        assert_eq!(response.providers.len(), 2);
        assert!(response.providers.iter().all(|provider| {
            provider.completed_sessions == 1
                && provider.failed_sessions == 0
                && provider.incomplete_sessions == 0
        }));
        assert_eq!(APPLY_BATCH_CALLS.load(Ordering::SeqCst), 2);
        let progress = progress.lock().expect("progress");
        assert!(
            progress
                .iter()
                .any(|update| update.providers_completed == 2)
        );
        assert!(progress.iter().all(|update| update.validate().is_ok()));
        let terminal_progress = progress.last().expect("terminal progress");
        assert_eq!(terminal_progress.selected_sessions, 2);
        assert_eq!(terminal_progress.visited_sessions, 2);
        assert_eq!(terminal_progress.completed_sessions, 2);
        assert_eq!(terminal_progress.incomplete_sessions, 0);
        assert_eq!(terminal_progress.failed_sessions, 0);
        assert_eq!(terminal_progress.providers.len(), 2);
        drop(progress);
    }

    #[tokio::test]
    async fn complete_backfill_traverses_more_than_two_catalog_pages_without_skipping_sessions() {
        // Pagination behaviour does not depend on the page size, and each persistent session is a
        // real database, so exercise three pages with a small page instead of 500+ sessions.
        const PAGE_SIZE: usize = 4;
        let _guard = SEARCH_TEST_LOCK.lock().await;
        APPLY_BATCH_CALLS.store(0, Ordering::SeqCst);
        let mut state = state_with_providers(&[(FAST_PROVIDER_ID, TestProviderBehavior::Fast)]);
        state.session_search_work = SessionSearchWorkScheduler::with_backfill_page_size(PAGE_SIZE);
        let workspace = tempfile::tempdir().expect("workspace");
        let session_count = PAGE_SIZE * 2 + 1;
        for index in 0..session_count {
            let session = state
                .sessions
                .create_session(
                    Some(format!("multi-page backfill {index}")),
                    workspace.path().to_path_buf(),
                )
                .await
                .expect("create session");
            state
                .sessions
                .append_context_compacted(session.id, format!("content {index}"), 0)
                .await
                .expect("append event");
        }

        let response = complete_backfill(
            &state,
            bcode_session_search::CompleteSessionSearchBackfillRequest {
                provider_id: Some(FAST_PROVIDER_ID.to_owned()),
                session_ids: BTreeSet::new(),
                after_timestamp_ms: None,
                before_timestamp_ms: None,
                slice_deadline_ms: 300_000,
            },
            &bcode_plugin_sdk::ServiceCancellation::default(),
            None,
        )
        .await
        .expect("complete multi-page backfill");
        drop(state);

        let provider = &response.providers[0];
        assert_eq!(provider.catalog_pages, 3);
        assert_eq!(provider.selected_sessions, session_count);
        assert_eq!(provider.completed_sessions, session_count);
        assert_eq!(provider.incomplete_sessions, 0);
        assert_eq!(provider.failed_sessions, 0);
        assert_eq!(APPLY_BATCH_CALLS.load(Ordering::SeqCst), session_count);
    }

    #[tokio::test]
    async fn complete_backfill_continues_after_provider_failure_and_reports_partial_failure() {
        let _guard = SEARCH_TEST_LOCK.lock().await;
        APPLY_BATCH_CALLS.store(0, Ordering::SeqCst);
        let state = state_with_providers(&[
            (
                UNAVAILABLE_PROVIDER_ID,
                TestProviderBehavior::UnavailableApply,
            ),
            (FAST_PROVIDER_ID, TestProviderBehavior::Fast),
        ]);
        let workspace = tempfile::tempdir().expect("workspace");
        let session = state
            .sessions
            .create_session(
                Some("partial provider failure".to_owned()),
                workspace.path().to_path_buf(),
            )
            .await
            .expect("create session");
        state
            .sessions
            .append_context_compacted(session.id, "index healthy provider".to_owned(), 0)
            .await
            .expect("append event");

        let response = complete_backfill(
            &state,
            bcode_session_search::CompleteSessionSearchBackfillRequest {
                provider_id: None,
                session_ids: BTreeSet::from([session.id]),
                after_timestamp_ms: None,
                before_timestamp_ms: None,
                slice_deadline_ms: 5_000,
            },
            &bcode_plugin_sdk::ServiceCancellation::default(),
            None,
        )
        .await
        .expect("complete backfill returns aggregate failure");
        drop(state);

        assert_eq!(
            response.provider_ids,
            vec![
                FAST_PROVIDER_ID.to_owned(),
                UNAVAILABLE_PROVIDER_ID.to_owned()
            ]
        );
        let healthy = response
            .providers
            .iter()
            .find(|provider| provider.provider_id == FAST_PROVIDER_ID)
            .expect("healthy provider result");
        assert_eq!(healthy.completed_sessions, 1);
        assert_eq!(healthy.failed_sessions, 0);
        assert!(healthy.error.is_none());
        let unavailable = response
            .providers
            .iter()
            .find(|provider| provider.provider_id == UNAVAILABLE_PROVIDER_ID)
            .expect("unavailable provider result");
        assert_eq!(unavailable.completed_sessions, 0);
        assert_eq!(unavailable.failed_sessions, 1);
        assert!(unavailable.error.is_none());
        assert_eq!(
            unavailable
                .failed_sessions
                .saturating_add(unavailable.incomplete_sessions),
            1,
            "terminal aggregate must retain the provider-local failed session"
        );
        assert_eq!(APPLY_BATCH_CALLS.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn complete_backfill_rerun_uses_provider_checkpoint_without_duplicate_apply() {
        let _guard = SEARCH_TEST_LOCK.lock().await;
        APPLY_BATCH_CALLS.store(0, Ordering::SeqCst);
        STATEFUL_CHECKPOINTS
            .lock()
            .expect("stateful checkpoints")
            .clear();
        STATEFUL_APPLY_PUBLISHED.store(false, Ordering::SeqCst);
        STATEFUL_APPLY_RELEASE.send_replace(true);
        let state = state_with_providers(&[(FAST_PROVIDER_ID, TestProviderBehavior::Stateful)]);
        let workspace = tempfile::tempdir().expect("workspace");
        let session = state
            .sessions
            .create_session(
                Some("idempotent complete backfill".to_owned()),
                workspace.path().to_path_buf(),
            )
            .await
            .expect("create session");
        state
            .sessions
            .append_context_compacted(session.id, "index once".to_owned(), 0)
            .await
            .expect("append event");
        let request = bcode_session_search::CompleteSessionSearchBackfillRequest {
            provider_id: Some(FAST_PROVIDER_ID.to_owned()),
            session_ids: BTreeSet::from([session.id]),
            after_timestamp_ms: None,
            before_timestamp_ms: None,
            slice_deadline_ms: 5_000,
        };
        let cancellation = bcode_plugin_sdk::ServiceCancellation::default();

        let first = complete_backfill(&state, request.clone(), &cancellation, None)
            .await
            .expect("first complete backfill");
        assert_eq!(first.providers[0].completed_sessions, 1);
        assert_eq!(APPLY_BATCH_CALLS.load(Ordering::SeqCst), 1);
        let second = complete_backfill(&state, request, &cancellation, None)
            .await
            .expect("second complete backfill");
        drop(state);
        assert_eq!(second.providers[0].completed_sessions, 1);
        assert_eq!(
            APPLY_BATCH_CALLS.load(Ordering::SeqCst),
            1,
            "fresh provider coverage must suppress duplicate apply calls"
        );
    }

    #[tokio::test]
    async fn published_checkpoint_recovers_when_first_coordinator_is_interrupted() {
        let _guard = SEARCH_TEST_LOCK.lock().await;
        APPLY_BATCH_CALLS.store(0, Ordering::SeqCst);
        STATEFUL_CHECKPOINTS
            .lock()
            .expect("stateful checkpoints")
            .clear();
        STATEFUL_APPLY_PUBLISHED.store(false, Ordering::SeqCst);
        STATEFUL_APPLY_RELEASE.send_replace(false);
        let state = std::sync::Arc::new(state_with_providers(&[(
            FAST_PROVIDER_ID,
            TestProviderBehavior::Stateful,
        )]));
        let workspace = tempfile::tempdir().expect("workspace");
        let session = state
            .sessions
            .create_session(
                Some("publication crash window".to_owned()),
                workspace.path().to_path_buf(),
            )
            .await
            .expect("create session");
        state
            .sessions
            .append_context_compacted(session.id, "publish before response".to_owned(), 0)
            .await
            .expect("append event");
        let request = bcode_session_search::CompleteSessionSearchBackfillRequest {
            provider_id: Some(FAST_PROVIDER_ID.to_owned()),
            session_ids: BTreeSet::from([session.id]),
            after_timestamp_ms: None,
            before_timestamp_ms: None,
            slice_deadline_ms: 5_000,
        };
        let first_state = std::sync::Arc::clone(&state);
        let first_request = request.clone();
        let first = tokio::spawn(async move {
            complete_backfill(
                &first_state,
                first_request,
                &bcode_plugin_sdk::ServiceCancellation::default(),
                None,
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while !STATEFUL_APPLY_PUBLISHED.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("provider publishes checkpoint");
        first.abort();
        STATEFUL_APPLY_RELEASE.send_replace(true);
        assert!(
            first
                .await
                .expect_err("coordinator is aborted")
                .is_cancelled()
        );
        APPLY_BATCH_CALLS.store(0, Ordering::SeqCst);

        let recovered = complete_backfill(
            &state,
            request,
            &bcode_plugin_sdk::ServiceCancellation::default(),
            None,
        )
        .await
        .expect("checkpoint recovery");
        drop(state);
        assert_eq!(recovered.providers[0].completed_sessions, 1);
        assert_eq!(
            APPLY_BATCH_CALLS.load(Ordering::SeqCst),
            0,
            "recovery must trust fresh provider coverage rather than redeliver"
        );
    }

    #[tokio::test]
    async fn concurrent_canonical_append_forces_complete_backfill_convergence() {
        let _guard = SEARCH_TEST_LOCK.lock().await;
        APPLY_BATCH_CALLS.store(0, Ordering::SeqCst);
        STATEFUL_CHECKPOINTS
            .lock()
            .expect("stateful checkpoints")
            .clear();
        STATEFUL_APPLY_PUBLISHED.store(false, Ordering::SeqCst);
        STATEFUL_APPLY_RELEASE.send_replace(false);
        let state = std::sync::Arc::new(state_with_providers(&[(
            FAST_PROVIDER_ID,
            TestProviderBehavior::Stateful,
        )]));
        let workspace = tempfile::tempdir().expect("workspace");
        let session = state
            .sessions
            .create_session(
                Some("concurrent convergence".to_owned()),
                workspace.path().to_path_buf(),
            )
            .await
            .expect("create session");
        state
            .sessions
            .append_context_compacted(session.id, "first tail".to_owned(), 0)
            .await
            .expect("first append");
        state.session_catalog.refresh_native_now(&state).await;
        let revision_started = state.session_catalog.revision();

        let task_state = std::sync::Arc::clone(&state);
        let operation = tokio::spawn(async move {
            complete_backfill(
                &task_state,
                bcode_session_search::CompleteSessionSearchBackfillRequest {
                    provider_id: Some(FAST_PROVIDER_ID.to_owned()),
                    session_ids: BTreeSet::from([session.id]),
                    after_timestamp_ms: None,
                    before_timestamp_ms: None,
                    slice_deadline_ms: 5_000,
                },
                &bcode_plugin_sdk::ServiceCancellation::default(),
                None,
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while !STATEFUL_APPLY_PUBLISHED.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("first provider publication");

        state
            .sessions
            .append_context_compacted(session.id, "concurrent tail".to_owned(), 0)
            .await
            .expect("concurrent append");
        let updated = state
            .sessions
            .session_summary(session.id)
            .await
            .expect("updated summary");
        state.session_catalog.upsert_native_session(updated).await;
        assert!(state.session_catalog.revision() > revision_started);
        STATEFUL_APPLY_RELEASE.send_replace(true);

        let response = operation
            .await
            .expect("operation task")
            .expect("converged complete backfill");
        assert!(response.convergence_passes >= 2);
        assert_eq!(response.providers[0].completed_sessions, 1);
        assert_eq!(response.providers[0].failed_sessions, 0);
        let canonical_tail = canonical_session_tail(&state, session.id)
            .await
            .expect("canonical tail")
            .expect("tail exists");
        drop(state);
        let checkpoint = STATEFUL_CHECKPOINTS
            .lock()
            .expect("stateful checkpoints")
            .get(FAST_PROVIDER_ID)
            .cloned()
            .expect("provider checkpoint");
        assert_eq!(checkpoint.indexed_through_sequence, canonical_tail);
        assert_eq!(APPLY_BATCH_CALLS.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn reinvocation_after_operation_loss_completes_from_provider_checkpoint() {
        let _guard = SEARCH_TEST_LOCK.lock().await;
        APPLY_BATCH_CALLS.store(0, Ordering::SeqCst);
        STATEFUL_CHECKPOINTS
            .lock()
            .expect("stateful checkpoints")
            .clear();
        STATEFUL_APPLY_PUBLISHED.store(false, Ordering::SeqCst);
        STATEFUL_APPLY_RELEASE.send_replace(false);
        let first_state = std::sync::Arc::new(state_with_providers(&[(
            FAST_PROVIDER_ID,
            TestProviderBehavior::Stateful,
        )]));
        let workspace = tempfile::tempdir().expect("workspace");
        let session = first_state
            .sessions
            .create_session(
                Some("operation loss recovery".to_owned()),
                workspace.path().to_path_buf(),
            )
            .await
            .expect("create session");
        first_state
            .sessions
            .append_context_compacted(session.id, "published before restart".to_owned(), 0)
            .await
            .expect("append event");
        let request = bcode_session_search::CompleteSessionSearchBackfillRequest {
            provider_id: Some(FAST_PROVIDER_ID.to_owned()),
            session_ids: BTreeSet::from([session.id]),
            after_timestamp_ms: None,
            before_timestamp_ms: None,
            slice_deadline_ms: 5_000,
        };
        let task_state = std::sync::Arc::clone(&first_state);
        let task_request = request.clone();
        let interrupted = tokio::spawn(async move {
            complete_backfill(
                &task_state,
                task_request,
                &bcode_plugin_sdk::ServiceCancellation::default(),
                None,
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while !STATEFUL_APPLY_PUBLISHED.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("provider checkpoint publication");
        interrupted.abort();
        STATEFUL_APPLY_RELEASE.send_replace(true);
        assert!(
            interrupted
                .await
                .expect_err("coordinator is aborted")
                .is_cancelled()
        );

        let sessions = first_state.sessions.clone();
        drop(first_state);
        let mut restarted =
            state_with_providers(&[(FAST_PROVIDER_ID, TestProviderBehavior::Stateful)]);
        restarted.sessions = sessions;
        APPLY_BATCH_CALLS.store(0, Ordering::SeqCst);
        let response = complete_backfill(
            &restarted,
            request,
            &bcode_plugin_sdk::ServiceCancellation::default(),
            None,
        )
        .await
        .expect("new invocation after operation loss");
        drop(restarted);

        assert_eq!(response.providers[0].completed_sessions, 1);
        assert_eq!(response.providers[0].failed_sessions, 0);
        assert_eq!(
            APPLY_BATCH_CALLS.load(Ordering::SeqCst),
            0,
            "new operation must continue from the durable provider checkpoint"
        );
    }

    #[tokio::test]
    async fn complete_backfill_scopes_one_provider_and_honors_precancellation() {
        let _guard = SEARCH_TEST_LOCK.lock().await;
        APPLY_BATCH_CALLS.store(0, Ordering::SeqCst);
        let state = state_with_providers(&[
            (FAST_PROVIDER_ID, TestProviderBehavior::Fast),
            (SLOW_PROVIDER_ID, TestProviderBehavior::Fast),
        ]);
        let cancellation = bcode_plugin_sdk::ServiceCancellation::default();
        cancellation.cancel();
        let response = complete_backfill(
            &state,
            bcode_session_search::CompleteSessionSearchBackfillRequest {
                provider_id: Some(FAST_PROVIDER_ID.to_owned()),
                session_ids: BTreeSet::new(),
                after_timestamp_ms: None,
                before_timestamp_ms: None,
                slice_deadline_ms: 5_000,
            },
            &cancellation,
            None,
        )
        .await
        .expect("cancelled complete backfill");
        drop(state);

        assert_eq!(response.provider_ids, vec![FAST_PROVIDER_ID.to_owned()]);
        assert!(response.cancelled);
        assert_eq!(APPLY_BATCH_CALLS.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn backfill_deadline_cancels_inflight_provider_ingestion() {
        let _guard = SEARCH_TEST_LOCK.lock().await;
        SLOW_APPLY_STARTED.store(false, Ordering::SeqCst);
        SLOW_APPLY_CANCELLED.store(false, Ordering::SeqCst);
        let state = state_with_providers(&[(SLOW_PROVIDER_ID, TestProviderBehavior::Slow)]);
        let working_directory = tempfile::tempdir().expect("workspace");
        let session = state
            .sessions
            .create_session(
                Some("cancel backfill".to_owned()),
                working_directory.path().to_path_buf(),
            )
            .await
            .expect("create session");
        state
            .sessions
            .append_context_compacted(session.id, "cancel me".to_owned(), 0)
            .await
            .expect("append event");

        let response = backfill_provider(
            &state,
            BackfillSessionSearchRequest {
                provider_id: SLOW_PROVIDER_ID.to_owned(),
                session_ids: BTreeSet::from([session.id]),
                after_timestamp_ms: None,
                before_timestamp_ms: None,
                cursor: None,
                deadline_ms: 2_000,
            },
        )
        .await
        .expect("backfill returns terminal cancellation progress");
        drop(state);

        assert!(SLOW_APPLY_STARTED.load(Ordering::SeqCst));
        // Timeout requests cancellation; the native worker observes it asynchronously.
        // Do not race its acknowledgement against the host's terminal response.
        tokio::time::timeout(Duration::from_secs(5), async {
            while !SLOW_APPLY_CANCELLED.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("native provider must acknowledge deadline cancellation");
        assert_eq!(response.failed_sessions, 0);
        assert_eq!(response.incomplete_sessions, 1);
        assert!(response.deadline_reached);
        assert_eq!(
            response.sessions[0].outcome,
            SessionSearchBackfillOutcome::Incomplete
        );
        assert!(response.sessions[0].error.is_none());
    }

    #[tokio::test]
    async fn backfill_caller_cancellation_cancels_inflight_provider_ingestion() {
        let _guard = SEARCH_TEST_LOCK.lock().await;
        let (acknowledgment, observed_cancellation) = tokio::sync::oneshot::channel();
        *SLOW_APPLY_ACK.lock().unwrap() = Some(acknowledgment);
        SLOW_APPLY_STARTED.store(false, Ordering::SeqCst);
        SLOW_APPLY_CANCELLED.store(false, Ordering::SeqCst);
        let state = state_with_providers(&[(SLOW_PROVIDER_ID, TestProviderBehavior::Slow)]);
        let working_directory = tempfile::tempdir().expect("workspace");
        let session = state
            .sessions
            .create_session(
                Some("caller cancel backfill".to_owned()),
                working_directory.path().to_path_buf(),
            )
            .await
            .expect("create session");
        state
            .sessions
            .append_context_compacted(session.id, "cancel me".to_owned(), 0)
            .await
            .expect("append event");
        let cancellation = bcode_plugin_sdk::ServiceCancellation::default();
        let cancel_signal = cancellation.clone();
        let cancel_task = tokio::spawn(async move {
            while !SLOW_APPLY_STARTED.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
            cancel_signal.cancel();
        });

        let response = backfill_provider_with_cancellation(
            &state,
            BackfillSessionSearchRequest {
                provider_id: SLOW_PROVIDER_ID.to_owned(),
                session_ids: BTreeSet::from([session.id]),
                after_timestamp_ms: None,
                before_timestamp_ms: None,
                cursor: None,
                deadline_ms: 5_000,
            },
            Some(&cancellation),
        )
        .await
        .expect("backfill returns terminal caller-cancellation progress");
        drop(state);
        cancel_task.await.expect("cancellation task");
        assert!(
            tokio::time::timeout(Duration::from_secs(5), observed_cancellation)
                .await
                .expect("native provider must acknowledge caller cancellation")
                .expect("native provider acknowledgment sender")
        );

        assert!(SLOW_APPLY_CANCELLED.load(Ordering::SeqCst));
        assert_eq!(response.failed_sessions, 1);
        assert!(!response.deadline_reached);
        let error = response.sessions[0].error.as_ref().expect("cancel error");
        assert!(error.retryable);
    }

    #[tokio::test]
    async fn incremental_ingestion_skips_degraded_provider_and_backs_off_without_canonical_reads() {
        let _guard = SEARCH_TEST_LOCK.lock().await;
        APPLY_BATCH_CALLS.store(0, Ordering::SeqCst);
        let state =
            state_with_providers(&[(FAST_PROVIDER_ID, TestProviderBehavior::IncompatiblePolicy)]);
        let workspace = tempfile::tempdir().expect("workspace");
        let session = state
            .sessions
            .create_session(
                Some("degraded provider".to_owned()),
                workspace.path().to_path_buf(),
            )
            .await
            .expect("create session");
        state
            .sessions
            .append_context_compacted(session.id, "not ingestible yet".to_owned(), 0)
            .await
            .expect("append event");

        state.session_search_dirty.mark_committed(session.id).await;
        process_dirty_sessions(&state).await;

        assert_eq!(
            APPLY_BATCH_CALLS.load(Ordering::SeqCst),
            0,
            "a provider that reports itself degraded must not receive apply_batch"
        );
        let counters = state.metrics.snapshot().counters;
        assert_eq!(
            counters
                .get("server.session_search.ingestion_session_requeued_total")
                .copied(),
            Some(1)
        );
        assert_eq!(
            state.session_search_dirty.retry_attempts(session.id).await,
            1
        );
        // The session stays queued but is not due until its backoff elapses, so repeated
        // worker wakeups cost no provider or canonical work.
        assert_eq!(
            state.session_search_dirty.snapshot().await.0,
            vec![session.id]
        );
        process_dirty_sessions(&state).await;
        assert_eq!(
            counters
                .get("server.session_search.ingestion_session_failed_total")
                .copied(),
            Some(1)
        );
        let failed_sessions = state
            .metrics
            .snapshot()
            .counters
            .get("server.session_search.ingestion_session_failed_total")
            .copied();
        drop(state);
        assert_eq!(
            failed_sessions,
            Some(1),
            "a deferred session must not be re-attempted before its backoff elapses"
        );
    }

    #[tokio::test]
    async fn provider_failure_modes_never_report_false_complete_coverage() {
        let _guard = SEARCH_TEST_LOCK.lock().await;
        for (behavior, expected) in [
            (TestProviderBehavior::QuotaApply, "quota_exceeded"),
            (TestProviderBehavior::CorruptApply, "corrupt_index"),
            (TestProviderBehavior::StaleApply, "stale_generation"),
            (TestProviderBehavior::IncompatiblePolicy, "content_disabled"),
            (
                TestProviderBehavior::UnavailableApply,
                "plugin service invocation failed",
            ),
        ] {
            let state = state_with_providers(&[(FAST_PROVIDER_ID, behavior)]);
            let workspace = tempfile::tempdir().expect("workspace");
            let session = state
                .sessions
                .create_session(
                    Some(format!("failure {expected}")),
                    workspace.path().to_path_buf(),
                )
                .await
                .expect("create session");
            state
                .sessions
                .append_context_compacted(session.id, "must not be complete".to_owned(), 0)
                .await
                .expect("append event");

            let response = complete_backfill(
                &state,
                bcode_session_search::CompleteSessionSearchBackfillRequest {
                    provider_id: Some(FAST_PROVIDER_ID.to_owned()),
                    session_ids: BTreeSet::from([session.id]),
                    after_timestamp_ms: None,
                    before_timestamp_ms: None,
                    slice_deadline_ms: 5_000,
                },
                &bcode_plugin_sdk::ServiceCancellation::default(),
                None,
            )
            .await
            .expect("failure remains a typed aggregate result");
            drop(state);
            let provider = &response.providers[0];
            assert_eq!(provider.completed_sessions, 0, "{expected}");
            assert_eq!(provider.incomplete_sessions, 0, "{expected}");
            assert_eq!(provider.failed_sessions, 1, "{expected}");
            assert!(
                provider.error.is_none(),
                "session-local failure is retained"
            );
        }
    }

    #[test]
    fn atomic_milestone_capacity_failure_preserves_checkpoint_and_records() {
        let event = bcode_session_models::SessionEvent {
            schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            session_id: bcode_session_models::SessionId::new(),
            sequence: 12,
            timestamp_ms: 123,
            provenance: None,
            kind: bcode_session_models::SessionEventKind::MilestonePublished {
                milestone: bcode_session_models::SessionMilestone {
                    evaluation_id: "capacity-test".to_owned(),
                    source: bcode_session_models::SessionMilestoneSource {
                        start_sequence: 2,
                        end_sequence: 9,
                        anchor_sequence: 6,
                    },
                    header: "Header".to_owned(),
                    description: "Description".to_owned(),
                    provenance: bcode_session_models::SessionMilestoneProvenance {
                        provider_id: "test".to_owned(),
                        model_id: "test".to_owned(),
                        input_truncated: false,
                    },
                },
            },
        };
        let bcode_session_search::projection::EventProjection::Records(records) =
            bcode_session_search::projection::project_event(
                &event,
                &bcode_session_search::projection::SearchProjectionPolicy::default(),
            )
            .expect("project milestone")
        else {
            panic!("milestone records");
        };
        let mut capabilities = provider_capabilities(FAST_PROVIDER_ID);
        capabilities.max_batch_records = 1;
        let error = projected_event_fits_batch(&records, 0, 0, &capabilities)
            .expect_err("atomic event cannot fit");
        assert!(!error.retryable_error());
        assert!(error.message.contains("increase provider batch capacity"));
        assert!(error.message.contains("checkpoint preserved"));
        capabilities.max_batch_records = 2;
        assert!(projected_event_fits_batch(&records, 0, 0, &capabilities).expect("event fits"));
        assert!(
            !projected_event_fits_batch(&records, 1, 0, &capabilities).expect("defer whole event")
        );
        capabilities.max_batch_text_bytes = 1;
        assert!(projected_event_fits_batch(&records, 0, 0, &capabilities).is_err());
        assert_eq!(records.len(), 2);
        assert!(records.iter().all(|record| record.locator.sequence == 12));
    }

    #[tokio::test]
    async fn insufficient_event_capacity_never_acknowledges_or_advances_checkpoint() {
        let state = {
            let _guard = SEARCH_TEST_LOCK.lock().await;
            APPLY_BATCH_CALLS.store(0, Ordering::SeqCst);
            state_with_providers(&[(FAST_PROVIDER_ID, TestProviderBehavior::Fast)])
        };
        let directory = tempfile::tempdir().expect("workspace");
        let session = state
            .sessions
            .create_session(None, directory.path().to_path_buf())
            .await
            .expect("create");
        state
            .sessions
            .append_context_compacted(session.id, "cannot fit one byte".to_owned(), 0)
            .await
            .expect("canonical content");
        let summary = state
            .sessions
            .session_summary(session.id)
            .await
            .expect("summary");
        let mut provider = list_providers(&state)
            .await
            .providers
            .into_iter()
            .find(|provider| provider.plugin_id == FAST_PROVIDER_ID)
            .expect("fast provider");
        provider.capabilities.content_kinds =
            BTreeSet::from([bcode_session_search::SearchContentKind::Compaction]);
        provider.capabilities.max_batch_text_bytes = 1;
        let error = ingest_provider_page(
            &state,
            session.id,
            &summary,
            &provider,
            "capacity-generation",
            None,
            0,
            None,
            None,
        )
        .await
        .expect_err("unavailable atomic capacity");
        drop(state);
        assert!(!error.retryable_error());
        assert!(error.message.contains("checkpoint preserved"));
        assert_eq!(APPLY_BATCH_CALLS.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn ingestion_rejects_checkpoint_ahead_of_canonical_tail_after_truncation() {
        let _guard = SEARCH_TEST_LOCK.lock().await;
        APPLY_BATCH_CALLS.store(0, Ordering::SeqCst);
        let state = state_with_providers(&[(FAST_PROVIDER_ID, TestProviderBehavior::Fast)]);
        let working_directory = tempfile::tempdir().expect("workspace");
        let session = state
            .sessions
            .create_session(
                Some("truncated canonical tail".to_owned()),
                working_directory.path().to_path_buf(),
            )
            .await
            .expect("create session");
        let summary = state
            .sessions
            .session_summary(session.id)
            .await
            .expect("read session summary");
        let canonical_tail = canonical_session_tail(&state, session.id)
            .await
            .expect("read canonical tail")
            .expect("created session has canonical events");
        let mut provider = list_providers(&state)
            .await
            .providers
            .into_iter()
            .find(|provider| provider.plugin_id == FAST_PROVIDER_ID)
            .expect("fast provider");
        provider
            .status
            .coverage
            .push(bcode_session_search::SessionSearchCoverage {
                generation: SearchCanonicalGeneration {
                    session_id: session.id,
                    fingerprint: projected_generation_fingerprint(
                        &canonical_generation_fingerprint(&summary),
                    ),
                    last_sequence: Some(canonical_tail),
                },
                content_kinds: BTreeSet::from([SearchContentKind::UserMessage]),
                indexed_through_sequence: Some(canonical_tail.saturating_add(1)),
                complete: true,
                indexed_text_bytes: 1,
                skipped_records: 0,
                truncated_records: 0,
                exclusions: Vec::new(),
            });

        let error = ingest_provider_pages(
            &state, session.id, &summary, &provider, 1, None, false, None,
        )
        .await
        .expect_err("checkpoint ahead of canonical tail must fail closed");
        drop(state);

        assert!(!error.retryable_error());
        assert!(
            error
                .message
                .contains("ahead of the canonical session tail")
        );
        assert_eq!(APPLY_BATCH_CALLS.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn explicit_backfill_reports_released_historical_session_as_migration_required() {
        let _guard = SEARCH_TEST_LOCK.lock().await;
        APPLY_BATCH_CALLS.store(0, Ordering::SeqCst);
        let state = state_with_providers(&[(FAST_PROVIDER_ID, TestProviderBehavior::Fast)]);
        let workspace = tempfile::tempdir().expect("workspace");
        let session = state
            .sessions
            .create_session(
                Some("released historical backfill".to_owned()),
                workspace.path().to_path_buf(),
            )
            .await
            .expect("create session");
        let root = state
            .sessions
            .session_store_root()
            .expect("persistent session root");
        let db = bcode_session::db::SessionDb::open_existing_turso_in_root(session.id, &root)
            .await
            .expect("open session DB");
        let source_writer_epoch = *bcode_session_migration::RELEASED_HISTORICAL_WRITER_EPOCHS
            .last()
            .expect("released writer inventory");
        db.database()
            .update("session_storage_contract")
            .value(
                "writer_epoch",
                switchy::database::DatabaseValue::Int64(i64::from(source_writer_epoch)),
            )
            .where_eq("contract_id", switchy::database::DatabaseValue::Int32(1))
            .execute(db.database())
            .await
            .expect("mark released historical writer");
        drop(db);

        let response = backfill_provider(
            &state,
            BackfillSessionSearchRequest {
                provider_id: FAST_PROVIDER_ID.to_owned(),
                session_ids: BTreeSet::from([session.id]),
                after_timestamp_ms: None,
                before_timestamp_ms: None,
                cursor: None,
                deadline_ms: 5_000,
            },
        )
        .await
        .expect("backfill returns categorized historical result");
        drop(state);

        assert_eq!(response.failed_sessions, 1);
        assert_eq!(APPLY_BATCH_CALLS.load(Ordering::SeqCst), 0);
        let error = response.sessions[0]
            .error
            .as_ref()
            .expect("migration-required error");
        assert_eq!(error.code, SearchErrorCode::MigrationRequired);
        assert!(!error.retryable);
        assert!(error.message.contains("explicit migration"));
    }

    #[tokio::test]
    async fn explicit_backfill_refuses_to_overlap_active_canonical_migration() {
        use bcode_session_models::{
            SessionMigrationProgress, SessionMigrationStage, SessionOpenOperationId,
            SessionOpenOperationSnapshot, SessionOpenTerminalOutcome,
        };
        use std::sync::Arc;

        let _guard = SEARCH_TEST_LOCK.lock().await;
        APPLY_BATCH_CALLS.store(0, Ordering::SeqCst);
        let state = state_with_providers(&[(FAST_PROVIDER_ID, TestProviderBehavior::Fast)]);
        let working_directory = tempfile::tempdir().expect("workspace");
        let session = state
            .sessions
            .create_session(
                Some("migration overlap".to_owned()),
                working_directory.path().to_path_buf(),
            )
            .await
            .expect("create session");
        state
            .sessions
            .append_context_compacted(session.id, "must not index yet".to_owned(), 0)
            .await
            .expect("append event");

        let blocker = Arc::new(tokio::sync::Notify::new());
        let task_blocker = Arc::clone(&blocker);
        let operation = state
            .session_migrations
            .operations()
            .start_or_join(
                SessionOpenOperationSnapshot {
                    operation_id: SessionOpenOperationId::new(),
                    revision: 0,
                    session_id: session.id,
                    source_writer_epoch: Some(5),
                    target_writer_epoch: 6,
                    progress: SessionMigrationProgress {
                        stage: SessionMigrationStage::WaitingForOwnership,
                        completed_units: None,
                        total_units: None,
                        unit: None,
                        message: "migration active".to_owned(),
                    },
                    outcome: None,
                    backup_path: None,
                },
                move |_| async move {
                    task_blocker.notified().await;
                    SessionOpenTerminalOutcome::Ready
                },
            )
            .await;
        assert!(state.session_migrations.is_active(session.id).await);

        let response = backfill_provider(
            &state,
            BackfillSessionSearchRequest {
                provider_id: FAST_PROVIDER_ID.to_owned(),
                session_ids: BTreeSet::from([session.id]),
                after_timestamp_ms: None,
                before_timestamp_ms: None,
                cursor: None,
                deadline_ms: 5_000,
            },
        )
        .await
        .expect("backfill returns explicit per-session overlap result");

        blocker.notify_one();
        let mut terminal = operation.subscribe();
        terminal
            .wait_for(|snapshot| snapshot.outcome.is_some())
            .await
            .expect("migration reaches terminal outcome");
        drop(state);

        assert_eq!(APPLY_BATCH_CALLS.load(Ordering::SeqCst), 0);
        assert_eq!(response.failed_sessions, 1);
        assert_eq!(response.sessions.len(), 1);
        assert_eq!(
            response.sessions[0].outcome,
            SessionSearchBackfillOutcome::Failed
        );
        let error = response.sessions[0].error.as_ref().expect("overlap error");
        assert_eq!(error.code, SearchErrorCode::ProviderUnavailable);
        assert!(error.retryable);
        assert!(error.message.contains("migration is active"));
    }

    #[tokio::test]
    async fn explicit_backfill_refuses_to_overlap_active_canonical_repair_maintenance() {
        let _guard = SEARCH_TEST_LOCK.lock().await;
        APPLY_BATCH_CALLS.store(0, Ordering::SeqCst);
        let state = state_with_providers(&[(FAST_PROVIDER_ID, TestProviderBehavior::Fast)]);
        let working_directory = tempfile::tempdir().expect("workspace");
        let session = state
            .sessions
            .create_session(
                Some("repair overlap".to_owned()),
                working_directory.path().to_path_buf(),
            )
            .await
            .expect("create session");
        let root = state
            .sessions
            .session_store_root()
            .expect("persistent session root");
        state
            .sessions
            .release_session_ownership(session.id)
            .await
            .expect("release runtime ownership");
        let maintenance =
            bcode_session::lease::acquire_session_maintenance_guard(&root, session.id)
                .expect("active repair maintenance guard");

        let response = backfill_provider(
            &state,
            BackfillSessionSearchRequest {
                provider_id: FAST_PROVIDER_ID.to_owned(),
                session_ids: BTreeSet::from([session.id]),
                after_timestamp_ms: None,
                before_timestamp_ms: None,
                cursor: None,
                deadline_ms: 5_000,
            },
        )
        .await
        .expect("backfill returns explicit per-session repair overlap result");
        drop(maintenance);
        drop(state);

        assert_eq!(APPLY_BATCH_CALLS.load(Ordering::SeqCst), 0);
        assert_eq!(response.failed_sessions, 1);
        let error = response.sessions[0].error.as_ref().expect("overlap error");
        assert!(error.retryable);
        assert!(error.message.contains("maintenance") || error.message.contains("owned"));
    }

    #[tokio::test]
    async fn explicit_backfill_indexes_only_selected_sessions_with_bounded_progress() {
        let _guard = SEARCH_TEST_LOCK.lock().await;
        APPLY_BATCH_CALLS.store(0, Ordering::SeqCst);
        let state = state_with_providers(&[(FAST_PROVIDER_ID, TestProviderBehavior::Fast)]);
        let working_directory = tempfile::tempdir().expect("workspace");
        let selected = state
            .sessions
            .create_session(
                Some("selected backfill".to_owned()),
                working_directory.path().to_path_buf(),
            )
            .await
            .expect("create selected session");
        let omitted = state
            .sessions
            .create_session(
                Some("omitted backfill".to_owned()),
                working_directory.path().to_path_buf(),
            )
            .await
            .expect("create omitted session");
        state
            .sessions
            .append_context_compacted(selected.id, "selected content".to_owned(), 0)
            .await
            .expect("append selected event");
        state
            .sessions
            .append_context_compacted(omitted.id, "omitted content".to_owned(), 0)
            .await
            .expect("append omitted event");

        let response = backfill_provider(
            &state,
            BackfillSessionSearchRequest {
                provider_id: FAST_PROVIDER_ID.to_owned(),
                session_ids: std::iter::once(selected.id).collect(),
                after_timestamp_ms: None,
                before_timestamp_ms: None,
                cursor: None,
                deadline_ms: 5_000,
            },
        )
        .await
        .expect("selected backfill");
        drop(state);

        assert_eq!(response.selected_sessions, 1);
        assert_eq!(response.sessions.len(), 1);
        assert_eq!(response.sessions[0].session_id, selected.id);
        assert_eq!(response.completed_sessions, 1);
        assert_eq!(response.failed_sessions, 0);
        assert!(!response.deadline_reached);
        assert!(!response.selection_truncated);
        assert!(response.next_cursor.is_none());
        assert_eq!(APPLY_BATCH_CALLS.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    #[ignore = "manual daemon ingestion-lag performance baseline"]
    async fn benchmark_daemon_incremental_ingestion_lag() {
        const DEFAULT_SESSIONS: usize = 8;
        const DEFAULT_EVENTS: usize = 64;
        const MAX_SESSIONS: usize = 32;
        const MAX_EVENTS: usize = 512;

        let sessions = std::env::var("BCODE_SESSION_SEARCH_INGESTION_SESSIONS")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(DEFAULT_SESSIONS);
        let events = std::env::var("BCODE_SESSION_SEARCH_INGESTION_EVENTS")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(DEFAULT_EVENTS);
        assert!((1..=MAX_SESSIONS).contains(&sessions));
        assert!((1..=MAX_EVENTS).contains(&events));

        let _guard = SEARCH_TEST_LOCK.lock().await;
        APPLY_BATCH_CALLS.store(0, Ordering::SeqCst);
        let state = state_with_providers(&[(FAST_PROVIDER_ID, TestProviderBehavior::Fast)]);
        let workspace = tempfile::tempdir().expect("workspace");
        let mut session_ids = Vec::with_capacity(sessions);
        for session_index in 0..sessions {
            let session = state
                .sessions
                .create_session(
                    Some(format!("ingestion benchmark {session_index}")),
                    workspace.path().to_path_buf(),
                )
                .await
                .expect("create session");
            for event_index in 0..events {
                state
                    .sessions
                    .append_context_compacted(
                        session.id,
                        format!("benchmark session {session_index} event {event_index}"),
                        0,
                    )
                    .await
                    .expect("append event");
            }
            session_ids.push(session.id);
        }

        let started = Instant::now();
        for session_id in &session_ids {
            state.session_search_dirty.mark_committed(*session_id).await;
        }
        process_dirty_sessions(&state).await;
        let elapsed = started.elapsed();
        let pending = state.session_search_dirty.snapshot().await.0;
        drop(state);
        assert_eq!(pending, [] as [bcode_session_models::SessionId; 0]);
        let calls = APPLY_BATCH_CALLS.load(Ordering::SeqCst);
        assert!(calls >= sessions);
        println!(
            "session_search_daemon_ingestion_benchmark sessions={sessions} events_per_session={events} total_events={} apply_calls={calls} ingestion_lag_us={} events_per_second={}",
            sessions * events,
            elapsed.as_micros(),
            (sessions * events) as u128 * 1_000_000 / elapsed.as_micros().max(1)
        );
    }

    #[tokio::test]
    async fn incremental_ingestion_drains_multiple_bounded_pages() {
        let _guard = SEARCH_TEST_LOCK.lock().await;
        APPLY_BATCH_CALLS.store(0, Ordering::SeqCst);
        let state = state_with_providers(&[(FAST_PROVIDER_ID, TestProviderBehavior::Fast)]);
        let working_directory = tempfile::tempdir().expect("workspace");
        let session = state
            .sessions
            .create_session(
                Some("multi-page ingestion".to_owned()),
                working_directory.path().to_path_buf(),
            )
            .await
            .expect("create session");
        for sequence in 0..300 {
            state
                .sessions
                .append_context_compacted(session.id, format!("summary {sequence}"), 0)
                .await
                .expect("append event");
        }
        state.session_search_dirty.mark_committed(session.id).await;

        process_dirty_sessions(&state).await;

        let pending = state.session_search_dirty.snapshot().await.0;
        drop(state);
        assert_eq!(APPLY_BATCH_CALLS.load(Ordering::SeqCst), 2);
        assert_eq!(pending, [] as [bcode_session_models::SessionId; 0]);
    }

    #[tokio::test]
    async fn dirty_session_queue_coalesces_and_bounds_committed_notifications() {
        let queue = SessionSearchDirtyQueue::default();
        let first = SessionId::new();
        queue.mark_committed(first).await;
        queue.mark_committed(first).await;
        let (sessions, rescan_required) = queue.snapshot().await;
        assert_eq!(sessions, vec![first]);
        assert!(!rescan_required);

        for _ in 1..MAX_DIRTY_SESSION_SEARCH_SESSIONS {
            queue.mark_committed(SessionId::new()).await;
        }
        queue.mark_committed(SessionId::new()).await;
        let (sessions, rescan_required) = queue.snapshot().await;
        assert_eq!(sessions.len(), MAX_DIRTY_SESSION_SEARCH_SESSIONS);
        assert!(rescan_required);
    }

    #[tokio::test]
    async fn dirty_session_queue_stays_empty_without_committed_mutations() {
        let queue = SessionSearchDirtyQueue::default();
        let (sessions, rescan_required) = queue.snapshot().await;
        assert_eq!(sessions, [] as [bcode_session_models::SessionId; 0]);
        assert!(!rescan_required);
    }

    #[test]
    fn incremental_retry_delay_backs_off_exponentially_and_saturates() {
        assert_eq!(incremental_retry_delay(1), INCREMENTAL_RETRY_DELAY);
        assert_eq!(incremental_retry_delay(2), INCREMENTAL_RETRY_DELAY * 2);
        assert_eq!(incremental_retry_delay(5), INCREMENTAL_RETRY_DELAY * 16);
        assert_eq!(incremental_retry_delay(64), INCREMENTAL_RETRY_MAX_DELAY);
        assert_eq!(
            incremental_retry_delay(u32::MAX),
            INCREMENTAL_RETRY_MAX_DELAY
        );
    }

    #[tokio::test]
    async fn dirty_session_retry_defers_due_time_parks_after_budget_and_resets_on_commit() {
        let queue = SessionSearchDirtyQueue::default();
        let session_id = SessionId::new();

        // A retryable failure keeps the session queued but not due until its backoff elapses.
        assert_eq!(
            queue.mark_retry(session_id).await,
            Some(INCREMENTAL_RETRY_DELAY)
        );
        assert_eq!(queue.retry_attempts(session_id).await, 1);
        assert!(queue.take().await.is_empty(), "session must not be due yet");
        assert_eq!(queue.snapshot().await.0, vec![session_id]);

        // Consecutive failures grow the delay and eventually exhaust the budget.
        for attempt in 2..=INCREMENTAL_RETRY_MAX_ATTEMPTS {
            assert_eq!(
                queue.mark_retry(session_id).await,
                Some(incremental_retry_delay(attempt))
            );
        }
        assert_eq!(queue.mark_retry(session_id).await, None);
        assert_eq!(queue.retry_attempts(session_id).await, 0);

        // A new canonical commit clears the backoff and makes the session immediately due.
        queue.mark_committed(session_id).await;
        assert_eq!(queue.retry_attempts(session_id).await, 0);
        assert_eq!(queue.take().await, vec![session_id]);
        assert_eq!(
            queue.snapshot().await.0,
            [] as [bcode_session_models::SessionId; 0]
        );
    }

    #[tokio::test]
    async fn dirty_session_retry_becomes_due_after_backoff_elapses() {
        let queue = SessionSearchDirtyQueue::default();
        let session_id = SessionId::new();
        assert_eq!(
            queue.mark_retry(session_id).await,
            Some(INCREMENTAL_RETRY_DELAY)
        );
        assert_eq!(
            queue.take().await,
            [] as [bcode_session_models::SessionId; 0]
        );
        // The retry schedules a wakeup once the backoff elapses; wait for it instead of sleeping.
        tokio::time::timeout(INCREMENTAL_RETRY_DELAY * 20, queue.notified())
            .await
            .expect("retry wakeup must fire after backoff");
        assert_eq!(queue.take().await, vec![session_id]);
        // Success clears the retry record so the next failure starts from the first delay.
        queue.mark_ingested(session_id).await;
        assert_eq!(queue.retry_attempts(session_id).await, 0);
    }

    #[allow(clippy::too_many_lines)]
    #[tokio::test]
    async fn all_search_disabled_preserves_complete_session_investigation_boundary() {
        let _guard = SEARCH_TEST_LOCK.lock().await;
        let root = tempfile::tempdir().expect("session root");
        let sessions = bcode_session::SessionManager::persistent(root.path()).expect("sessions");
        let state = crate::tests::test_server_state_with_plugins(
            sessions,
            bcode_plugin::PluginHost::default().into(),
        );
        let working_directory = root.path().join("workspace");
        std::fs::create_dir(&working_directory).expect("working directory");

        let inventory = list_providers(&state).await;
        assert_eq!(
            inventory.providers,
            [] as [bcode_session_search::SessionSearchProviderInfo; 0]
        );
        assert_eq!(
            inventory.failures,
            [] as [bcode_session_search::SessionSearchProviderFailure; 0]
        );

        let session = state
            .sessions
            .create_session(
                Some("disabled search".to_owned()),
                working_directory.clone(),
            )
            .await
            .expect("create session");
        let appended = state
            .sessions
            .append_context_compacted(session.id, "bounded summary".to_owned(), 0)
            .await
            .expect("append event");
        assert_eq!(appended.session_id, session.id);

        let listed = state.sessions.list_sessions(&working_directory).await;
        assert!(listed.iter().any(|summary| summary.id == session.id));
        let opened = state
            .sessions
            .prepare_session_open(session.id)
            .await
            .expect("prepare open");
        assert_eq!(
            opened.outcome,
            Some(bcode_session_models::SessionOpenTerminalOutcome::Ready)
        );

        let attached = state
            .sessions
            .attach_session_recent(session.id, bcode_session_models::ClientId::new(), 10)
            .await
            .expect("attach recent");
        assert!(
            attached
                .history
                .iter()
                .any(|event| event.sequence == appended.sequence)
        );
        let page = state
            .sessions
            .session_history_page(
                session.id,
                bcode_session_models::SessionHistoryQuery {
                    cursor: None,
                    limit: 10,
                    direction: bcode_session_models::SessionHistoryDirection::Backward,
                },
            )
            .await
            .expect("history page");
        assert!(
            page.events
                .iter()
                .any(|event| event.sequence == appended.sequence)
        );

        let exported = state
            .sessions
            .session_history(session.id)
            .await
            .expect("explicit export history");
        assert!(
            exported
                .iter()
                .any(|event| event.sequence == appended.sequence)
        );
        let inspection = state
            .sessions
            .session_inspection_page(
                session.id,
                bcode_session_models::SessionInspectionQuery {
                    category: bcode_session_models::SessionInspectionCategory::Compactions,
                    cursor: None,
                    limit: 10,
                    direction: bcode_session_models::SessionHistoryDirection::Backward,
                },
            )
            .await
            .expect("structured inspection");
        drop(state);
        assert!(
            inspection
                .events
                .iter()
                .any(|event| event.sequence == appended.sequence)
        );
    }

    #[tokio::test]
    async fn future_provider_status_is_isolated_as_incompatible() {
        let _guard = SEARCH_TEST_LOCK.lock().await;
        let state = state_with_providers(&[
            (FAST_PROVIDER_ID, TestProviderBehavior::Fast),
            (FUTURE_PROVIDER_ID, TestProviderBehavior::FutureStatus),
        ]);
        let inventory = list_providers(&state).await;
        drop(state);
        assert_eq!(inventory.providers.len(), 1);
        assert_eq!(inventory.providers[0].plugin_id, FAST_PROVIDER_ID);
        assert_eq!(inventory.failures.len(), 1);
        assert_eq!(inventory.failures[0].plugin_id, FUTURE_PROVIDER_ID);
        assert_eq!(
            inventory.failures[0].error.code,
            SearchErrorCode::FutureVersion
        );
        assert!(!inventory.failures[0].error.retryable);
    }

    #[tokio::test]
    async fn future_capability_enum_is_isolated_as_incompatible() {
        let _guard = SEARCH_TEST_LOCK.lock().await;
        let state = state_with_providers(&[
            (FAST_PROVIDER_ID, TestProviderBehavior::Fast),
            (
                FUTURE_CAPABILITY_PROVIDER_ID,
                TestProviderBehavior::FutureCapability,
            ),
        ]);
        let inventory = list_providers(&state).await;
        drop(state);
        assert_eq!(inventory.providers.len(), 1);
        assert_eq!(inventory.providers[0].plugin_id, FAST_PROVIDER_ID);
        assert_eq!(inventory.failures.len(), 1);
        assert_eq!(
            inventory.failures[0].plugin_id,
            FUTURE_CAPABILITY_PROVIDER_ID
        );
        assert_eq!(
            inventory.failures[0].error.code,
            SearchErrorCode::FutureVersion
        );
        assert!(!inventory.failures[0].error.retryable);
    }

    #[tokio::test]
    async fn unavailable_provider_service_is_isolated_without_losing_healthy_results() {
        let _guard = SEARCH_TEST_LOCK.lock().await;
        let state = state_with_providers(&[
            (FAST_PROVIDER_ID, TestProviderBehavior::Fast),
            (CRASH_PROVIDER_ID, TestProviderBehavior::Crash),
        ]);
        let routes = vec![SessionSearchContentRoute {
            content_kinds: BTreeSet::from([SearchContentKind::UserMessage]),
            mode: SessionSearchRouteMode::Parallel,
            provider_ids: vec![FAST_PROVIDER_ID.to_owned(), CRASH_PROVIDER_ID.to_owned()],
        }];
        let response = search_federated_with_policy_and_routes(
            &state,
            &request(),
            &SessionSearchPlanPolicy {
                per_provider_deadline_ms: 100,
                ..SessionSearchPlanPolicy::default()
            },
            &routes,
        )
        .await
        .expect("federated search");
        drop(state);
        assert_eq!(response.hits.len(), 1);
        assert_eq!(response.hits[0].provider_id, FAST_PROVIDER_ID);
        assert!(response.failures.iter().any(|failure| {
            failure.plugin_id == CRASH_PROVIDER_ID
                && failure.error.code == SearchErrorCode::ProviderUnavailable
                && failure.error.retryable
        }));
        assert!(!response.query_complete);
        assert!(!response.coverage_complete);
    }

    #[tokio::test]
    async fn timed_out_provider_cannot_reopen_terminal_federated_outcome() {
        let _guard = SEARCH_TEST_LOCK.lock().await;
        reset_slow_provider_state();
        let state = state_with_providers(&[(SLOW_PROVIDER_ID, TestProviderBehavior::Slow)]);
        let mut request = request();
        request.deadline_ms = Some(100);
        let routes = vec![SessionSearchContentRoute {
            content_kinds: BTreeSet::from([SearchContentKind::UserMessage]),
            mode: SessionSearchRouteMode::Primary,
            provider_ids: vec![SLOW_PROVIDER_ID.to_owned()],
        }];
        let response = search_federated_with_policy_and_routes(
            &state,
            &request,
            &SessionSearchPlanPolicy {
                per_provider_deadline_ms: 25,
                ..SessionSearchPlanPolicy::default()
            },
            &routes,
        )
        .await
        .expect("federated search");
        let terminal = serde_json::to_vec(&response).expect("terminal response encodes");

        wait_for_slow_provider_to_finish().await;
        drop(state);

        assert!(SLOW_SEARCH_CANCELLED.load(Ordering::SeqCst));
        assert!(SLOW_SEARCH_FINISHED.load(Ordering::SeqCst));
        assert_eq!(
            serde_json::to_vec(&response).expect("terminal response re-encodes"),
            terminal
        );
        assert_eq!(
            response.hits,
            [] as [bcode_session_search::SessionSearchHit; 0]
        );
        assert_eq!(response.providers.len(), 0);
        assert_eq!(response.failures.len(), 1);
        assert_eq!(
            response.failures[0].error.code,
            SearchErrorCode::DeadlineExceeded
        );
        assert!(!response.query_complete);
        assert!(!response.coverage_complete);
    }

    #[test]
    fn provider_errors_are_secret_safe_and_utf8_safely_bounded() {
        let secret = "sk-session-search-secret";
        let message = format!(
            "Authorization: Bearer {secret} api_key=query-secret {}",
            "é".repeat(5_000)
        );
        let bounded = bounded_message(&message);
        assert!(!bounded.contains(secret));
        assert!(!bounded.contains("query-secret"));
        assert!(bounded.contains("[REDACTED]"));
        assert!(bounded.chars().count() <= 4_110);
        assert!(bounded.ends_with("…[TRUNCATED]"));
    }
}

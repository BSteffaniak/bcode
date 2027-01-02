//! Calls for reports, occurrences, merges and statistics.

use bcode_client::BcodeClient;
use bcode_feedback_models::contract::client as endpoints;
use bcode_feedback_models::{
    ClearRegressionRequest, DetachOccurrenceRequest, ExportReportsPage, ExportReportsRequest,
    FeedbackItem, FeedbackStats, GetTranscriptRequest, MergeFeedbackRequest, OccurrenceTranscript,
    OutboxFlushResult, ReportFeedbackRequest, ReportQuery, ReportReceipt, StoredReport,
    UnmergeFeedbackRequest,
};

use crate::{FeedbackClientError, call};

/// File a report from an agent or a detector. It is saved before it is settled.
///
/// # Errors
/// [`FeedbackClientError::Invalid`] for an out-of-bounds request, or [`call`]'s errors,
/// including `forbidden` when configuration turns reports off.
pub async fn report(
    client: &BcodeClient,
    request: &ReportFeedbackRequest,
) -> Result<ReportReceipt, FeedbackClientError> {
    request
        .validate()
        .map_err(|error| FeedbackClientError::Invalid(error.to_string()))?;
    call::<endpoints::ReportEndpoint>(client, request).await
}

/// Stored reports, newest first.
///
/// # Errors
/// [`call`]'s errors.
pub async fn reports(
    client: &BcodeClient,
    query: &ReportQuery,
) -> Result<Vec<StoredReport>, FeedbackClientError> {
    call::<endpoints::ReportsEndpoint>(client, query).await
}

/// Merge one item into another, as the person. Returns the survivor.
///
/// # Errors
/// [`call`]'s errors.
pub async fn merge(
    client: &BcodeClient,
    request: &MergeFeedbackRequest,
) -> Result<FeedbackItem, FeedbackClientError> {
    call::<endpoints::MergeEndpoint>(client, request).await
}

/// Undo the merge of an item, as the person. Returns the restored item.
///
/// # Errors
/// [`call`]'s errors.
pub async fn unmerge(
    client: &BcodeClient,
    request: &UnmergeFeedbackRequest,
) -> Result<FeedbackItem, FeedbackClientError> {
    call::<endpoints::UnmergeEndpoint>(client, request).await
}

/// Detach an occurrence, as the person; its report goes back to the intake agent.
///
/// # Errors
/// [`call`]'s errors, including `forbidden` for the occurrence that created the item.
pub async fn detach_occurrence(
    client: &BcodeClient,
    request: &DetachOccurrenceRequest,
) -> Result<FeedbackItem, FeedbackClientError> {
    call::<endpoints::DetachOccurrenceEndpoint>(client, request).await
}

/// Clear a suspected regression, as the person.
///
/// # Errors
/// [`call`]'s errors.
pub async fn clear_regression(
    client: &BcodeClient,
    request: &ClearRegressionRequest,
) -> Result<FeedbackItem, FeedbackClientError> {
    call::<endpoints::ClearRegressionEndpoint>(client, request).await
}

/// How reports were settled, and what deduplication cost.
///
/// # Errors
/// [`call`]'s errors.
pub async fn stats(client: &BcodeClient) -> Result<FeedbackStats, FeedbackClientError> {
    call::<endpoints::StatsEndpoint>(client, &()).await
}

/// Read the captured session transcript of an occurrence.
///
/// # Errors
/// [`call`]'s errors, including `not_found` when the occurrence has no transcript and `forbidden`
/// when authenticated with a machine credential.
pub async fn get_transcript(
    client: &BcodeClient,
    request: &GetTranscriptRequest,
) -> Result<OccurrenceTranscript, FeedbackClientError> {
    call::<endpoints::GetTranscriptEndpoint>(client, request).await
}

/// Export stored and locally queued reports, oldest first, for cross-machine collection.
///
/// # Errors
/// [`FeedbackClientError::Invalid`] for an out-of-bounds limit, or [`call`]'s errors.
pub async fn export_reports(
    client: &BcodeClient,
    request: &ExportReportsRequest,
) -> Result<ExportReportsPage, FeedbackClientError> {
    request
        .validate()
        .map_err(|error| FeedbackClientError::Invalid(error.to_string()))?;
    call::<endpoints::ExportReportsEndpoint>(client, request).await
}

/// Flush locally queued offline reports to the configured remote feedback service.
///
/// # Errors
/// [`call`]'s errors.
pub async fn flush_outbox(client: &BcodeClient) -> Result<OutboxFlushResult, FeedbackClientError> {
    call::<endpoints::FlushOutboxEndpoint>(client, &()).await
}

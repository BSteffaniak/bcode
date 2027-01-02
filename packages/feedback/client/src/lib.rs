#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Feedback over a Bcode daemon client: typed `feedback/v1` calls and intake turns.
//!
//! Calls act for the person, except those for agents and detectors, such as [`agent_note`],
//! [`resolve`] and [`report`]. The intake session is the single long-lived session that
//! triages new items as follow-up turns, so it keeps what it learns across unrelated items.
//!
//! Submitting clients record an item together with its triage request
//! ([`record_for_triage`]) and try to deliver it at once ([`deliver`]); the daemon's
//! dispatcher ([`worker`]) delivers whatever is still queued, with backoff and across
//! restarts. [`ensure_intake_session`] and [`submit_generation`] are parts of one delivery;
//! [`wait_for_reply`] waits for the delivered turn's reply.
//!
//! [`create_work_session`] and [`submit_work`] start an agent session that investigates or fixes items and records its
//! outcome back on them.

pub mod adjudication;
pub mod dispatch;
mod intake;
mod reports;
mod work;
pub mod worker;

use bcode_client::BcodeClient;
use bcode_feedback_models::contract::client as endpoints;
use bcode_feedback_models::wire::{Operation, Wire as _};
use bcode_feedback_models::{
    AnswerFeedbackRequest, AttachFeedbackRequest, DetachFeedbackRequest, EditFeedbackRequest,
    FEEDBACK_PLUGIN_ID, FeedbackItem, FeedbackPage, FeedbackQuery, GetFeedbackRequest,
    LinkFeedbackRequest, NoteFeedbackRequest, RecordFeedbackRequest, ResolveFeedbackRequest,
    SetFeedbackStatusRequest, UpdateFeedbackRequest,
};

pub use bcode_feedback_models::MAX_APP_INSTRUCTIONS_BYTES;
pub use dispatch::{
    ClaimIntake, DELIVERY_LEASE, Delivery, deliver, deliver_leased, holder, record_for_triage,
    request_triage,
};
pub use intake::{
    IntakeReceipt, SubmitFailure, ensure_intake_session, final_reply, intake_context,
    is_owned_elsewhere_session_code, is_unwritable_session_code, replace_intake_session,
    submit_generation, submit_to_intake, turn_text, wait_for_reply,
};
pub use reports::{
    clear_regression, detach_occurrence, export_reports, flush_outbox, get_transcript, merge,
    report, reports, stats, unmerge,
};
pub use work::{
    WorkItem, WorkMode, WorkRequest, WorkStart, WorkWorktree, app_repository, create_work_session,
    create_work_worktree, load_work_item, started_note, submit_work, work_prompt, work_title,
    worktree_name,
};

/// Failure of a feedback call.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FeedbackClientError {
    /// The daemon or its feedback service could not be reached, or answered with something
    /// undecodable.
    #[error("feedback service unavailable: {0}")]
    Unavailable(String),
    /// The feedback service rejected the call; `code` is stable (`not_found`, `forbidden`,
    /// `invalid_request`, `attachment_rejected`, ...).
    #[error("{message} ({code})")]
    Service {
        /// Stable service error code.
        code: String,
        /// Explanation.
        message: String,
    },
    /// The request is malformed and was not sent.
    #[error("{0}")]
    Invalid(String),
    /// The intake session could not be created, reached, or used.
    #[error("{0}")]
    Intake(String),
    /// This Bcode cannot write the intake session: it uses storage features this build lacks.
    #[error("intake session {session_id} cannot be written by this Bcode: {message}")]
    IntakeIncompatible {
        /// The stored intake session.
        session_id: String,
        /// The daemon's explanation.
        message: String,
    },
    /// Another Bcode daemon currently owns the intake session, so this daemon cannot use it.
    #[error("intake session {session_id} is open in another Bcode daemon: {message}")]
    IntakeOwnedElsewhere {
        /// The stored intake session.
        session_id: String,
        /// The daemon's explanation.
        message: String,
    },
    /// A session working on feedback could not be created or started.
    #[error("{0}")]
    Work(String),
}

impl FeedbackClientError {
    /// A stable code for callers that relay the failure, such as the session bridge.
    #[must_use]
    pub fn code(&self) -> &str {
        match self {
            Self::Unavailable(_) => "feedback_unavailable",
            Self::Service { code, .. } => code,
            Self::Invalid(_) => "invalid_request",
            Self::Intake(_) => "feedback_intake_failed",
            Self::IntakeIncompatible { .. } => "feedback_intake_incompatible",
            Self::IntakeOwnedElsewhere { .. } => "feedback_intake_owned_elsewhere",
            Self::Work(_) => "feedback_work_failed",
        }
    }
}

/// Record a new item.
///
/// # Errors
/// [`FeedbackClientError::Invalid`] for an out-of-bounds request, or [`call`]'s errors.
pub async fn record(
    client: &BcodeClient,
    request: &RecordFeedbackRequest,
) -> Result<FeedbackItem, FeedbackClientError> {
    request
        .validate()
        .map_err(|error| FeedbackClientError::Invalid(error.to_string()))?;
    call::<endpoints::RecordFeedbackEndpoint>(client, request).await
}

/// Read one item.
///
/// # Errors
/// [`call`]'s errors, including `not_found`.
pub async fn get(
    client: &BcodeClient,
    request: &GetFeedbackRequest,
) -> Result<FeedbackItem, FeedbackClientError> {
    call::<endpoints::GetEndpoint>(client, request).await
}

/// List matching items in the query's order, newest first by default.
///
/// # Errors
/// [`call`]'s errors.
pub async fn list(
    client: &BcodeClient,
    query: &FeedbackQuery,
) -> Result<FeedbackPage, FeedbackClientError> {
    call::<endpoints::ListFeedbackEndpoint>(client, query).await
}

/// Change an item's status, as the person whatever `request.actor` says.
///
/// # Errors
/// [`call`]'s errors.
pub async fn set_status(
    client: &BcodeClient,
    request: &SetFeedbackStatusRequest,
) -> Result<FeedbackItem, FeedbackClientError> {
    call::<endpoints::SetStatusEndpoint>(client, request).await
}

/// Link one item to another.
///
/// # Errors
/// [`call`]'s errors.
pub async fn link(
    client: &BcodeClient,
    request: &LinkFeedbackRequest,
) -> Result<FeedbackItem, FeedbackClientError> {
    call::<endpoints::LinkEndpoint>(client, request).await
}

/// Copy a file or directory into an item.
///
/// # Errors
/// [`FeedbackClientError::Invalid`] for a malformed request, or [`call`]'s errors, including
/// `attachment_rejected`.
pub async fn attach(
    client: &BcodeClient,
    request: &AttachFeedbackRequest,
) -> Result<FeedbackItem, FeedbackClientError> {
    request
        .validate()
        .map_err(|error| FeedbackClientError::Invalid(error.to_string()))?;
    call::<endpoints::AttachEndpoint>(client, request).await
}

/// Replace an item's text as the person, keeping the previous wording in its history.
///
/// # Errors
/// [`FeedbackClientError::Invalid`] for empty or oversized text, or [`call`]'s errors.
pub async fn edit(
    client: &BcodeClient,
    request: &EditFeedbackRequest,
) -> Result<FeedbackItem, FeedbackClientError> {
    request
        .validate()
        .map_err(|error| FeedbackClientError::Invalid(error.to_string()))?;
    call::<endpoints::EditEndpoint>(client, request).await
}

/// Add a note as the person whatever `request.actor` says.
///
/// # Errors
/// [`FeedbackClientError::Invalid`] for an empty or oversized note, or [`call`]'s errors.
pub async fn note(
    client: &BcodeClient,
    request: &NoteFeedbackRequest,
) -> Result<FeedbackItem, FeedbackClientError> {
    request
        .validate()
        .map_err(|error| FeedbackClientError::Invalid(error.to_string()))?;
    call::<endpoints::NoteEndpoint>(client, request).await
}

/// Add a note written by an agent; it is recorded as the agent's whatever `request.actor`
/// says.
///
/// # Errors
/// [`FeedbackClientError::Invalid`] for an empty or oversized note, or [`call`]'s errors.
pub async fn agent_note(
    client: &BcodeClient,
    request: &NoteFeedbackRequest,
) -> Result<FeedbackItem, FeedbackClientError> {
    request
        .validate()
        .map_err(|error| FeedbackClientError::Invalid(error.to_string()))?;
    call::<endpoints::AgentNoteEndpoint>(client, request).await
}

/// Mark an item resolved by an agent, with how it was resolved, the session and commits, so
/// it waits for the person to verify it.
///
/// # Errors
/// [`FeedbackClientError::Invalid`] for an empty or oversized note or malformed references, or
/// [`call`]'s errors, including `forbidden` when configuration withholds agent resolution, a
/// person already verified or dismissed the item, or it was merged into another.
pub async fn resolve(
    client: &BcodeClient,
    request: &ResolveFeedbackRequest,
) -> Result<FeedbackItem, FeedbackClientError> {
    request
        .validate()
        .map_err(|error| FeedbackClientError::Invalid(error.to_string()))?;
    call::<endpoints::ResolveEndpoint>(client, request).await
}

/// Answer a triage question as the person.
///
/// # Errors
/// [`FeedbackClientError::Invalid`] for an empty or oversized answer, or [`call`]'s errors,
/// including `forbidden` when there is no such unanswered question, or there are several and
/// none was chosen.
pub async fn answer(
    client: &BcodeClient,
    request: &AnswerFeedbackRequest,
) -> Result<FeedbackItem, FeedbackClientError> {
    request
        .validate()
        .map_err(|error| FeedbackClientError::Invalid(error.to_string()))?;
    call::<endpoints::AnswerEndpoint>(client, request).await
}

/// Set or clear fields, and set or remove facets, as the person.
///
/// # Errors
/// [`FeedbackClientError::Invalid`] for out-of-bounds values, or [`call`]'s errors, including
/// `forbidden` for a request that asks for no change.
pub async fn update(
    client: &BcodeClient,
    request: &UpdateFeedbackRequest,
) -> Result<FeedbackItem, FeedbackClientError> {
    request
        .validate()
        .map_err(|error| FeedbackClientError::Invalid(error.to_string()))?;
    call::<endpoints::UpdateEndpoint>(client, request).await
}

/// Remove an attachment as the person whatever `request.actor` says, deleting its stored copy.
///
/// # Errors
/// [`call`]'s errors, including `forbidden` for an unknown attachment.
pub async fn detach(
    client: &BcodeClient,
    request: &DetachFeedbackRequest,
) -> Result<FeedbackItem, FeedbackClientError> {
    call::<endpoints::DetachEndpoint>(client, request).await
}

/// Call one `feedback/v1` operation with its checked frames.
///
/// # Errors
/// * [`FeedbackClientError::Unavailable`] when the daemon or service cannot be reached or
///   answers with something undecodable.
/// * [`FeedbackClientError::Service`] when the service rejects the call.
/// * [`FeedbackClientError::Invalid`] when the request cannot be encoded.
pub async fn call<E: Operation>(
    client: &BcodeClient,
    asked: &E::Asked,
) -> Result<E::Answer, FeedbackClientError>
where
    E::Asked: Clone + Sync,
{
    let payload = bcode_plugin_sdk::endpoint_request_payload::<E>(&E::request(asked.clone()))
        .map_err(|error| FeedbackClientError::Invalid(error.to_string()))?;
    let response = client
        .invoke_plugin_service(
            FEEDBACK_PLUGIN_ID.into(),
            E::INTERFACE_ID.as_str().into(),
            E::OPERATION.as_str().into(),
            payload,
        )
        .await
        .map_err(|error| FeedbackClientError::Unavailable(error.to_string()))?;
    if let Some(error) = response.error {
        return Err(FeedbackClientError::Service {
            code: error.code,
            message: error.message,
        });
    }
    let unexpected = |error: String| {
        FeedbackClientError::Unavailable(format!("unexpected feedback service response: {error}"))
    };
    let response = bcode_plugin_sdk::decode_endpoint_response_payload::<E>(&response.payload)
        .map_err(|error| unexpected(error.to_string()))?;
    E::Answer::from_wire(response).map_err(|error| unexpected(error.to_string()))
}

#[cfg(test)]
mod tests;

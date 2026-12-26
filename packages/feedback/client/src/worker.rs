//! The daemon's triage dispatcher: delivers queued triage requests that no submitting client
//! finished, and notices intake turns that ended without triaging their item.
//!
//! It runs beside the daemon and talks to it like any client, so it needs nothing from the
//! application that reported the feedback: items queued while the intake session or its
//! model was unavailable, or whose application closed, are delivered once the daemon (or a
//! restarted one) can deliver them. Every pass is bounded. Passes also do the report work of
//! [`crate::adjudication`]: settling and delivering reports, and posting notices to sessions.
//!
//! An intake turn queued behind another keeps its submitting client's execution context. When
//! that client is gone before the turn runs (its application closed, or the daemon restarted),
//! the session holds the turn, and every turn queued after it, until someone restores or
//! cancels it. The dispatcher cancels such a held turn of an item, which it owns, and delivers
//! the item again as a new turn.

use std::time::Duration;

use bcode_client::{BcodeClient, ClientError};
use bcode_feedback_models::FEEDBACK_INTAKE_APP_ID;
use bcode_feedback_models::contract::client as endpoints;
use bcode_feedback_models::{
    IntakeTurnEnding, LeaseDueTriageRequest, StartedTriage, StartedTriageQuery, TriageLease,
    TriageTurnEndedRequest,
};
use bcode_session_models::{
    MAX_SESSION_HISTORY_READ_EVENTS, ModelTurnOutcome, SessionEventKind, SessionHistoryDirection,
    SessionHistoryQuery, SessionId, SubmissionQueueBlocker, SubmissionQueueStatus,
    SubmissionStatus,
};

use crate::dispatch::{DELIVERY_LEASE, deliver_leased};
use crate::{FeedbackClientError, call};

/// Queued items delivered per pass.
const DELIVERIES_PER_PASS: usize = 8;
/// Started items checked per pass.
const CHECKS_PER_PASS: usize = 16;

/// How often the dispatcher looks for work.
#[derive(Debug, Clone)]
pub struct WorkerOptions {
    /// This dispatcher's lease holder name.
    pub holder: String,
    /// Time between passes that deliver queued items.
    pub poll: Duration,
    /// Check started turns every this many passes; 0 means every pass.
    pub check_started_every: u32,
}

impl WorkerOptions {
    /// Two-second passes; started turns are checked every five.
    #[must_use]
    pub const fn new(holder: String) -> Self {
        Self {
            holder,
            poll: Duration::from_secs(2),
            check_started_every: 5,
        }
    }
}

/// Run passes until `stop` resolves.
///
/// The first pass to reach the daemon does not wait out retry delays, though it delivers only
/// as many items as one pass takes: a dispatcher starts with its daemon, and the outage that
/// delayed them may be over.
pub async fn run(
    client: BcodeClient,
    options: WorkerOptions,
    stop: impl std::future::Future<Output = ()>,
) {
    run_with_candidates(vec![client], options, stop).await;
}

/// Run passes until `stop` resolves, through the first of `clients` the daemon accepts.
///
/// A dispatcher inside the daemon cannot see which identity its daemon gives its state
/// location, so it offers each candidate identity in turn and keeps the one accepted, trying
/// the others again whenever that one stops being accepted. Returns at once if `clients` is
/// empty.
pub async fn run_with_candidates(
    clients: Vec<BcodeClient>,
    options: WorkerOptions,
    stop: impl std::future::Future<Output = ()>,
) {
    let mut stop = std::pin::pin!(stop);
    let mut pass: u32 = 0;
    let mut fresh = true;
    let mut current = 0;
    loop {
        let check_started = pass.is_multiple_of(options.check_started_every.max(1));
        let Some(client) = clients.get(current) else {
            return;
        };
        tokio::select! {
            () = &mut stop => return,
            delivered = run_pass(client, &options.holder, fresh, check_started) => {
                // A worker running inside its daemon must not hold idle connections between
                // passes: the daemon counts each as an attached client, and attached clients
                // keep it from an idle-only stop.
                client.release_idle_connections();
                if delivered {
                    fresh = false;
                } else if !clients.is_empty() {
                    current = (current + 1) % clients.len();
                }
            }
        }
        pass = pass.wrapping_add(1);
        tokio::select! {
            () = &mut stop => return,
            () = tokio::time::sleep(options.poll) => {}
        }
    }
}

/// One pass; returns whether the daemon was reachable.
///
/// # Errors
/// None: failures are logged and retried next pass.
pub async fn run_pass(
    client: &BcodeClient,
    holder: &str,
    ignore_retry_delay: bool,
    check_started: bool,
) -> bool {
    if let Err(error) = client.ping().await {
        tracing::debug!(%error, "feedback: daemon not reachable; trying again next pass");
        return false;
    }
    if let Err(error) = deliver_due(client, holder, ignore_retry_delay).await {
        tracing::warn!(%error, "feedback: queued triage not delivered");
    }
    if check_started && let Err(error) = check_started_turns(client).await {
        tracing::warn!(%error, "feedback: started triage not checked");
    }
    report_pass(client, holder, ignore_retry_delay, check_started).await;
    true
}

/// The report work of one pass: settle interrupted and held reports, deliver a batch of
/// uncertain reports to the intake agent, reconcile ended batch turns, and post notices.
async fn report_pass(
    client: &BcodeClient,
    holder: &str,
    ignore_retry_delay: bool,
    check_started: bool,
) {
    if check_started && let Err(error) = crate::adjudication::settle_reports(client).await {
        tracing::warn!(%error, "feedback: reports not settled");
    }
    match crate::adjudication::deliver_reports(client, holder, ignore_retry_delay).await {
        Ok(Some(receipt)) => {
            tracing::info!(turn = %receipt.turn_id, "feedback: reports sent to the intake agent");
        }
        Ok(None) => {}
        Err(error) => tracing::warn!(%error, "feedback: reports not delivered"),
    }
    if check_started && let Err(error) = crate::adjudication::check_started_batches(client).await {
        tracing::warn!(%error, "feedback: report turns not checked");
    }
    if let Err(error) = crate::adjudication::post_notices(client).await {
        tracing::warn!(%error, "feedback: report notices not posted");
    }
}

async fn deliver_due(
    client: &BcodeClient,
    holder: &str,
    ignore_retry_delay: bool,
) -> Result<(), FeedbackClientError> {
    let leases: Vec<TriageLease> = call::<endpoints::LeaseDueTriageEndpoint>(
        client,
        &LeaseDueTriageRequest {
            holder: holder.to_owned(),
            lease_ms: u64::try_from(DELIVERY_LEASE.as_millis()).unwrap_or(u64::MAX),
            limit: DELIVERIES_PER_PASS,
            ignore_retry_delay,
        },
    )
    .await?;
    for lease in &leases {
        let delivery = deliver_leased(client, lease, None).await?;
        match (&delivery.intake, &delivery.failure) {
            (Some(intake), _) => tracing::info!(
                id = %lease.item.id,
                turn = %intake.turn_id,
                "feedback: triage started"
            ),
            (None, Some(failure)) => tracing::warn!(
                id = %lease.item.id,
                %failure,
                "feedback: triage delivery failed"
            ),
            (None, None) => {}
        }
    }
    Ok(())
}

async fn check_started_turns(client: &BcodeClient) -> Result<(), FeedbackClientError> {
    let started: Vec<StartedTriage> = call::<endpoints::StartedTriagesEndpoint>(
        client,
        &StartedTriageQuery {
            limit: CHECKS_PER_PASS,
        },
    )
    .await?;
    for started in started {
        let ending = match observed_ending(client, &started.session_id, &started.turn_id).await {
            ObservedTurn::Ended(ending, detail) => Some((ending, detail)),
            ObservedTurn::Running => release_held_turn(client, &started).await,
            ObservedTurn::Unavailable => None,
        };
        let Some((ending, detail)) = ending else {
            continue;
        };
        let _: bcode_feedback_models::FeedbackItem = call::<endpoints::TriageTurnEndedEndpoint>(
            client,
            &TriageTurnEndedRequest {
                id: started.id,
                generation: started.generation,
                turn_id: started.turn_id.clone(),
                ending,
                detail,
            },
        )
        .await?;
    }
    Ok(())
}

/// Non-owning observation of a started intake turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ObservedTurn {
    /// The turn reached a terminal outcome, or its session is missing or invalid.
    Ended(IntakeTurnEnding, String),
    /// History was read and shows no terminal outcome for the turn yet.
    Running,
    /// History could not be read right now (for example, another build's daemon owns the session).
    Unavailable,
}

/// Observe how `turn_id` in `session_id` ended without attaching the session or acquiring a
/// session lease.
///
/// Reading bounded session history non-owningly ensures dispatchers running in daemons of
/// different builds never steal ownership of the shared intake session while checking started
/// turns. A missing or malformed session counts as a failed turn.
pub(crate) async fn observed_ending(
    client: &BcodeClient,
    session_id: &str,
    turn_id: &str,
) -> ObservedTurn {
    let Ok(session_id) = session_id.parse::<SessionId>() else {
        return ObservedTurn::Ended(
            IntakeTurnEnding::Failed,
            format!("intake session {session_id} is not a session id"),
        );
    };
    let page = match client
        .session_history_page(
            session_id,
            SessionHistoryQuery {
                cursor: None,
                limit: MAX_SESSION_HISTORY_READ_EVENTS,
                direction: SessionHistoryDirection::Backward,
            },
        )
        .await
    {
        Ok(page) => page,
        Err(ClientError::Server { code, .. }) if code == "session_not_found" => {
            return ObservedTurn::Ended(
                IntakeTurnEnding::Failed,
                "the intake session no longer exists".to_owned(),
            );
        }
        Err(_) => return ObservedTurn::Unavailable,
    };
    if page.session_id != session_id {
        return ObservedTurn::Unavailable;
    }
    match page.events.iter().find_map(|event| match &event.kind {
        SessionEventKind::ModelTurnFinished {
            turn_id: finished,
            outcome,
            ..
        } if event.session_id == session_id && finished == turn_id => Some(ending(*outcome)),
        _ => None,
    }) {
        Some((ending, detail)) => ObservedTurn::Ended(ending, detail),
        None => ObservedTurn::Running,
    }
}

/// Cancel `started`'s turn when it heads the intake queue but cannot run because its
/// submitting client's context is gone, so the queue moves again; the item is then delivered
/// as a new turn. Returns how the turn ended, or `None` when it is not held.
async fn release_held_turn(
    client: &BcodeClient,
    started: &StartedTriage,
) -> Option<(IntakeTurnEnding, String)> {
    let session_id = started.session_id.parse::<SessionId>().ok()?;
    let status: SubmissionQueueStatus = client.queue_status(session_id).await.ok()?;
    let blocker = status.blocker?;
    if !matches!(
        blocker,
        SubmissionQueueBlocker::MissingContext | SubmissionQueueBlocker::IncompatibleContext
    ) {
        return None;
    }
    let held = status.oldest?;
    let ours = held
        .submission
        .admission
        .origin
        .as_ref()
        .is_some_and(|origin| origin.producer == FEEDBACK_INTAKE_APP_ID);
    if !ours
        || held.status != SubmissionStatus::Pending
        || held.submission.target.turn_id().0 != started.turn_id
    {
        return None;
    }
    let submission_id = held.submission.id.clone();
    let cancelled = client
        .cancel_pending_submission(
            session_id,
            submission_id.clone(),
            held.receipt.accepted_event_sequence,
            format!("feedback-redeliver:{}", submission_id.0),
        )
        .await;
    if let Err(error) = cancelled {
        tracing::warn!(%error, id = %started.id, "feedback: held intake turn not released");
        return None;
    }
    tracing::info!(id = %started.id, ?blocker, "feedback: released a held intake turn");
    Some((
        IntakeTurnEnding::Failed,
        format!("the queued intake turn could not run ({blocker:?}); delivering it again"),
    ))
}

/// How a terminal turn outcome counts for delivery.
#[must_use]
pub fn ending(outcome: ModelTurnOutcome) -> (IntakeTurnEnding, String) {
    let ending = match outcome {
        ModelTurnOutcome::Completed | ModelTurnOutcome::ToolRoundLimitReached => {
            IntakeTurnEnding::Untriaged
        }
        ModelTurnOutcome::Cancelled => IntakeTurnEnding::Cancelled,
        ModelTurnOutcome::Error
        | ModelTurnOutcome::IdleTimeout
        | ModelTurnOutcome::ProviderUnavailable => IntakeTurnEnding::Failed,
    };
    (ending, format!("{outcome:?}"))
}

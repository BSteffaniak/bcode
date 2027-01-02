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
//! that client is gone before the turn runs (its application closed, or the daemon restarted)
//! and the context cannot be restored, the session holds the turn, and runs later ones without
//! it, until the context is back or someone cancels the turn. The dispatcher cancels such a held
//! turn of an item or of a batch of reports, which it owns, and delivers the item or the reports
//! again as a new turn.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use bcode_client::{BcodeClient, ClientError};
use bcode_feedback_models::FEEDBACK_INTAKE_APP_ID;
use bcode_feedback_models::contract::client as endpoints;
use bcode_feedback_models::{
    AdjudicationDelivery, AdjudicationDeliveryRequest, AdjudicationTurnEndedRequest, FeedbackItem,
    FeedbackStatus, GetFeedbackRequest, IntakeTurnEnding, IntakeWork, LeaseDueTriageRequest,
    MAX_DISPATCH_BATCH, StartedAdjudication, StartedTriage, StartedTriageQuery,
    TriageDispatchState, TriageLease, TriageTurnEndedRequest, bounded_note,
};
use bcode_session_models::{
    MAX_SESSION_HISTORY_READ_EVENTS, ModelTurnOutcome, SessionEvent, SessionEventKind,
    SessionHistoryDirection, SessionHistoryQuery, SessionId, SubmissionQueueBlocker,
    SubmissionRecord, SubmissionStatus,
};

use crate::dispatch::{DELIVERY_LEASE, deliver_leased};
use crate::{FeedbackClientError, call};

/// Queued items delivered per pass.
const DELIVERIES_PER_PASS: usize = 8;
/// Batches of reports checked per pass.
const BATCH_CHECKS_PER_PASS: usize = 8;
/// Held turns released per session and pass.
const RELEASES_PER_PASS: usize = 32;
/// Start of the operation id under which this dispatcher cancels a held turn; the submission's
/// id follows.
const RELEASE_OPERATION: &str = "feedback-redeliver:";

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
    let mut owner_access = true;
    match crate::flush_outbox(client).await {
        Ok(result) => {
            if result.sent > 0 {
                tracing::info!(
                    sent = result.sent,
                    pending = result.pending,
                    quarantined = result.quarantined,
                    "feedback: flushed queued offline reports"
                );
            }
            if result.failed > 0 || result.quarantined > 0 {
                tracing::warn!(
                    failed = result.failed,
                    quarantined = result.quarantined,
                    pending = result.pending,
                    last_error = result.last_error.as_deref().unwrap_or(""),
                    "feedback: offline outbox has failed or quarantined reports"
                );
            }
            owner_access = result.owner_access;
        }
        Err(error) => tracing::debug!(%error, "feedback: outbox flush skipped"),
    }
    if !owner_access {
        return true;
    }
    if let Err(error) = deliver_due(client, holder, ignore_retry_delay).await {
        log_worker_error(&error, "feedback: queued triage not delivered");
    }
    if check_started && let Err(error) = check_started_turns(client).await {
        log_worker_error(&error, "feedback: started intake turns not checked");
    }
    report_pass(client, holder, ignore_retry_delay, check_started).await;
    true
}

fn log_worker_error(error: &FeedbackClientError, context: &str) {
    if matches!(error, FeedbackClientError::Service { code, .. } if code == "forbidden") {
        tracing::debug!(%error, "{context}");
    } else {
        tracing::warn!(%error, "{context}");
    }
}

/// The report work of one pass: settle interrupted and held reports, deliver a batch of
/// uncertain reports to the intake agent, and post notices.
async fn report_pass(
    client: &BcodeClient,
    holder: &str,
    ignore_retry_delay: bool,
    check_started: bool,
) {
    if check_started && let Err(error) = crate::adjudication::settle_reports(client).await {
        log_worker_error(&error, "feedback: reports not settled");
    }
    match crate::adjudication::deliver_reports(client, holder, ignore_retry_delay).await {
        Ok(Some(receipt)) => {
            tracing::info!(turn = %receipt.turn_id, "feedback: reports sent to the intake agent");
        }
        Ok(None) => {}
        Err(error) => log_worker_error(&error, "feedback: reports not delivered"),
    }
    if let Err(error) = crate::adjudication::post_notices(client).await {
        log_worker_error(&error, "feedback: report notices not posted");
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

/// Work whose intake turn was admitted and has not been reconciled.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Started {
    Item(StartedTriage),
    Batch(StartedAdjudication),
}

impl Started {
    fn session_id(&self) -> &str {
        match self {
            Self::Item(item) => &item.session_id,
            Self::Batch(batch) => &batch.session_id,
        }
    }

    fn turn_id(&self) -> &str {
        match self {
            Self::Item(item) => &item.turn_id,
            Self::Batch(batch) => &batch.turn_id,
        }
    }

    /// Record that its turn ended.
    async fn ended(
        &self,
        client: &BcodeClient,
        ending: IntakeTurnEnding,
        detail: &str,
        tokens: Option<u64>,
    ) -> Result<(), FeedbackClientError> {
        let detail = bounded_note(detail);
        match self {
            Self::Item(item) => {
                let _: bcode_feedback_models::FeedbackItem =
                    call::<endpoints::TriageTurnEndedEndpoint>(
                        client,
                        &TriageTurnEndedRequest {
                            id: item.id,
                            generation: item.generation,
                            turn_id: item.turn_id.clone(),
                            ending,
                            detail,
                            session_authority: item.session_authority.clone(),
                        },
                    )
                    .await?;
                Ok(())
            }
            Self::Batch(batch) => {
                call::<endpoints::AdjudicationTurnEndedEndpoint>(
                    client,
                    &AdjudicationTurnEndedRequest {
                        key: batch.key.clone(),
                        turn_id: batch.turn_id.clone(),
                        ending,
                        tokens,
                        detail: Some(detail),
                        session_authority: batch.session_authority.clone(),
                    },
                )
                .await
            }
        }
    }
}

/// Reconcile the started turns of items and of batches of reports that have ended, and release
/// those the intake session holds. One that cannot be reconciled does not stop the others.
async fn check_started_turns(client: &BcodeClient) -> Result<(), FeedbackClientError> {
    let items: Vec<StartedTriage> = call::<endpoints::StartedTriagesEndpoint>(
        client,
        &StartedTriageQuery {
            limit: MAX_DISPATCH_BATCH,
            session_authority: None,
        },
    )
    .await?;
    let batches: Vec<StartedAdjudication> = call::<endpoints::StartedAdjudicationsEndpoint>(
        client,
        &StartedTriageQuery {
            limit: BATCH_CHECKS_PER_PASS,
            session_authority: None,
        },
    )
    .await?;
    let started = items
        .into_iter()
        .map(Started::Item)
        .chain(batches.into_iter().map(Started::Batch));
    let mut histories: BTreeMap<String, IntakeHistory> = BTreeMap::new();
    let mut waiting: BTreeSet<SessionId> = BTreeSet::new();
    let mut failure = None;
    for work in started {
        if !histories.contains_key(work.session_id()) {
            let history = IntakeHistory::read(client, work.session_id()).await;
            histories.insert(work.session_id().to_owned(), history);
        }
        let history = &histories[work.session_id()];
        match history.turn(work.turn_id()) {
            ObservedTurn::Ended(ending, detail) => {
                let tokens = crate::adjudication::turn_tokens(history.events(), work.turn_id());
                if let Err(error) = work.ended(client, ending, &detail, tokens).await {
                    failure.get_or_insert(error);
                }
            }
            ObservedTurn::Running => {
                if let Ok(session) = work.session_id().parse() {
                    waiting.insert(session);
                }
            }
            ObservedTurn::Unavailable => {}
        }
    }
    for session in waiting {
        if let Err(error) = release_held_turns(client, session).await {
            failure.get_or_insert(error);
        }
    }
    failure.map_or(Ok(()), Err)
}

/// Non-owning observation of a started intake turn.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ObservedTurn {
    /// The turn reached a terminal outcome or was cancelled before it ran, or its session is
    /// missing or invalid.
    Ended(IntakeTurnEnding, String),
    /// History was read and shows no terminal outcome for the turn yet.
    Running,
    /// History could not be read right now (for example, another build's daemon owns the session).
    Unavailable,
}

/// The newest events of an intake session, read without attaching the session or acquiring a
/// session lease.
///
/// Reading bounded session history non-owningly ensures dispatchers running in daemons of
/// different builds never steal ownership of the shared intake session while checking started
/// turns.
#[derive(Debug)]
enum IntakeHistory {
    Read(Vec<SessionEvent>),
    /// The session is missing or malformed; its turns count as failed.
    Gone(String),
    Unavailable,
}

impl IntakeHistory {
    async fn read(client: &BcodeClient, session_id: &str) -> Self {
        let Ok(session_id) = session_id.parse::<SessionId>() else {
            return Self::Gone(format!("intake session {session_id} is not a session id"));
        };
        match client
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
            Ok(page) if page.session_id == session_id => Self::Read(page.events),
            Err(ClientError::Server { code, .. }) if code == "session_not_found" => {
                Self::Gone("the intake session no longer exists".to_owned())
            }
            Ok(_) | Err(_) => Self::Unavailable,
        }
    }

    fn events(&self) -> &[SessionEvent] {
        match self {
            Self::Read(events) => events,
            Self::Gone(_) | Self::Unavailable => &[],
        }
    }

    /// How `turn_id` ended, if it did.
    fn turn(&self, turn_id: &str) -> ObservedTurn {
        let events = match self {
            Self::Read(events) => events,
            Self::Gone(reason) => {
                return ObservedTurn::Ended(IntakeTurnEnding::Failed, reason.clone());
            }
            Self::Unavailable => return ObservedTurn::Unavailable,
        };
        let finished = events.iter().find_map(|event| match &event.kind {
            SessionEventKind::ModelTurnFinished {
                turn_id: finished,
                outcome,
                message,
            } if finished == turn_id => {
                let (ending, outcome) = ending(*outcome);
                Some(ObservedTurn::Ended(
                    ending,
                    match message {
                        Some(message) => format!("{outcome}: {message}"),
                        None => outcome,
                    },
                ))
            }
            _ => None,
        });
        finished
            .or_else(|| cancelled_before_start(events, turn_id))
            .unwrap_or(ObservedTurn::Running)
    }
}

/// How `turn_id` ended when its input was cancelled before it ran, which leaves no turn
/// outcome: by a dispatcher that could not record so, or by a person.
fn cancelled_before_start(events: &[SessionEvent], turn_id: &str) -> Option<ObservedTurn> {
    let accepted = events.iter().find_map(|event| match &event.kind {
        SessionEventKind::SubmissionAccepted { submission }
            if submission.target.turn_id().0 == turn_id =>
        {
            Some(&submission.id)
        }
        _ => None,
    })?;
    events.iter().find_map(|event| match &event.kind {
        SessionEventKind::SubmissionPendingCancelled {
            submission_id,
            operation_id,
            ..
        } if submission_id == accepted => Some(if operation_id.starts_with(RELEASE_OPERATION) {
            ObservedTurn::Ended(IntakeTurnEnding::NotStarted, HELD_TURN.to_owned())
        } else {
            ObservedTurn::Ended(
                IntakeTurnEnding::Cancelled,
                "cancelled before it started".to_owned(),
            )
        }),
        SessionEventKind::SubmissionCancelled { submission_id } if submission_id == accepted => {
            Some(ObservedTurn::Ended(
                IntakeTurnEnding::Cancelled,
                "cancelled before it started".to_owned(),
            ))
        }
        _ => None,
    })
}

/// Why a released turn never ran.
const HELD_TURN: &str =
    "the queued intake turn could not run because the context it was submitted with is gone";

/// Cancel this dispatcher's turns at the head of `session_id`'s queue that cannot run because
/// their submitting client's context is gone. Work that waits for such a turn is recorded as
/// never started and then delivered as a new turn.
///
/// A held turn that nothing waits for any more is cancelled too, such as one of an item that a
/// person triaged or that a newer request replaced: it would hide the held turns behind it.
async fn release_held_turns(
    client: &BcodeClient,
    session_id: SessionId,
) -> Result<(), FeedbackClientError> {
    for _ in 0..RELEASES_PER_PASS {
        let Some(held) = held_intake_turn(client, session_id).await else {
            return Ok(());
        };
        let turn_id = &held.submission.target.turn_id().0;
        let work = match awaited(client, session_id, &held).await? {
            Awaited::Unrecorded => return Ok(()),
            Awaited::Started(work) => Some(work),
            Awaited::Nothing => None,
        };
        let submission_id = held.submission.id.clone();
        let operation = format!("{RELEASE_OPERATION}{}", submission_id.0);
        if let Err(error) = client
            .cancel_pending_submission(
                session_id,
                submission_id,
                held.receipt.accepted_event_sequence,
                operation,
            )
            .await
        {
            tracing::warn!(%error, turn = %turn_id, "feedback: held intake turn not released");
            return Ok(());
        }
        tracing::info!(turn = %turn_id, "feedback: released a held intake turn");
        if let Some(work) = work {
            work.ended(client, IntakeTurnEnding::NotStarted, HELD_TURN, None)
                .await?;
        }
    }
    Ok(())
}

/// The head of the session's queue, when it is a feedback turn that is held for want of its
/// context.
async fn held_intake_turn(client: &BcodeClient, session_id: SessionId) -> Option<SubmissionRecord> {
    let status = client.queue_status(session_id).await.ok()?;
    let held = status.oldest?;
    let ours = held
        .submission
        .admission
        .origin
        .as_ref()
        .is_some_and(|origin| origin.producer == FEEDBACK_INTAKE_APP_ID);
    (ours
        && held.status == SubmissionStatus::Pending
        && matches!(
            status.blocker,
            Some(
                SubmissionQueueBlocker::MissingContext
                    | SubmissionQueueBlocker::IncompatibleContext
            )
        ))
    .then_some(held)
}

/// What waits for a held turn.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Awaited {
    /// Work whose request records this turn.
    Started(Started),
    /// Work that is still queued for this very turn, or the turn does not tell its work. The
    /// next delivery of queued work finds the turn and records it, so it must stay.
    Unrecorded,
    /// Nothing: its item or its reports were decided, or wait for a newer generation.
    Nothing,
}

/// What waits for `held`, by the work and generation in its idempotency key.
async fn awaited(
    client: &BcodeClient,
    session_id: SessionId,
    held: &SubmissionRecord,
) -> Result<Awaited, FeedbackClientError> {
    let session_id = session_id.to_string();
    let turn_id = held.submission.target.turn_id().0.clone();
    let key = held.submission.admission.idempotency_key.as_deref();
    match key.and_then(IntakeWork::from_idempotency_key) {
        None => Ok(Awaited::Unrecorded),
        Some(IntakeWork::Item { id, generation }) => {
            let item = crate::get(client, &GetFeedbackRequest { id }).await?;
            Ok(awaited_by_item(
                &item,
                StartedTriage {
                    id,
                    generation,
                    session_id,
                    turn_id,
                    session_authority: None,
                },
            ))
        }
        Some(IntakeWork::Batch { key, generation }) => {
            let delivery: Option<AdjudicationDelivery> =
                call::<endpoints::AdjudicationDeliveryEndpoint>(
                    client,
                    &AdjudicationDeliveryRequest {
                        key: key.clone(),
                        generation,
                    },
                )
                .await?;
            Ok(awaited_by_batch(
                delivery,
                StartedAdjudication {
                    key,
                    session_id,
                    turn_id,
                    session_authority: None,
                },
            ))
        }
    }
}

/// Whether `item` waits for the held turn `held`.
fn awaited_by_item(item: &FeedbackItem, held: StartedTriage) -> Awaited {
    let Some(dispatch) = &item.triage_dispatch else {
        return Awaited::Unrecorded;
    };
    if dispatch.generation > held.generation {
        return Awaited::Nothing;
    }
    match dispatch.state {
        // A merged item is not delivered, so nothing would ever record its turn.
        TriageDispatchState::Queued if item.status != FeedbackStatus::Merged => Awaited::Unrecorded,
        TriageDispatchState::Started if dispatch.turn_id.as_ref() == Some(&held.turn_id) => {
            Awaited::Started(Started::Item(held))
        }
        _ => Awaited::Nothing,
    }
}

/// Whether the reports with `delivery` wait for the held turn `held`.
fn awaited_by_batch(delivery: Option<AdjudicationDelivery>, held: StartedAdjudication) -> Awaited {
    match delivery {
        Some(AdjudicationDelivery { turn_id: None }) => Awaited::Unrecorded,
        Some(AdjudicationDelivery {
            turn_id: Some(turn),
        }) if turn == held.turn_id => Awaited::Started(Started::Batch(held)),
        _ => Awaited::Nothing,
    }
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

#[cfg(test)]
mod tests {
    use bcode_session_models::{
        CURRENT_SESSION_EVENT_SCHEMA_VERSION, ClientId, PromptSubmission, SubmissionId,
        SubmissionPlacement, SubmissionTarget, TurnAdmissionMetadata, TurnId,
    };

    use super::*;

    fn history(kinds: Vec<SessionEventKind>) -> IntakeHistory {
        let session_id = SessionId::new();
        IntakeHistory::Read(
            (1..)
                .zip(kinds)
                .map(|(sequence, kind)| SessionEvent {
                    schema_version: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
                    sequence,
                    timestamp_ms: sequence,
                    session_id,
                    provenance: None,
                    kind,
                })
                .collect(),
        )
    }

    fn accepted(turn: &str) -> SessionEventKind {
        SessionEventKind::SubmissionAccepted {
            submission: PromptSubmission {
                id: SubmissionId(format!("submission-{turn}")),
                client_id: ClientId::new(),
                text: "decide".into(),
                admission: TurnAdmissionMetadata::default(),
                requested_placement: SubmissionPlacement::FollowUp,
                target: SubmissionTarget::OwnTurn {
                    turn_id: TurnId(turn.into()),
                },
                execution_descriptor: None,
                redirected_from: None,
                steering_refusal: None,
                work: None,
            },
        }
    }

    fn cancelled(turn: &str, operation_id: &str) -> SessionEventKind {
        SessionEventKind::SubmissionPendingCancelled {
            submission_id: SubmissionId(format!("submission-{turn}")),
            expected_accepted_sequence: 1,
            operation_id: operation_id.into(),
        }
    }

    #[test]
    fn a_failed_turn_keeps_the_reason_its_session_recorded() {
        let history = history(vec![
            accepted("t-1"),
            SessionEventKind::ModelTurnFinished {
                turn_id: "t-1".into(),
                outcome: ModelTurnOutcome::Error,
                message: Some("the provider refused the request".into()),
            },
        ]);
        assert_eq!(
            history.turn("t-1"),
            ObservedTurn::Ended(
                IntakeTurnEnding::Failed,
                "Error: the provider refused the request".into()
            )
        );
        assert_eq!(history.turn("t-2"), ObservedTurn::Running);
    }

    /// The release may be the last thing a dispatcher did: the next one still learns of it.
    #[test]
    fn a_turn_cancelled_before_it_ran_has_ended() {
        let history = history(vec![
            accepted("released"),
            accepted("stopped"),
            accepted("waiting"),
            cancelled("released", "feedback-redeliver:submission-released"),
            cancelled("stopped", "by-a-person"),
        ]);
        assert!(matches!(
            history.turn("released"),
            ObservedTurn::Ended(IntakeTurnEnding::NotStarted, _)
        ));
        assert!(matches!(
            history.turn("stopped"),
            ObservedTurn::Ended(IntakeTurnEnding::Cancelled, _)
        ));
        assert_eq!(history.turn("waiting"), ObservedTurn::Running);
    }

    fn held_item(generation: u32) -> StartedTriage {
        StartedTriage {
            id: bcode_feedback_models::FeedbackId(1),
            generation,
            session_id: "s".into(),
            turn_id: "held".into(),
            session_authority: None,
        }
    }

    #[test]
    fn a_held_turn_is_kept_only_while_its_own_generation_waits() {
        use TriageDispatchState::{Blocked, Completed, Queued, Skipped, Started as Admitted};

        let mut item = crate::tests::item(Vec::new());
        let mut decide = |state, generation, turn: Option<&str>, status| {
            item.status = status;
            item.triage_dispatch = Some(bcode_feedback_models::TriageDispatch {
                state,
                generation,
                attempts: 0,
                requested_at_ms: 1,
                updated_at_ms: 1,
                next_attempt_at_ms: None,
                last_error: None,
                blocked_reason: None,
                session_id: None,
                turn_id: turn.map(str::to_owned),
            });
            awaited_by_item(&item, held_item(2))
        };
        let open = FeedbackStatus::Open;
        assert_eq!(decide(Queued, 2, None, open), Awaited::Unrecorded);
        assert_eq!(
            decide(Admitted, 2, Some("held"), open),
            Awaited::Started(Started::Item(held_item(2)))
        );
        // A newer request: queued, or already admitted behind the held turn.
        assert_eq!(decide(Queued, 3, Some("held"), open), Awaited::Nothing);
        assert_eq!(decide(Admitted, 3, Some("newer"), open), Awaited::Nothing);
        for state in [Blocked, Skipped, Completed] {
            assert_eq!(decide(state, 2, Some("held"), open), Awaited::Nothing);
        }
        assert_eq!(
            decide(Queued, 2, None, FeedbackStatus::Merged),
            Awaited::Nothing
        );
    }

    #[test]
    fn a_held_batch_is_kept_only_while_reports_wait_for_it() {
        let held = StartedAdjudication {
            key: "r-17".into(),
            session_id: "s".into(),
            turn_id: "held".into(),
            session_authority: None,
        };
        let decide = |delivery: Option<Option<&str>>| {
            awaited_by_batch(
                delivery.map(|turn| AdjudicationDelivery {
                    turn_id: turn.map(str::to_owned),
                }),
                held.clone(),
            )
        };
        assert_eq!(decide(None), Awaited::Nothing);
        assert_eq!(decide(Some(None)), Awaited::Unrecorded);
        assert_eq!(decide(Some(Some("newer"))), Awaited::Nothing);
        assert_eq!(
            decide(Some(Some("held"))),
            Awaited::Started(Started::Batch(held.clone()))
        );
    }
}

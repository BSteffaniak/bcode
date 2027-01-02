//! Durable triage requests: which items go to the intake agent and how far delivery got.
//!
//! A request is written in the same transaction as its item, so a recorded item never loses
//! the person's decision to triage it. Dispatchers (a submitting client, or the daemon's
//! background dispatcher) take a short lease on a queued request before delivering it, so
//! concurrent dispatchers deliver each generation at most once at a time; the intake session
//! deduplicates repeated deliveries of one generation by idempotency key.

use bcode_feedback_models::{
    Actor, FeedbackChange, FeedbackId, FeedbackItem, FeedbackStatus, IntakeTurnEnding,
    LeaseDueTriageRequest, LeaseTriageRequest, MAX_FAILED_TRIAGE_TURNS, MAX_TRIAGE_GENERATIONS,
    RecordForTriageRequest, StartedTriage, StartedTriageQuery, TriageDispatch, TriageDispatchState,
    TriageFailedRequest, TriageIntent, TriageLease, TriageStartedRequest, TriageState,
    TriageTurnEndedRequest, bounded_note,
};
use switchy_database::query::{
    FilterableQuery as _, Or, SortDirection, where_eq, where_lte, where_or,
};
use switchy_database::{Database, DatabaseValue, Row, TransactionMode};

use crate::database::block_on;
use crate::{FeedbackStore, FeedbackStoreError, int, optional_text, text, unsigned};

/// Table of triage requests, one row per item that has one.
pub const TABLE: &str = "feedback_triage_requests";
/// First retry delay after a failed delivery.
const FIRST_RETRY_DELAY_MS: u64 = 5_000;
/// Longest retry delay.
const MAX_RETRY_DELAY_MS: u64 = 10 * 60 * 1000;
/// Queued rows a due-lease scan reads.
const DUE_SCAN: usize = 256;

/// Delay before the next attempt after `attempts` consecutive failures: 5 s doubling, at most
/// 10 minutes.
#[must_use]
pub fn retry_delay_ms(attempts: u32) -> u64 {
    let doublings = attempts.saturating_sub(1).min(16);
    FIRST_RETRY_DELAY_MS
        .saturating_mul(1 << doublings)
        .min(MAX_RETRY_DELAY_MS)
}

/// Rows whose retry delay has passed, or that have none.
pub(crate) fn due(now_ms: u64) -> Result<Or, FeedbackStoreError> {
    Ok(where_or(vec![
        Box::new(where_eq("next_attempt_at_ms", DatabaseValue::Null)),
        Box::new(where_lte("next_attempt_at_ms", int(now_ms)?)),
    ]))
}

/// One stored request, with the columns models do not expose.
#[derive(Debug, Clone)]
struct Request {
    item_id: u64,
    dispatch: TriageDispatch,
    session_authority: Option<String>,
    lease_holder: Option<String>,
    lease_until_ms: Option<u64>,
    instructions: Option<String>,
    /// The generation that started the current triage round.
    round_start: u32,
    /// Generations of the round whose turn never started, which count toward no limit.
    uncounted: u32,
}

impl Request {
    fn leased_by_other(&self, holder: &str, now_ms: u64) -> bool {
        self.lease_holder
            .as_deref()
            .is_some_and(|current| current != holder)
            && self.lease_until_ms.is_some_and(|until| until > now_ms)
    }
}

impl FeedbackStore {
    /// Record a new item and its triage decision in one transaction.
    ///
    /// # Errors
    /// [`FeedbackStoreError::Invalid`] for an out-of-bounds request, or a database error.
    pub fn record_for_triage(
        &self,
        request: &RecordForTriageRequest,
        now_ms: u64,
    ) -> Result<FeedbackItem, FeedbackStoreError> {
        request.validate()?;
        let id = block_on(async {
            let tx = self
                .database
                .begin_transaction_with_mode(TransactionMode::Immediate)
                .await?;
            let id = crate::insert_item(&*tx, &request.item, now_ms).await?;
            let (state, instructions) = match &request.triage {
                TriageIntent::Requested { instructions } => {
                    (TriageDispatchState::Queued, instructions.as_deref())
                }
                TriageIntent::Skipped => (TriageDispatchState::Skipped, None),
            };
            tx.insert(TABLE)
                .value("item_id", int(id.0)?)
                .value("state", state_name(state))
                .value("generation", 1)
                .value("attempts", 0)
                .value("requested_at_ms", int(now_ms)?)
                .value("updated_at_ms", int(now_ms)?)
                .value(
                    "next_attempt_at_ms",
                    if state == TriageDispatchState::Queued {
                        int(now_ms)?
                    } else {
                        DatabaseValue::Null
                    },
                )
                .value("instructions", optional(instructions))
                .execute(&*tx)
                .await?;
            tx.commit().await?;
            Ok::<_, FeedbackStoreError>(id)
        })?;
        self.get(id)
    }

    /// Queue an item for triage: for the first time, again after it was blocked or skipped, or
    /// again after it was triaged, when it is triaged anew with its history.
    ///
    /// The request is queued for immediate delivery and any lease on it is dropped. One whose
    /// turn was admitted, or that was blocked or completed, gets a new generation so a new turn
    /// is delivered.
    ///
    /// # Errors
    /// [`FeedbackStoreError::Forbidden`] for an item merged into another,
    /// [`FeedbackStoreError::NotFound`] for an unknown id, or a database error.
    pub fn request_triage(
        &self,
        id: FeedbackId,
        now_ms: u64,
    ) -> Result<FeedbackItem, FeedbackStoreError> {
        let item = self.get(id)?;
        if item.status == FeedbackStatus::Merged {
            return Err(FeedbackStoreError::Forbidden(
                "this item was merged into another; triage that one, or undo the merge",
            ));
        }
        block_on(async {
            let tx = self
                .database
                .begin_transaction_with_mode(TransactionMode::Immediate)
                .await?;
            if item.triage_state == TriageState::Triaged {
                crate::log(
                    &*tx,
                    id,
                    Actor::User,
                    &FeedbackChange::RetriageRequested {
                        reason: "asked to triage again".into(),
                    },
                    now_ms,
                )
                .await?;
            }
            queue(&*tx, id, now_ms).await?;
            tx.commit().await?;
            Ok::<(), FeedbackStoreError>(())
        })?;
        self.get(id)
    }

    /// Lease one queued item for delivery, whether or not its retry delay has passed.
    ///
    /// Returns `None` when the item is not queued, is triaged, is merged into another, or
    /// another holder's lease is still running.
    ///
    /// # Errors
    /// [`FeedbackStoreError::Invalid`], [`FeedbackStoreError::NotFound`], or a database error.
    pub fn lease_triage(
        &self,
        request: &LeaseTriageRequest,
        now_ms: u64,
    ) -> Result<Option<TriageLease>, FeedbackStoreError> {
        request.validate()?;
        let item = self.get(request.id)?;
        if item.triage_state == TriageState::Triaged || item.status == FeedbackStatus::Merged {
            return Ok(None);
        }
        let leased = block_on(async {
            let tx = self
                .database
                .begin_transaction_with_mode(TransactionMode::Immediate)
                .await?;
            let leased = match read(&*tx, request.id).await? {
                Some(stored)
                    if stored.dispatch.state == TriageDispatchState::Queued
                        && !stored.leased_by_other(&request.holder, now_ms) =>
                {
                    take_lease(&*tx, &stored, &request.holder, request.lease_ms, now_ms).await?;
                    Some(stored)
                }
                _ => None,
            };
            tx.commit().await?;
            Ok::<_, FeedbackStoreError>(leased)
        })?;
        leased
            .map(|stored| self.lease_of(stored, &request.holder))
            .transpose()
    }

    /// Lease queued, untriaged items whose retry delay has passed, oldest first. The request can
    /// ask to ignore the delay.
    ///
    /// An item merged into another is passed over; its request waits, and is delivered if the
    /// merge is undone.
    ///
    /// # Errors
    /// [`FeedbackStoreError::Invalid`] for a bad holder, lease or limit, or a database error.
    pub fn lease_due_triage(
        &self,
        request: &LeaseDueTriageRequest,
        now_ms: u64,
    ) -> Result<Vec<TriageLease>, FeedbackStoreError> {
        request.validate()?;
        let taken = block_on(async {
            let tx = self
                .database
                .begin_transaction_with_mode(TransactionMode::Immediate)
                .await?;
            // What cannot be delivered now is left out here, so it never fills the scan.
            let mut select = tx
                .select(TABLE)
                .where_eq("state", state_name(TriageDispatchState::Queued))
                .where_not_in(
                    "item_id",
                    switchy_database::query::select("feedback_items")
                        .columns(&["id"])
                        .where_eq("status", FeedbackStatus::Merged.as_str()),
                )
                .sort("item_id", SortDirection::Asc)
                .limit(DUE_SCAN);
            if !request.ignore_retry_delay {
                select = select.filter(Box::new(due(now_ms)?));
            }
            let rows = select.execute(&*tx).await?;
            let mut leased = Vec::new();
            for row in &rows {
                if leased.len() == request.limit {
                    break;
                }
                let stored = from_row(row)?;
                if !stored.leased_by_other(&request.holder, now_ms) {
                    take_lease(&*tx, &stored, &request.holder, request.lease_ms, now_ms).await?;
                    leased.push(stored);
                }
            }
            tx.commit().await?;
            Ok::<_, FeedbackStoreError>(leased)
        })?;
        let mut leases = Vec::with_capacity(taken.len());
        for stored in taken {
            let lease = self.lease_of(stored, &request.holder)?;
            if lease.item.triage_state == TriageState::Pending {
                leases.push(lease);
            }
        }
        Ok(leases)
    }

    /// Record that a leased generation's intake turn was admitted.
    ///
    /// Repeating it for the same generation is a no-op, as is recording it for an item that
    /// was triaged meanwhile.
    ///
    /// # Errors
    /// * [`FeedbackStoreError::Conflict`] when the generation changed, delivery was blocked or
    ///   skipped, another holder's lease is running, or there is no triage request (as for an
    ///   unknown item).
    /// * [`FeedbackStoreError::Invalid`], or a database error.
    pub fn triage_started(
        &self,
        request: &TriageStartedRequest,
        now_ms: u64,
    ) -> Result<FeedbackItem, FeedbackStoreError> {
        request.validate()?;
        self.transition(
            request.id,
            |stored| {
                if stored.dispatch.generation != request.generation {
                    return Err(FeedbackStoreError::Conflict(request.id));
                }
                match stored.dispatch.state {
                    TriageDispatchState::Completed => Ok(None),
                    TriageDispatchState::Started => {
                        if stored.session_authority == request.session_authority
                            && stored.dispatch.session_id.as_deref()
                                == Some(request.session_id.as_str())
                            && stored.dispatch.turn_id.as_deref() == Some(request.turn_id.as_str())
                        {
                            Ok(None)
                        } else {
                            Err(FeedbackStoreError::Conflict(request.id))
                        }
                    }
                    TriageDispatchState::Queued
                        if !stored.leased_by_other(&request.holder, now_ms) =>
                    {
                        Ok(Some(Change {
                            state: TriageDispatchState::Started,
                            generation: stored.dispatch.generation,
                            attempts: 0,
                            next_attempt_at_ms: None,
                            last_error: None,
                            blocked_reason: None,
                            uncounted: stored.uncounted,
                            session: Some((
                                request.session_id.clone(),
                                request.turn_id.clone(),
                                request.session_authority.clone(),
                            )),
                            clear_authority: false,
                        }))
                    }
                    _ => Err(FeedbackStoreError::Conflict(request.id)),
                }
            },
            now_ms,
        )
    }

    /// Record that a leased generation could not be delivered: retry it after a delay, or
    /// block delivery.
    ///
    /// # Errors
    /// * [`FeedbackStoreError::Conflict`] when the generation changed, the request is no longer
    ///   queued, another holder's lease is running, or there is no triage request (as for an
    ///   unknown item).
    /// * [`FeedbackStoreError::Invalid`], or a database error.
    pub fn triage_failed(
        &self,
        request: &TriageFailedRequest,
        now_ms: u64,
    ) -> Result<FeedbackItem, FeedbackStoreError> {
        request.validate()?;
        self.transition(
            request.id,
            |stored| {
                if stored.dispatch.generation != request.generation
                    || stored.dispatch.state != TriageDispatchState::Queued
                    || stored.leased_by_other(&request.holder, now_ms)
                {
                    return Err(FeedbackStoreError::Conflict(request.id));
                }
                let attempts = stored.dispatch.attempts.saturating_add(1);
                Ok(Some(if request.retry {
                    Change {
                        state: TriageDispatchState::Queued,
                        generation: stored.dispatch.generation,
                        attempts,
                        next_attempt_at_ms: Some(now_ms.saturating_add(retry_delay_ms(attempts))),
                        last_error: Some(request.reason.clone()),
                        blocked_reason: None,
                        uncounted: stored.uncounted,
                        session: None,
                        clear_authority: false,
                    }
                } else {
                    Change {
                        state: TriageDispatchState::Blocked,
                        generation: stored.dispatch.generation,
                        attempts,
                        next_attempt_at_ms: None,
                        last_error: Some(request.reason.clone()),
                        blocked_reason: Some(request.reason.clone()),
                        uncounted: stored.uncounted,
                        session: None,
                        clear_authority: false,
                    }
                }))
            },
            now_ms,
        )
    }

    /// Untriaged items whose intake turn was admitted for `query.session_authority`, oldest first.
    ///
    /// Filtering runs in SQL before the batch limit so foreign session stores' started turns never
    /// crowd out this store's bounded reads. Legacy/unknown (`NULL`) authority rows never match an
    /// authority-scoped query (fail closed).
    ///
    /// # Errors
    /// [`FeedbackStoreError::Invalid`] for a bad limit or authority, or a database error.
    pub fn started_triages(
        &self,
        query: &StartedTriageQuery,
    ) -> Result<Vec<StartedTriage>, FeedbackStoreError> {
        self.started_triages_scoped(query, false)
    }

    /// Local-only variant of [`Self::started_triages`] that also recovers pre-upgrade local rows
    /// with `session_authority IS NULL` in a single-owner local store. Never used on remote HTTP.
    ///
    /// # Errors
    /// [`FeedbackStoreError::Invalid`] for a bad limit or authority, or a database error.
    pub fn started_triages_local(
        &self,
        query: &StartedTriageQuery,
    ) -> Result<Vec<StartedTriage>, FeedbackStoreError> {
        self.started_triages_scoped(query, true)
    }

    fn started_triages_scoped(
        &self,
        query: &StartedTriageQuery,
        include_legacy_null: bool,
    ) -> Result<Vec<StartedTriage>, FeedbackStoreError> {
        query.validate()?;
        block_on(async {
            let mut select = self
                .database
                .select(TABLE)
                .where_eq("state", state_name(TriageDispatchState::Started));
            select = match query.session_authority.as_deref() {
                Some(authority) if include_legacy_null => select.filter(Box::new(where_or(vec![
                    Box::new(where_eq("session_authority", authority)),
                    Box::new(where_eq("session_authority", DatabaseValue::Null)),
                ]))),
                Some(authority) => select.where_eq("session_authority", authority),
                None => select.where_eq("session_authority", DatabaseValue::Null),
            };
            let rows = select
                .sort("item_id", SortDirection::Asc)
                .limit(query.limit)
                .execute(&*self.database)
                .await?;
            rows.iter()
                .map(|row| {
                    let stored = from_row(row)?;
                    match (stored.dispatch.session_id, stored.dispatch.turn_id) {
                        (Some(session_id), Some(turn_id)) => Ok(Some(StartedTriage {
                            id: FeedbackId(stored.item_id),
                            generation: stored.dispatch.generation,
                            session_id,
                            turn_id,
                            session_authority: stored.session_authority,
                        })),
                        _ => Ok(None),
                    }
                })
                .filter_map(Result::transpose)
                .collect()
        })
    }

    /// Record that an item's admitted intake turn ended without triaging it.
    ///
    /// A failed turn is delivered again as a new generation after a delay that grows with the
    /// round's turns, until the round reaches [`MAX_FAILED_TRIAGE_TURNS`] turns, then delivery
    /// is blocked with the last failure as its reason. A turn that finished without triaging
    /// is delivered again, also after a delay, until the round reaches
    /// [`MAX_TRIAGE_GENERATIONS`] turns, then delivery is blocked. A cancelled turn blocks
    /// delivery: a person stopped it. A turn that never started is always delivered again,
    /// after a delay that grows with how often that happened, and counts as none of the
    /// round's turns.
    /// Nothing changes when the turn is no longer the item's current one or the item was
    /// triaged meanwhile.
    ///
    /// # Errors
    /// * [`FeedbackStoreError::Forbidden`] when the calling session store authority does not own
    ///   the started intake turn.
    /// * [`FeedbackStoreError::Conflict`] when the untriaged item has no triage request.
    /// * [`FeedbackStoreError::Invalid`], [`FeedbackStoreError::NotFound`], or a database error.
    pub fn triage_turn_ended(
        &self,
        request: &TriageTurnEndedRequest,
        now_ms: u64,
    ) -> Result<FeedbackItem, FeedbackStoreError> {
        self.triage_turn_ended_scoped(request, now_ms, false)
    }

    /// Local-only variant of [`Self::triage_turn_ended`] that allows ending pre-upgrade local rows
    /// with `session_authority IS NULL` in a single-owner local store. Never used on remote HTTP.
    ///
    /// # Errors
    /// Same as [`Self::triage_turn_ended`].
    pub fn triage_turn_ended_local(
        &self,
        request: &TriageTurnEndedRequest,
        now_ms: u64,
    ) -> Result<FeedbackItem, FeedbackStoreError> {
        self.triage_turn_ended_scoped(request, now_ms, true)
    }

    fn triage_turn_ended_scoped(
        &self,
        request: &TriageTurnEndedRequest,
        now_ms: u64,
        allow_legacy_null: bool,
    ) -> Result<FeedbackItem, FeedbackStoreError> {
        request.validate()?;
        if self.get(request.id)?.triage_state == TriageState::Triaged {
            return self.get(request.id);
        }
        self.transition(
            request.id,
            |stored| {
                if stored.dispatch.state != TriageDispatchState::Started
                    || stored.dispatch.generation != request.generation
                    || stored.dispatch.turn_id.as_deref() != Some(request.turn_id.as_str())
                {
                    return Ok(None);
                }
                let authority_matches = stored.session_authority == request.session_authority
                    || (allow_legacy_null && stored.session_authority.is_none());
                if !authority_matches {
                    return Err(FeedbackStoreError::Forbidden(
                        "cannot end an intake turn owned by another session store",
                    ));
                }
                let generation = stored.dispatch.generation;
                let turns = generation
                    .saturating_sub(stored.round_start)
                    .saturating_add(1)
                    .saturating_sub(stored.uncounted);
                // Admission resets delivery attempts, so the round's turns measure how often
                // intake turns ended without triage; they set the backoff.
                let attempts = turns;
                let retry = |reason: String| Change {
                    state: TriageDispatchState::Queued,
                    generation: generation.saturating_add(1),
                    attempts,
                    next_attempt_at_ms: Some(now_ms.saturating_add(retry_delay_ms(attempts))),
                    last_error: Some(reason),
                    blocked_reason: None,
                    uncounted: stored.uncounted,
                    session: None,
                    clear_authority: true,
                };
                let block = |reason: String| Change {
                    state: TriageDispatchState::Blocked,
                    generation,
                    attempts,
                    next_attempt_at_ms: None,
                    last_error: Some(reason.clone()),
                    blocked_reason: Some(reason),
                    uncounted: stored.uncounted,
                    session: None,
                    clear_authority: true,
                };
                Ok(Some(match request.ending {
                    IntakeTurnEnding::Failed if turns >= MAX_FAILED_TRIAGE_TURNS => {
                        block(bounded_note(&format!(
                            "{turns} intake turns failed (last: {})",
                            request.detail
                        )))
                    }
                    IntakeTurnEnding::Failed => retry(bounded_note(&format!(
                        "intake turn failed: {}",
                        request.detail
                    ))),
                    IntakeTurnEnding::Untriaged if turns >= MAX_TRIAGE_GENERATIONS => {
                        block(bounded_note(&format!(
                            "{turns} intake turns finished without triaging it (last: {})",
                            request.detail
                        )))
                    }
                    IntakeTurnEnding::Untriaged => retry(bounded_note(&format!(
                        "intake turn finished without triaging it ({})",
                        request.detail
                    ))),
                    IntakeTurnEnding::Cancelled => {
                        block(bounded_note("the intake turn was cancelled"))
                    }
                    IntakeTurnEnding::NotStarted => {
                        let uncounted = stored.uncounted.saturating_add(1);
                        Change {
                            attempts: uncounted,
                            next_attempt_at_ms: Some(
                                now_ms.saturating_add(retry_delay_ms(uncounted)),
                            ),
                            uncounted,
                            ..retry(bounded_note(&format!(
                                "intake turn never started: {}",
                                request.detail
                            )))
                        }
                    }
                }))
            },
            now_ms,
        )
    }

    /// Apply `decide`'s change to `id`'s request in one transaction, then read the item.
    fn transition(
        &self,
        id: FeedbackId,
        decide: impl FnOnce(&Request) -> Result<Option<Change>, FeedbackStoreError>,
        now_ms: u64,
    ) -> Result<FeedbackItem, FeedbackStoreError> {
        block_on(async {
            let tx = self
                .database
                .begin_transaction_with_mode(TransactionMode::Immediate)
                .await?;
            let Some(stored) = read(&*tx, id).await? else {
                tx.rollback().await?;
                return Err(FeedbackStoreError::Conflict(id));
            };
            let change = match decide(&stored) {
                Ok(change) => change,
                Err(error) => {
                    tx.rollback().await?;
                    return Err(error);
                }
            };
            if let Some(change) = change {
                let mut update = tx
                    .update(TABLE)
                    .where_eq("item_id", int(id.0)?)
                    .value("state", state_name(change.state))
                    .value("generation", i64::from(change.generation))
                    .value("attempts", i64::from(change.attempts))
                    .value("updated_at_ms", int(now_ms)?)
                    .value(
                        "next_attempt_at_ms",
                        optional_int(change.next_attempt_at_ms)?,
                    )
                    .value("last_error", optional(change.last_error.as_deref()))
                    .value("blocked_reason", optional(change.blocked_reason.as_deref()))
                    .value("uncounted", i64::from(change.uncounted))
                    .value("lease_holder", DatabaseValue::Null)
                    .value("lease_until_ms", DatabaseValue::Null);
                if let Some((session_id, turn_id, session_authority)) = &change.session {
                    update = update
                        .value("session_id", session_id.as_str())
                        .value("turn_id", turn_id.as_str())
                        .value("session_authority", optional(session_authority.as_deref()));
                } else if change.clear_authority {
                    update = update.value("session_authority", DatabaseValue::Null);
                }
                update.execute(&*tx).await?;
            }
            tx.commit().await?;
            Ok::<(), FeedbackStoreError>(())
        })?;
        self.get(id)
    }

    fn lease_of(&self, stored: Request, holder: &str) -> Result<TriageLease, FeedbackStoreError> {
        Ok(TriageLease {
            item: self.get(FeedbackId(stored.item_id))?,
            generation: stored.dispatch.generation,
            instructions: stored.instructions,
            holder: holder.to_owned(),
        })
    }
}

/// A request's next delivery state.
struct Change {
    state: TriageDispatchState,
    generation: u32,
    attempts: u32,
    next_attempt_at_ms: Option<u64>,
    last_error: Option<String>,
    blocked_reason: Option<String>,
    /// Generations of the round that count toward no limit.
    uncounted: u32,
    /// The admitted turn and its owning session-store authority, when one was admitted.
    session: Option<(String, String, Option<String>)>,
    /// Clear `session_authority` when transitioning out of `Started`.
    clear_authority: bool,
}

/// Queue `id` for delivery inside `database`'s transaction and mark it untriaged, so the
/// dispatcher delivers it whether or not it was triaged before.
pub(crate) async fn queue(
    database: &dyn Database,
    id: FeedbackId,
    now_ms: u64,
) -> Result<(), FeedbackStoreError> {
    database
        .update("feedback_items")
        .where_eq("id", int(id.0)?)
        .value("triage_state", "pending")
        .value("updated_at_ms", int(now_ms)?)
        .execute(database)
        .await?;
    match read(database, id).await? {
        None => {
            database
                .insert(TABLE)
                .value("item_id", int(id.0)?)
                .value("state", state_name(TriageDispatchState::Queued))
                .value("generation", 1)
                .value("attempts", 0)
                .value("requested_at_ms", int(now_ms)?)
                .value("updated_at_ms", int(now_ms)?)
                .value("next_attempt_at_ms", int(now_ms)?)
                .execute(database)
                .await?;
        }
        Some(request) => {
            let generation = match request.dispatch.state {
                TriageDispatchState::Queued | TriageDispatchState::Skipped => {
                    request.dispatch.generation
                }
                TriageDispatchState::Started
                | TriageDispatchState::Blocked
                | TriageDispatchState::Completed => request.dispatch.generation.saturating_add(1),
            };
            // Triaging a triaged item again starts a new round; retries continue the round.
            let (round_start, uncounted) =
                if request.dispatch.state == TriageDispatchState::Completed {
                    (generation, 0)
                } else {
                    (request.round_start, request.uncounted)
                };
            database
                .update(TABLE)
                .where_eq("item_id", int(id.0)?)
                .value("state", state_name(TriageDispatchState::Queued))
                .value("generation", i64::from(generation))
                .value("round_start", i64::from(round_start))
                .value("uncounted", i64::from(uncounted))
                .value("attempts", 0)
                .value("updated_at_ms", int(now_ms)?)
                .value("next_attempt_at_ms", int(now_ms)?)
                .value("blocked_reason", DatabaseValue::Null)
                .value("session_authority", DatabaseValue::Null)
                .value("lease_holder", DatabaseValue::Null)
                .value("lease_until_ms", DatabaseValue::Null)
                .execute(database)
                .await?;
        }
    }
    Ok(())
}

/// Mark the triage request of a newly triaged item completed, inside the triage transaction.
pub(crate) async fn complete(
    database: &dyn Database,
    id: FeedbackId,
    now_ms: u64,
) -> Result<(), FeedbackStoreError> {
    database
        .update(TABLE)
        .where_eq("item_id", int(id.0)?)
        .value("state", state_name(TriageDispatchState::Completed))
        .value("updated_at_ms", int(now_ms)?)
        .value("next_attempt_at_ms", DatabaseValue::Null)
        .value("blocked_reason", DatabaseValue::Null)
        .value("session_authority", DatabaseValue::Null)
        .value("lease_holder", DatabaseValue::Null)
        .value("lease_until_ms", DatabaseValue::Null)
        .execute(database)
        .await?;
    Ok(())
}

/// The dispatch state of each item in `rows` of this table.
pub(crate) fn dispatches(rows: &[Row]) -> Result<Vec<(u64, TriageDispatch)>, FeedbackStoreError> {
    rows.iter()
        .map(|row| from_row(row).map(|stored| (stored.item_id, stored.dispatch)))
        .collect()
}

async fn read(
    database: &dyn Database,
    id: FeedbackId,
) -> Result<Option<Request>, FeedbackStoreError> {
    database
        .select(TABLE)
        .where_eq("item_id", int(id.0)?)
        .execute_first(database)
        .await?
        .as_ref()
        .map(from_row)
        .transpose()
}

async fn take_lease(
    database: &dyn Database,
    stored: &Request,
    holder: &str,
    lease_ms: u64,
    now_ms: u64,
) -> Result<(), FeedbackStoreError> {
    database
        .update(TABLE)
        .where_eq("item_id", int(stored.item_id)?)
        .value("lease_holder", holder)
        .value("lease_until_ms", int(now_ms.saturating_add(lease_ms))?)
        .execute(database)
        .await?;
    Ok(())
}

fn from_row(row: &Row) -> Result<Request, FeedbackStoreError> {
    Ok(Request {
        item_id: unsigned(row, "item_id")?,
        dispatch: TriageDispatch {
            state: parse_state(&text(row, "state")?)?,
            generation: small(row, "generation")?,
            attempts: small(row, "attempts")?,
            requested_at_ms: unsigned(row, "requested_at_ms")?,
            updated_at_ms: unsigned(row, "updated_at_ms")?,
            next_attempt_at_ms: optional_unsigned(row, "next_attempt_at_ms")?,
            last_error: optional_text(row, "last_error")?,
            blocked_reason: optional_text(row, "blocked_reason")?,
            session_id: optional_text(row, "session_id")?,
            turn_id: optional_text(row, "turn_id")?,
        },
        session_authority: optional_text(row, "session_authority")?,
        lease_holder: optional_text(row, "lease_holder")?,
        lease_until_ms: optional_unsigned(row, "lease_until_ms")?,
        instructions: optional_text(row, "instructions")?,
        round_start: optional_unsigned(row, "round_start")?
            .and_then(|start| u32::try_from(start).ok())
            .unwrap_or(1),
        uncounted: optional_unsigned(row, "uncounted")?
            .and_then(|count| u32::try_from(count).ok())
            .unwrap_or(0),
    })
}

fn small(row: &Row, column: &str) -> Result<u32, FeedbackStoreError> {
    u32::try_from(unsigned(row, column)?)
        .map_err(|_| FeedbackStoreError::Corrupt(format!("column {column}")))
}

fn optional_unsigned(row: &Row, column: &str) -> Result<Option<u64>, FeedbackStoreError> {
    match row.get(column) {
        None | Some(DatabaseValue::Null | DatabaseValue::Int64Opt(None)) => Ok(None),
        Some(value) => value
            .as_i64()
            .and_then(|value| u64::try_from(value).ok())
            .map(Some)
            .ok_or_else(|| FeedbackStoreError::Corrupt(format!("column {column}"))),
    }
}

fn optional(value: Option<&str>) -> DatabaseValue {
    value.map_or(DatabaseValue::Null, |value| {
        DatabaseValue::String(value.to_owned())
    })
}

fn optional_int(value: Option<u64>) -> Result<DatabaseValue, FeedbackStoreError> {
    value.map_or(Ok(DatabaseValue::Null), int)
}

const fn state_name(state: TriageDispatchState) -> &'static str {
    match state {
        TriageDispatchState::Queued => "queued",
        TriageDispatchState::Started => "started",
        TriageDispatchState::Blocked => "blocked",
        TriageDispatchState::Skipped => "skipped",
        TriageDispatchState::Completed => "completed",
    }
}

fn parse_state(value: &str) -> Result<TriageDispatchState, FeedbackStoreError> {
    Ok(match value {
        "queued" => TriageDispatchState::Queued,
        "started" => TriageDispatchState::Started,
        "blocked" => TriageDispatchState::Blocked,
        "skipped" => TriageDispatchState::Skipped,
        "completed" => TriageDispatchState::Completed,
        other => {
            return Err(FeedbackStoreError::Corrupt(format!(
                "triage dispatch state {other:?}"
            )));
        }
    })
}

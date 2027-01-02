//! Delivery of uncertain reports to the intake agent, and its decisions.
//!
//! Reports the filter could not settle wait in a queue. A dispatcher leases a batch of up to
//! `MAX_ADJUDICATION_BATCH` of them and delivers it as one intake turn, whose idempotency key
//! derives from the batch key and generation: a retry after a lost acknowledgement finds the
//! turn already admitted. A turn that ends with reports undecided delivers them again as a new
//! generation, up to [`MAX_TRIAGE_GENERATIONS`] turns that started; after that, or when a person cancels it, the
//! remaining reports are filed as new items (or held by a cap), since keeping problems separate
//! is the safe default.
//!
//! The same queue carries audits: a sample of the filter's own decisions, which the intake agent
//! confirms or disputes without changing them.

use std::collections::BTreeSet;

use bcode_feedback_models::{
    Actor, AdjudicateReportRequest, AdjudicationBatch, AdjudicationCandidate, AdjudicationCase,
    AdjudicationDecision, AdjudicationDelivery, AdjudicationDeliveryRequest,
    AdjudicationFailedRequest, AdjudicationStartedRequest, AdjudicationTurnEndedRequest, DecidedBy,
    FeedbackChange, FeedbackId, FeedbackItem, FeedbackStatus, IntakeTurnEnding,
    LeaseAdjudicationRequest, MAX_ADJUDICATION_CANDIDATES, MAX_SIGNAL_BYTES,
    MAX_TRIAGE_GENERATIONS, Matcher, ReportId, ReportPolicy, ReportReceipt, ReportState,
    StartedAdjudication, StartedTriageQuery, bounded_note, clip,
};
use switchy_database::query::{FilterableQuery as _, SortDirection, where_eq, where_or};
use switchy_database::{Database, DatabaseValue, TransactionMode};

use super::{
    ALIASES, COUNTER_LLM_TOKENS, COUNTER_LLM_TURNS, DISTINCT, REPORTS, ReportRow, attach, bump,
    file_or_hold, read_report, receipt, report_from_row, settled, survivor,
};
use crate::database::block_on;
use crate::dedup::Scored;
use crate::dispatch::{due, retry_delay_ms};
use crate::{FeedbackStore, FeedbackStoreError, int, log, optional_text, optional_unsigned};

/// Queue of reports the filter could not settle.
pub const REVIEW: &str = "review";
/// Queue of filter decisions sampled for a spot-check.
pub const AUDIT: &str = "audit";
/// Queued rows a lease scan reads.
const LEASE_SCAN: usize = 64;
/// History events shown per candidate item.
const CANDIDATE_HISTORY: usize = 20;
/// Occurrences shown per candidate item.
const CANDIDATE_OCCURRENCES: usize = 10;

impl FeedbackStore {
    /// Lease the next batch of queued reports, with each report's shortlisted items.
    ///
    /// A batch that was leased before and not admitted keeps its key and members, so every
    /// delivery attempt of a generation is the same turn.
    ///
    /// # Errors
    /// [`FeedbackStoreError::Invalid`] for a malformed request, or a database error.
    pub fn lease_adjudication(
        &self,
        request: &LeaseAdjudicationRequest,
        now_ms: u64,
    ) -> Result<Option<AdjudicationBatch>, FeedbackStoreError> {
        request.validate()?;
        let leased = block_on(async {
            let tx = self
                .database
                .begin_transaction_with_mode(TransactionMode::Immediate)
                .await?;
            let mut select = tx
                .select(REPORTS)
                .where_not_eq("queue", DatabaseValue::Null)
                .where_eq("turn_id", DatabaseValue::Null)
                .sort("id", SortDirection::Asc)
                .limit(LEASE_SCAN);
            if !request.ignore_retry_delay {
                // Reports waiting out a retry delay must not fill the scan and hide later ones.
                select = select.filter(Box::new(due(now_ms)?));
            }
            let rows = select.execute(&*tx).await?;
            let mut leasable = Vec::new();
            for row in &rows {
                let holder = optional_text(row, "lease_holder")?;
                let until = optional_unsigned(row, "lease_until_ms")?.unwrap_or(0);
                let held_by_other = holder
                    .as_deref()
                    .is_some_and(|holder| holder != request.holder)
                    && until > now_ms;
                if !held_by_other {
                    leasable.push((
                        report_from_row(row)?,
                        optional_text(row, "batch_key")?,
                        optional_unsigned(row, "uncounted")?.unwrap_or(0),
                    ));
                }
            }
            let Some((first, first_key, _)) = leasable.first() else {
                tx.commit().await?;
                return Ok(None);
            };
            let key = first_key
                .clone()
                .unwrap_or_else(|| first.stored.id.to_string());
            let members: Vec<_> = leasable
                .iter()
                .filter(|(_, batch, _)| match (batch, first_key) {
                    (Some(batch), Some(_)) => *batch == key,
                    (None, None) => true,
                    _ => false,
                })
                .take(request.limit)
                .collect();
            let generation = members
                .iter()
                .filter_map(|(row, _, _)| row.generation)
                .max()
                .unwrap_or(1);
            for (row, _, uncounted) in &members {
                // Joining a batch of a later generation uses up none of the report's turns.
                let skipped = generation - row.generation.unwrap_or(1);
                tx.update(REPORTS)
                    .where_eq("id", int(row.stored.id.0)?)
                    .value("batch_key", key.as_str())
                    .value("generation", int(generation)?)
                    .value("uncounted", int(uncounted + skipped)?)
                    .value("lease_holder", request.holder.as_str())
                    .value(
                        "lease_until_ms",
                        int(now_ms.saturating_add(request.lease_ms))?,
                    )
                    .execute(&*tx)
                    .await?;
            }
            let members: Vec<ReportRow> =
                members.into_iter().map(|(row, _, _)| row.clone()).collect();
            tx.commit().await?;
            Ok::<_, FeedbackStoreError>(Some((key, generation, members)))
        })?;
        let Some((key, generation, members)) = leased else {
            return Ok(None);
        };
        let cases = members
            .into_iter()
            .map(|row| self.case(row))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Some(AdjudicationBatch {
            key,
            generation: u32::try_from(generation).unwrap_or(u32::MAX),
            holder: request.holder.clone(),
            cases,
        }))
    }

    /// One report and its shortlisted items, as the intake agent sees them.
    fn case(&self, row: ReportRow) -> Result<AdjudicationCase, FeedbackStoreError> {
        let audit = row.queue.as_deref() == Some(AUDIT);
        let mut seen = BTreeSet::new();
        let mut candidates = Vec::new();
        for scored in row.shortlist.iter().take(MAX_ADJUDICATION_CANDIDATES) {
            let id = block_on(async { survivor(&*self.database, scored.id).await })?;
            if !seen.insert(id) {
                continue;
            }
            let item = match self.get(id) {
                Ok(item) => item,
                Err(FeedbackStoreError::NotFound(_)) => continue,
                Err(error) => return Err(error),
            };
            candidates.push(AdjudicationCandidate {
                item: brief(&item),
                score_permille: scored.score_permille,
                signals: scored.signals.clone(),
            });
        }
        Ok(AdjudicationCase {
            report: row.stored,
            candidates,
            audit,
        })
    }

    /// Record that a leased batch's intake turn was admitted.
    ///
    /// Nothing changes, without an error, when `holder` does not hold the batch's lease.
    ///
    /// # Errors
    /// [`FeedbackStoreError::Invalid`] for malformed references, or a database error.
    pub fn adjudication_started(
        &self,
        request: &AdjudicationStartedRequest,
    ) -> Result<(), FeedbackStoreError> {
        request.validate()?;
        let authority = request
            .session_authority
            .as_deref()
            .map_or(DatabaseValue::Null, DatabaseValue::from);
        block_on(async {
            self.database
                .update(REPORTS)
                .where_eq("batch_key", request.key.as_str())
                .where_eq("lease_holder", request.holder.as_str())
                .where_eq("turn_id", DatabaseValue::Null)
                .where_not_eq("queue", DatabaseValue::Null)
                .value("intake_session_id", request.session_id.as_str())
                .value("intake_session_authority", authority)
                .value("turn_id", request.turn_id.as_str())
                .value("attempts", 0)
                .value("last_error", DatabaseValue::Null)
                .execute(&*self.database)
                .await?;
            Ok(())
        })
    }

    /// Record that a leased batch could not be delivered: retry after a delay, or file its
    /// reports as new items. Without a retry, a cap may hold a report instead, and audits are
    /// dropped. Either way the reason is recorded on each report.
    ///
    /// Nothing changes, without an error, when `holder` does not hold the batch's lease or its
    /// turn was already admitted.
    ///
    /// # Errors
    /// [`FeedbackStoreError::Invalid`] for an invalid policy, or a database error.
    pub fn adjudication_failed(
        &self,
        request: &AdjudicationFailedRequest,
        policy: &ReportPolicy,
        now_ms: u64,
    ) -> Result<(), FeedbackStoreError> {
        policy.validate()?;
        let reason = bounded_note(&request.reason);
        block_on(async {
            let tx = self
                .database
                .begin_transaction_with_mode(TransactionMode::Immediate)
                .await?;
            let rows = tx
                .select(REPORTS)
                .where_eq("batch_key", request.key.as_str())
                .where_eq("lease_holder", request.holder.as_str())
                .where_eq("turn_id", DatabaseValue::Null)
                .where_not_eq("queue", DatabaseValue::Null)
                .execute(&*tx)
                .await?;
            for row in &rows {
                let report = report_from_row(row)?;
                failed(&*tx, &report, &reason).await?;
                if request.retry {
                    let attempts = optional_unsigned(row, "attempts")?.unwrap_or(0) + 1;
                    tx.update(REPORTS)
                        .where_eq("id", int(report.stored.id.0)?)
                        .value("attempts", int(attempts)?)
                        .value(
                            "next_attempt_at_ms",
                            int(now_ms.saturating_add(retry_delay_ms(
                                u32::try_from(attempts).unwrap_or(u32::MAX),
                            )))?,
                        )
                        .value("lease_holder", DatabaseValue::Null)
                        .value("lease_until_ms", DatabaseValue::Null)
                        .execute(&*tx)
                        .await?;
                } else {
                    give_up(&*tx, &report, "review_undeliverable", policy, now_ms).await?;
                }
            }
            tx.commit().await?;
            Ok(())
        })
    }

    /// Batches whose admitted intake turn has not been reconciled yet for
    /// `query.session_authority`, oldest first.
    ///
    /// Filtering runs in SQL before `LEASE_SCAN` so foreign session stores' started batches never
    /// crowd out this store's bounded reads. Legacy/unknown (`NULL`) authority rows never match an
    /// authority-scoped query (fail closed).
    ///
    /// # Errors
    /// [`FeedbackStoreError::Invalid`] for a bad limit or authority, or a database error.
    pub fn started_adjudications(
        &self,
        query: &StartedTriageQuery,
    ) -> Result<Vec<StartedAdjudication>, FeedbackStoreError> {
        self.started_adjudications_scoped(query, false)
    }

    /// Local-only variant of [`Self::started_adjudications`] that also recovers pre-upgrade local
    /// rows with `intake_session_authority IS NULL` in a single-owner local store. Never used on
    /// remote HTTP.
    ///
    /// # Errors
    /// [`FeedbackStoreError::Invalid`] for a bad limit or authority, or a database error.
    pub fn started_adjudications_local(
        &self,
        query: &StartedTriageQuery,
    ) -> Result<Vec<StartedAdjudication>, FeedbackStoreError> {
        self.started_adjudications_scoped(query, true)
    }

    fn started_adjudications_scoped(
        &self,
        query: &StartedTriageQuery,
        include_legacy_null: bool,
    ) -> Result<Vec<StartedAdjudication>, FeedbackStoreError> {
        query.validate()?;
        block_on(async {
            // Every report of a batch may be decided before its turn ends; the turn still has
            // to be reconciled, so batches are found by their admitted turn alone.
            let mut select = self
                .database
                .select(REPORTS)
                .where_not_eq("turn_id", DatabaseValue::Null);
            select = match query.session_authority.as_deref() {
                Some(authority) if include_legacy_null => select.filter(Box::new(where_or(vec![
                    Box::new(where_eq("intake_session_authority", authority)),
                    Box::new(where_eq("intake_session_authority", DatabaseValue::Null)),
                ]))),
                Some(authority) => select.where_eq("intake_session_authority", authority),
                None => select.where_eq("intake_session_authority", DatabaseValue::Null),
            };
            let rows = select
                .sort("id", SortDirection::Asc)
                .limit(LEASE_SCAN)
                .execute(&*self.database)
                .await?;
            let mut started: Vec<StartedAdjudication> = Vec::new();
            for row in &rows {
                let (Some(key), Some(session_id), Some(turn_id)) = (
                    optional_text(row, "batch_key")?,
                    optional_text(row, "intake_session_id")?,
                    optional_text(row, "turn_id")?,
                ) else {
                    continue;
                };
                if started.iter().any(|batch| batch.key == key) {
                    continue;
                }
                let session_authority = optional_text(row, "intake_session_authority")?;
                started.push(StartedAdjudication {
                    key,
                    session_id,
                    turn_id,
                    session_authority,
                });
                if started.len() == query.limit {
                    break;
                }
            }
            Ok(started)
        })
    }

    /// Whether `request`'s generation of a batch is still awaited.
    ///
    /// It is while reports wait for it, and until its admitted turn is recorded as ended, even
    /// when every report is decided. `None` otherwise, as when the reports wait for another
    /// generation.
    ///
    /// # Errors
    /// A database error.
    pub fn adjudication_delivery(
        &self,
        request: &AdjudicationDeliveryRequest,
    ) -> Result<Option<AdjudicationDelivery>, FeedbackStoreError> {
        block_on(async {
            let mut rows = self
                .database
                .select(REPORTS)
                .where_eq("batch_key", request.key.as_str())
                .execute(&*self.database)
                .await?;
            // A queued report that no batch has taken yet may be delivered under its own key.
            if let Ok(id) = request.key.parse::<ReportId>() {
                rows.extend(
                    self.database
                        .select(REPORTS)
                        .where_eq("id", int(id.0)?)
                        .where_eq("batch_key", DatabaseValue::Null)
                        .execute(&*self.database)
                        .await?,
                );
            }
            let mut delivery = None;
            for row in &rows {
                let generation = optional_unsigned(row, "generation")?.unwrap_or(1);
                if generation != u64::from(request.generation) {
                    continue;
                }
                let turn_id = optional_text(row, "turn_id")?;
                if turn_id.is_some() {
                    return Ok(Some(AdjudicationDelivery { turn_id }));
                }
                if optional_text(row, "queue")?.is_some() {
                    delivery = Some(AdjudicationDelivery { turn_id: None });
                }
            }
            Ok(delivery)
        })
    }

    /// Record that a batch's intake turn ended. Reports it did not decide are delivered again
    /// as a new generation, or filed as new items once their turns run out or a person
    /// cancelled the turn. In those last cases a cap may hold a report instead, and audits are
    /// dropped. A turn that never started is always delivered again, after a delay that grows
    /// with how often that happened, and counts as none of their turns. How the turn ended is
    /// recorded on each undecided report.
    ///
    /// Ending the same turn twice changes nothing the second time.
    ///
    /// # Errors
    /// * [`FeedbackStoreError::Forbidden`] when the calling session store authority does not own
    ///   the started adjudication turn.
    /// * [`FeedbackStoreError::Invalid`] for a malformed request or policy, or a database error.
    pub fn adjudication_turn_ended(
        &self,
        request: &AdjudicationTurnEndedRequest,
        policy: &ReportPolicy,
        now_ms: u64,
    ) -> Result<(), FeedbackStoreError> {
        self.adjudication_turn_ended_scoped(request, policy, now_ms, false)
    }

    /// Local-only variant of [`Self::adjudication_turn_ended`] that allows ending pre-upgrade
    /// local rows with `intake_session_authority IS NULL` in a single-owner local store. Never
    /// used on remote HTTP.
    ///
    /// # Errors
    /// Same as [`Self::adjudication_turn_ended`].
    pub fn adjudication_turn_ended_local(
        &self,
        request: &AdjudicationTurnEndedRequest,
        policy: &ReportPolicy,
        now_ms: u64,
    ) -> Result<(), FeedbackStoreError> {
        self.adjudication_turn_ended_scoped(request, policy, now_ms, true)
    }

    fn adjudication_turn_ended_scoped(
        &self,
        request: &AdjudicationTurnEndedRequest,
        policy: &ReportPolicy,
        now_ms: u64,
        allow_legacy_null: bool,
    ) -> Result<(), FeedbackStoreError> {
        request.validate()?;
        policy.validate()?;
        let reason = turn_failure(request);
        block_on(async {
            let tx = self
                .database
                .begin_transaction_with_mode(TransactionMode::Immediate)
                .await?;
            let rows = tx
                .select(REPORTS)
                .where_eq("batch_key", request.key.as_str())
                .where_eq("turn_id", request.turn_id.as_str())
                .execute(&*tx)
                .await?;
            if rows.is_empty() {
                tx.commit().await?;
                return Ok(());
            }
            for row in &rows {
                let row_authority = optional_text(row, "intake_session_authority")?;
                let authority_matches = row_authority == request.session_authority
                    || (allow_legacy_null && row_authority.is_none());
                if !authority_matches {
                    tx.rollback().await?;
                    return Err(FeedbackStoreError::Forbidden(
                        "cannot end an adjudication turn owned by another session store",
                    ));
                }
            }
            let started = request.ending != IntakeTurnEnding::NotStarted;
            bump(&*tx, COUNTER_LLM_TURNS, u64::from(started)).await?;
            bump(&*tx, COUNTER_LLM_TOKENS, request.tokens.unwrap_or(0)).await?;
            for row in &rows {
                let report = report_from_row(row)?;
                // Keep the turn on decided reports only as history; clear it so the turn is
                // not reported as started again.
                tx.update(REPORTS)
                    .where_eq("id", int(report.stored.id.0)?)
                    .value("turn_id", DatabaseValue::Null)
                    .value("intake_session_authority", DatabaseValue::Null)
                    .value("lease_holder", DatabaseValue::Null)
                    .value("lease_until_ms", DatabaseValue::Null)
                    .execute(&*tx)
                    .await?;
                if report.queue.is_none() {
                    continue;
                }
                failed(&*tx, &report, &reason).await?;
                let generation = report.generation.unwrap_or(1);
                let uncounted =
                    optional_unsigned(row, "uncounted")?.unwrap_or(0) + u64::from(!started);
                let turns = generation.saturating_sub(uncounted);
                let exhausted = request.ending == IntakeTurnEnding::Cancelled
                    || (started && turns >= u64::from(MAX_TRIAGE_GENERATIONS));
                if exhausted {
                    give_up(&*tx, &report, "review_unresolved", policy, now_ms).await?;
                } else {
                    let delay = match request.ending {
                        IntakeTurnEnding::Failed => retry_delay_ms(1),
                        IntakeTurnEnding::NotStarted => {
                            retry_delay_ms(u32::try_from(uncounted).unwrap_or(u32::MAX))
                        }
                        IntakeTurnEnding::Untriaged | IntakeTurnEnding::Cancelled => 0,
                    };
                    tx.update(REPORTS)
                        .where_eq("id", int(report.stored.id.0)?)
                        .value("generation", int(generation + 1)?)
                        .value("uncounted", int(uncounted)?)
                        .value("next_attempt_at_ms", int(now_ms.saturating_add(delay))?)
                        .execute(&*tx)
                        .await?;
                }
            }
            tx.commit().await?;
            Ok(())
        })
    }

    /// Settle a queued report as the intake agent decided, recording its reasoning and teaching
    /// the filter: an attach makes the report's shape an alias of the item, and every
    /// shortlisted item it did not choose becomes a known-distinct pair.
    ///
    /// For an audited report the filter's decision stands; the verdict is recorded. A merged
    /// attach target stands for the item that absorbed it.
    ///
    /// # Errors
    /// * [`FeedbackStoreError::Forbidden`] when the report is not awaiting a decision.
    /// * [`FeedbackStoreError::ReportNotFound`] for an unknown report.
    /// * [`FeedbackStoreError::NotFound`] when a named item does not exist.
    /// * [`FeedbackStoreError::Invalid`] for malformed reasoning or related items, an invalid
    ///   policy, or an attach target with an unrecognized status.
    /// * A database error.
    pub fn adjudicate(
        &self,
        request: &AdjudicateReportRequest,
        policy: &ReportPolicy,
        now_ms: u64,
    ) -> Result<ReportReceipt, FeedbackStoreError> {
        request.validate()?;
        policy.validate()?;
        block_on(async {
            let tx = self
                .database
                .begin_transaction_with_mode(TransactionMode::Immediate)
                .await?;
            let row = read_report(&*tx, request.report).await?;
            let Some(queue) = row.queue.clone() else {
                tx.rollback().await?;
                return Err(FeedbackStoreError::Forbidden(
                    "this report is not awaiting a decision",
                ));
            };
            if let AdjudicationDecision::Attach { item } = &request.decision {
                let status = item_status_checked(&*tx, survivor(&*tx, *item).await?).await?;
                if matches!(
                    status,
                    FeedbackStatus::Unrecognized | FeedbackStatus::Merged
                ) {
                    tx.rollback().await?;
                    return Err(
                        bcode_feedback_models::FeedbackValidationError::UnrecognizedStatus.into(),
                    );
                }
            }
            if queue == AUDIT {
                audit(&*tx, &row, request, now_ms).await?;
            } else {
                decide(&*tx, &row, request, policy, now_ms).await?;
            }
            clear_queue(&*tx, &row).await?;
            tx.update(REPORTS)
                .where_eq("id", int(row.stored.id.0)?)
                .value("last_error", DatabaseValue::Null)
                .execute(&*tx)
                .await?;
            let settled = read_report(&*tx, request.report).await?;
            tx.commit().await?;
            receipt(&*self.database, &settled.stored).await
        })
    }
}

async fn decide(
    db: &dyn Database,
    row: &ReportRow,
    request: &AdjudicateReportRequest,
    policy: &ReportPolicy,
    now_ms: u64,
) -> Result<(), FeedbackStoreError> {
    let mut shortlisted = BTreeSet::new();
    for scored in &row.shortlist {
        shortlisted.insert(survivor(db, scored.id).await?);
    }
    let reasoning_signal = format!("llm: {}", clip(&request.reasoning, MAX_SIGNAL_BYTES - 5));
    let (item, decision, chosen) = match &request.decision {
        AdjudicationDecision::Attach { item } => {
            let target = survivor(db, *item).await?;
            let score = row
                .shortlist
                .iter()
                .find(|scored| scored.id == *item || scored.id == target)
                .map_or(0, |scored| scored.score_permille);
            let scored = Scored {
                id: target,
                score_permille: score,
                matcher: Matcher::Llm,
                signals: vec![reasoning_signal],
            };
            let item = attach(db, row, &scored, now_ms).await?;
            settled(
                db,
                row.stored.id,
                ReportState::Attached,
                item,
                DecidedBy::Llm,
                &scored,
                now_ms,
            )
            .await?;
            learn(db, ALIASES, &row.shape, item, row, now_ms).await?;
            db.delete(DISTINCT)
                .where_eq("shape", row.shape.as_str())
                .where_eq("item_id", int(item.0)?)
                .execute(db)
                .await?;
            (Some(item), "attach", Some(item))
        }
        AdjudicationDecision::New | AdjudicationDecision::Related { .. } => {
            let related = match &request.decision {
                AdjudicationDecision::Related { items } => items.clone(),
                _ => Vec::new(),
            };
            for id in &related {
                item_status_checked(db, *id).await?;
            }
            let best = row
                .shortlist
                .first()
                .map_or(0, |scored| scored.score_permille);
            let scored = Scored {
                id: FeedbackId(0),
                score_permille: best,
                matcher: Matcher::Llm,
                signals: vec![reasoning_signal],
            };
            let item =
                file_or_hold(db, row, DecidedBy::Llm, &scored, &related, policy, now_ms).await?;
            let decision = if related.is_empty() { "new" } else { "related" };
            (item, decision, None)
        }
    };
    for other in shortlisted {
        if Some(other) != chosen {
            learn(db, DISTINCT, &row.shape, other, row, now_ms).await?;
        }
    }
    if let Some(item) = item {
        log(
            db,
            item,
            Actor::Agent,
            &FeedbackChange::Decided {
                report: row.stored.id,
                decision: decision.into(),
                reasoning: request.reasoning.clone(),
            },
            now_ms,
        )
        .await?;
    }
    Ok(())
}

/// Record the intake agent's verdict on a decision the filter made.
async fn audit(
    db: &dyn Database,
    row: &ReportRow,
    request: &AdjudicateReportRequest,
    now_ms: u64,
) -> Result<(), FeedbackStoreError> {
    let attached = match row.stored.item {
        Some(item) => Some(survivor(db, item).await?),
        None => None,
    };
    let agrees = match &request.decision {
        AdjudicationDecision::Attach { item } => Some(survivor(db, *item).await?) == attached,
        _ => false,
    };
    db.update(REPORTS)
        .where_eq("id", int(row.stored.id.0)?)
        .value("audit_verdict", if agrees { "agree" } else { "disagree" })
        .execute(db)
        .await?;
    if let Some(item) = attached {
        log(
            db,
            item,
            Actor::Agent,
            &FeedbackChange::Decided {
                report: row.stored.id,
                decision: if agrees {
                    "audit_agree"
                } else {
                    "audit_disagree"
                }
                .into(),
                reasoning: request.reasoning.clone(),
            },
            now_ms,
        )
        .await?;
    }
    Ok(())
}

/// Record why the intake agent did not decide `row`.
async fn failed(
    db: &dyn Database,
    row: &ReportRow,
    reason: &str,
) -> Result<(), FeedbackStoreError> {
    db.update(REPORTS)
        .where_eq("id", int(row.stored.id.0)?)
        .value("last_error", reason)
        .execute(db)
        .await?;
    Ok(())
}

/// Why a turn that ended left reports undecided.
fn turn_failure(request: &AdjudicationTurnEndedRequest) -> String {
    let what = match request.ending {
        IntakeTurnEnding::Failed => "the intake turn failed",
        IntakeTurnEnding::Untriaged => "the intake turn finished without deciding it",
        IntakeTurnEnding::Cancelled => "the intake turn was cancelled",
        IntakeTurnEnding::NotStarted => "the intake turn never started",
    };
    bounded_note(
        &request
            .detail
            .as_ref()
            .map_or_else(|| what.to_owned(), |detail| format!("{what}: {detail}")),
    )
}

/// Stop delivering `row`: file a reviewed report as a new item, or drop an audit.
async fn give_up(
    db: &dyn Database,
    row: &ReportRow,
    signal: &str,
    policy: &ReportPolicy,
    now_ms: u64,
) -> Result<(), FeedbackStoreError> {
    if row.queue.as_deref() == Some(REVIEW) {
        let scored = Scored {
            id: FeedbackId(0),
            score_permille: row
                .shortlist
                .first()
                .map_or(0, |scored| scored.score_permille),
            matcher: Matcher::Origin,
            signals: vec![signal.into()],
        };
        file_or_hold(db, row, DecidedBy::Filter, &scored, &[], policy, now_ms).await?;
    }
    clear_queue(db, row).await
}

async fn clear_queue(db: &dyn Database, row: &ReportRow) -> Result<(), FeedbackStoreError> {
    db.update(REPORTS)
        .where_eq("id", int(row.stored.id.0)?)
        .value("queue", DatabaseValue::Null)
        .value("lease_holder", DatabaseValue::Null)
        .value("lease_until_ms", DatabaseValue::Null)
        .value("next_attempt_at_ms", DatabaseValue::Null)
        .execute(db)
        .await?;
    Ok(())
}

/// Record a learned alias or known-distinct pair; recording it again changes nothing.
pub(crate) async fn learn(
    db: &dyn Database,
    table: &str,
    shape: &str,
    item: FeedbackId,
    row: &ReportRow,
    now_ms: u64,
) -> Result<(), FeedbackStoreError> {
    db.insert(table)
        .value("shape", shape)
        .value("item_id", int(item.0)?)
        .value("report_id", int(row.stored.id.0)?)
        .value("at_ms", int(now_ms)?)
        .or_ignore()
        .execute_count(db)
        .await?;
    Ok(())
}

async fn item_status_checked(
    db: &dyn Database,
    item: FeedbackId,
) -> Result<FeedbackStatus, FeedbackStoreError> {
    let row = db
        .select("feedback_items")
        .columns(&["status"])
        .where_eq("id", int(item.0)?)
        .execute_first(db)
        .await?
        .ok_or(FeedbackStoreError::NotFound(item))?;
    Ok(FeedbackStatus::parse(&crate::text(&row, "status")?))
}

/// An item trimmed for the intake agent: redacted, with its latest history and occurrences.
fn brief(item: &FeedbackItem) -> FeedbackItem {
    let mut item = item.redacted();
    let skip = item.history.len().saturating_sub(CANDIDATE_HISTORY);
    item.history.drain(..skip);
    item.occurrences.truncate(CANDIDATE_OCCURRENCES);
    item
}

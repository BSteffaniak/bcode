//! Reports from agents and detectors, the occurrences they become, and what the store learns
//! from the intake agent's decisions.
//!
//! [`FeedbackStore::report`] saves a report before deciding anything, so a crash or a
//! rejected decision never loses it. The deterministic filter ([`crate::dedup`]) then settles
//! it in a second transaction: attach it as an occurrence, file it as a new item, or queue it
//! for the intake agent ([`queue`]). A report still `received` after a crash is settled again
//! by [`FeedbackStore::settle_received`].
//!
//! Learned rules: when the intake agent ties a report to an item, the report's shape (its
//! canonical fingerprint and key-entity signature) becomes an alias of the item, so the next
//! identical report attaches without a model. When it rules a report distinct from a shortlisted
//! item, that pair is recorded and never shortlisted again.
//!
//! Caps: reports may create at most [`ReportPolicy::max_new_per_session`] items per session and
//! [`ReportPolicy::max_new_per_day`] per rolling day. A report over a cap is held, never
//! dropped; held reports are settled again later and may still attach.

mod merge;
pub mod outbox;
pub mod queue;
pub mod schema;

use std::collections::{BTreeMap, BTreeSet};

use bcode_feedback_models::{
    Actor, AgentReport, DecidedBy, ExportReportsPage, ExportReportsRequest, ExportedReport,
    FeedbackChange, FeedbackId, FeedbackStats, FeedbackStatus, Fingerprint, GetTranscriptRequest,
    MAX_ITEM_OCCURRENCES, MAX_NOTE_BYTES, Matcher, NoticeQuery, NoticesShownRequest, Occurrence,
    OccurrenceTranscript, ReportFeedbackRequest, ReportId, ReportNotice, ReportPolicy, ReportQuery,
    ReportReceipt, ReportState, Reporter, StatusChange, StoredReport, Triage, clip, headline_of,
};
use sha2::{Digest as _, Sha256};
use switchy_database::query::{FilterableQuery as _, SortDirection, where_in};
use switchy_database::{Database, DatabaseValue, Row, TransactionMode};

use crate::database::block_on;
use crate::dedup::{self, Candidate, Learned, Outcome, Scored};
use crate::{
    FeedbackStore, FeedbackStoreError, decode, int, log, optional_text, optional_unsigned, text,
    unsigned,
};
use schema::{ALIASES, COUNTERS, DISTINCT, MERGES, OCCURRENCES, REPORTS};

/// One rolling day, in milliseconds.
const DAY_MS: u64 = 24 * 60 * 60 * 1000;
/// Most reports of each state, received and held, settled in one pass.
pub const MAX_HELD_PER_PASS: usize = 16;
/// Notice state of a settled report its session has not been told about.
const NOTICE_PENDING: &str = "pending";
/// Notice state once told, or once it cannot be told.
const NOTICE_SHOWN: &str = "shown";
/// Facet an item keeps its report's area in.
const AREA_FACET: &str = "area";

/// A report row with the columns models do not expose.
#[derive(Debug, Clone)]
pub(crate) struct ReportRow {
    pub(crate) stored: StoredReport,
    pub(crate) shape: String,
    pub(crate) queue: Option<String>,
    pub(crate) shortlist: Vec<Scored>,
    /// The newest generation it was queued for; absent when it never was.
    pub(crate) generation: Option<u64>,
    /// Idempotency delivery key, when provided.
    pub(crate) delivery_id: Option<String>,
    /// Canonical content digest for duplicate-delivery conflict detection.
    pub(crate) payload_hash: Option<String>,
    /// Authority of the reporting session store owning `stored.reporter.session_id`, when known.
    pub(crate) session_authority: Option<String>,
    /// Captured session transcript snapshot, when provided.
    pub(crate) transcript: Option<OccurrenceTranscript>,
}

impl ReportRow {
    /// The generation a new review of the report starts with, and how many generations before
    /// it count toward no limit. Generations only grow: the turn of an earlier one is over, so
    /// delivering its key again would not start another.
    pub(crate) const fn new_review(&self) -> (u64, u64) {
        match self.generation {
            Some(generation) => (generation + 1, generation),
            None => (1, 0),
        }
    }
}

impl FeedbackStore {
    /// Save a report, then settle it with the deterministic filter.
    ///
    /// The report is committed before anything else runs. The returned receipt says where it
    /// stands: attached to an item, filed as a new one, held by a cap, or pending for the
    /// intake agent.
    ///
    /// # Errors
    /// [`FeedbackStoreError::Invalid`] for an out-of-bounds request or policy, or a database
    /// error. A failure after the report was saved but before it was settled leaves it
    /// `received`, to be settled again.
    pub fn report(
        &self,
        request: &ReportFeedbackRequest,
        policy: &ReportPolicy,
        now_ms: u64,
    ) -> Result<ReportReceipt, FeedbackStoreError> {
        request.validate()?;
        policy.validate()?;
        let fingerprint =
            dedup::canonical_fingerprint(request.report.fingerprint.as_deref(), &request.report);
        let features = dedup::report_features(&request.report, fingerprint.clone());
        let shape = shape(fingerprint.as_ref(), &features);
        let recorded_at_ms = request.reported_at_ms.unwrap_or(now_ms);
        let incoming_hash = report_payload_hash(
            &request.report,
            &request.reporter,
            request.transcript.as_ref(),
        );
        let (id, existing) = block_on(async {
            let tx = self
                .database
                .begin_transaction_with_mode(TransactionMode::Immediate)
                .await?;
            if let Some(delivery_id) = request.delivery_id.as_deref()
                && let Some(found) =
                    find_by_delivery_id(&*tx, request.reporter.machine.as_deref(), delivery_id)
                        .await?
            {
                let existing_hash = found.payload_hash.clone().unwrap_or_else(|| {
                    report_payload_hash(
                        &found.stored.report,
                        &found.stored.reporter,
                        found.transcript.as_ref(),
                    )
                });
                if existing_hash != incoming_hash {
                    tx.commit().await?;
                    return Err(FeedbackStoreError::DeliveryConflict(format!(
                        "delivery_id {delivery_id:?} already exists with different report content"
                    )));
                }
                let id = found.stored.id;
                let already_settled = found.stored.state != ReportState::Received;
                let existing_receipt = if already_settled {
                    Some(receipt(&*tx, &found.stored).await?)
                } else {
                    None
                };
                tx.commit().await?;
                return Ok::<_, FeedbackStoreError>((id, existing_receipt));
            }
            let id = insert_report(
                &*tx,
                request,
                fingerprint.as_ref(),
                &shape,
                &incoming_hash,
                recorded_at_ms,
            )
            .await?;
            tx.commit().await?;
            Ok::<_, FeedbackStoreError>((id, None))
        })?;
        if let Some(mut existing) = existing {
            existing.replayed = true;
            return Ok(existing);
        }
        self.settle(id, policy, now_ms)
    }

    /// Read one occurrence on an item.
    ///
    /// # Errors
    /// [`FeedbackStoreError::NotFound`] when the item or occurrence does not exist, or a database
    /// error.
    pub fn occurrence(
        &self,
        item: FeedbackId,
        occurrence: u64,
    ) -> Result<Occurrence, FeedbackStoreError> {
        block_on(async {
            let row = self
                .database
                .select(OCCURRENCES)
                .where_eq("item_id", int(item.0)?)
                .where_eq("id", int(occurrence)?)
                .where_eq("detached_at_ms", DatabaseValue::Null)
                .execute_first(&*self.database)
                .await?
                .ok_or(FeedbackStoreError::NotFound(item))?;
            occurrence_from_row(&row)
        })
    }

    /// Read the captured session transcript of one occurrence.
    ///
    /// # Errors
    /// [`FeedbackStoreError::NotFound`] when the occurrence does not exist or has no transcript,
    /// or a database error.
    pub fn get_transcript(
        &self,
        request: &GetTranscriptRequest,
    ) -> Result<OccurrenceTranscript, FeedbackStoreError> {
        block_on(async {
            let row = self
                .database
                .select(OCCURRENCES)
                .where_eq("item_id", int(request.item.0)?)
                .where_eq("id", int(request.occurrence)?)
                .where_eq("detached_at_ms", DatabaseValue::Null)
                .execute_first(&*self.database)
                .await?
                .ok_or(FeedbackStoreError::NotFound(request.item))?;
            transcript_from_row(&row)?.ok_or(FeedbackStoreError::NotFound(request.item))
        })
    }

    /// Export stored reports and any local outbox reports in cursor-paged order for complete
    /// cross-machine collection.
    ///
    /// # Errors
    /// [`FeedbackStoreError::Invalid`] for a bad limit, or a database error.
    pub fn export_reports(
        &self,
        request: &ExportReportsRequest,
    ) -> Result<ExportReportsPage, FeedbackStoreError> {
        request.validate()?;
        let fetch_limit = request.limit.saturating_add(1);
        if let Some(after_outbox_id) = request.after_outbox_id {
            let mut entries = self.outbox_page(Some(after_outbox_id), fetch_limit)?;
            let has_more = entries.len() > request.limit;
            entries.truncate(request.limit);
            let next_outbox_id = has_more.then(|| entries.last().map(|e| e.id)).flatten();
            return Ok(ExportReportsPage {
                reports: entries
                    .into_iter()
                    .map(outbox::OutboxEntry::into_exported)
                    .collect(),
                next_report_id: request.after_report_id,
                next_outbox_id,
                has_more,
            });
        }

        let mut stored_rows = block_on(async {
            let mut query = self.database.select(REPORTS);
            if let Some(after_id) = request.after_report_id {
                query = query.where_gt("id", int(after_id.0)?);
            }
            let rows = query
                .sort("id", SortDirection::Asc)
                .limit(fetch_limit)
                .execute(&*self.database)
                .await?;
            rows.iter()
                .map(|row| {
                    let parsed = report_from_row(row)?;
                    Ok(ExportedReport {
                        id: Some(parsed.stored.id),
                        at_ms: parsed.stored.at_ms,
                        delivery_id: parsed.delivery_id,
                        report: parsed.stored.report,
                        reporter: parsed.stored.reporter,
                        transcript: parsed.transcript,
                        target_origin: None,
                        destination_unknown: false,
                        session_authority: parsed.session_authority,
                    })
                })
                .collect::<Result<Vec<_>, FeedbackStoreError>>()
        })?;
        if stored_rows.len() > request.limit {
            stored_rows.truncate(request.limit);
            let next_report_id = stored_rows.last().and_then(|entry| entry.id);
            return Ok(ExportReportsPage {
                reports: stored_rows,
                next_report_id,
                next_outbox_id: None,
                has_more: true,
            });
        }

        // Stored reports are exhausted; continue seamlessly into outbox rows.
        let last_report_id = stored_rows
            .last()
            .and_then(|entry| entry.id)
            .or(request.after_report_id);
        let remaining = request.limit.saturating_sub(stored_rows.len());
        if remaining == 0 {
            let has_outbox = !self.outbox_page(None, 1)?.is_empty();
            return Ok(ExportReportsPage {
                reports: stored_rows,
                next_report_id: last_report_id,
                next_outbox_id: has_outbox.then_some(0),
                has_more: has_outbox,
            });
        }

        let mut outbox_rows = self.outbox_page(None, remaining.saturating_add(1))?;
        let has_more = outbox_rows.len() > remaining;
        outbox_rows.truncate(remaining);
        let next_outbox_id = has_more.then(|| outbox_rows.last().map(|e| e.id)).flatten();
        // Export every distinct stored and outbox row without lossy key-only deduplication so
        // differing payloads sharing (machine, delivery_id) across targets or tables are never
        // silently dropped; identical replays remain idempotent on import while differing payloads
        // surface explicit DeliveryConflict errors.
        for entry in outbox_rows {
            stored_rows.push(entry.into_exported());
        }
        Ok(ExportReportsPage {
            reports: stored_rows,
            next_report_id: last_report_id,
            next_outbox_id,
            has_more,
        })
    }

    /// Settle reports a crash left `received`, and held reports a cap may now let through.
    ///
    /// One call takes at most [`MAX_HELD_PER_PASS`] of each. Successive calls go around all of
    /// them, oldest first, so reports that stay held never keep later ones waiting. A report
    /// that cannot be settled does not stop the others of its pass.
    ///
    /// # Errors
    /// [`FeedbackStoreError::Invalid`] for an invalid policy, the first report's error when a
    /// report cannot be settled, or a database error.
    pub fn settle_received(
        &self,
        policy: &ReportPolicy,
        now_ms: u64,
    ) -> Result<Vec<ReportReceipt>, FeedbackStoreError> {
        policy.validate()?;
        let mut receipts = Vec::new();
        let mut failure = None;
        for (state, cursor) in [
            (ReportState::Received, CURSOR_RECEIVED),
            (ReportState::Held, CURSOR_HELD),
        ] {
            for id in self.next_to_settle(state, cursor)? {
                match self.settle(id, policy, now_ms) {
                    Ok(receipt) => receipts.push(receipt),
                    // The store itself failed; the other reports would fail too.
                    Err(error @ FeedbackStoreError::Database(_)) => return Err(error),
                    Err(error) => {
                        failure.get_or_insert(error);
                    }
                }
            }
        }
        failure.map_or(Ok(receipts), Err)
    }

    /// The next reports in `state` to settle, oldest first after the report `cursor` stopped at
    /// and then around from the oldest. Moves the cursor before any of them is settled, so a
    /// report that fails or stays held is passed by the next call.
    fn next_to_settle(
        &self,
        state: ReportState,
        cursor: &str,
    ) -> Result<Vec<ReportId>, FeedbackStoreError> {
        block_on(async {
            let tx = self
                .database
                .begin_transaction_with_mode(TransactionMode::Immediate)
                .await?;
            let after = counter(&*tx, cursor).await?;
            let select = || {
                tx.select(REPORTS)
                    .columns(&["id"])
                    .where_eq("state", state.as_str())
                    .sort("id", SortDirection::Asc)
            };
            let mut rows = select()
                .where_gt("id", int(after)?)
                .limit(MAX_HELD_PER_PASS)
                .execute(&*tx)
                .await?;
            if rows.len() < MAX_HELD_PER_PASS {
                rows.extend(
                    select()
                        .where_lte("id", int(after)?)
                        .limit(MAX_HELD_PER_PASS - rows.len())
                        .execute(&*tx)
                        .await?,
                );
            }
            let ids = rows
                .iter()
                .map(|row| unsigned(row, "id").map(ReportId))
                .collect::<Result<Vec<_>, FeedbackStoreError>>()?;
            if let Some(last) = ids.last() {
                set_counter(&*tx, cursor, last.0).await?;
            }
            tx.commit().await?;
            Ok(ids)
        })
    }

    /// Settle one received or held report with the deterministic filter.
    fn settle(
        &self,
        id: ReportId,
        policy: &ReportPolicy,
        now_ms: u64,
    ) -> Result<ReportReceipt, FeedbackStoreError> {
        block_on(async {
            let tx = self
                .database
                .begin_transaction_with_mode(TransactionMode::Immediate)
                .await?;
            let row = read_report(&*tx, id).await?;
            if !matches!(row.stored.state, ReportState::Received | ReportState::Held) {
                tx.commit().await?;
                return receipt(&*self.database, &row.stored).await;
            }
            let decision = decide(&*tx, &row, policy, now_ms).await?;
            apply(&*tx, &row, decision, policy, now_ms).await?;
            let settled = read_report(&*tx, id).await?;
            tx.commit().await?;
            receipt(&*self.database, &settled.stored).await
        })
    }

    /// Stored reports, newest first.
    ///
    /// # Errors
    /// [`FeedbackStoreError::Invalid`] for a bad limit, or a database error.
    pub fn reports(&self, query: &ReportQuery) -> Result<Vec<StoredReport>, FeedbackStoreError> {
        query.validate()?;
        block_on(async {
            let mut select = self
                .database
                .select(REPORTS)
                .sort("id", SortDirection::Desc)
                .limit(query.limit);
            if let Some(id) = query.id {
                select = select.where_eq("id", int(id.0)?);
            }
            if !query.states.is_empty() {
                let states: Vec<DatabaseValue> = query
                    .states
                    .iter()
                    .map(|state| DatabaseValue::from(state.as_str()))
                    .collect();
                select = select.filter(Box::new(where_in("state", states)));
            }
            if let Some(session) = &query.session_id {
                select = select.where_eq("session_id", session.as_str());
            }
            select
                .execute(&*self.database)
                .await?
                .iter()
                .map(|row| report_from_row(row).map(|row| row.stored))
                .collect()
        })
    }

    /// Read one stored report.
    ///
    /// # Errors
    /// [`FeedbackStoreError::ReportNotFound`] for an unknown id, or a database error.
    pub fn stored_report(&self, id: ReportId) -> Result<StoredReport, FeedbackStoreError> {
        block_on(async { read_report(&*self.database, id).await.map(|row| row.stored) })
    }

    /// Settled reports whose session has not been told what became of them, oldest first, scoped
    /// strictly to `query.session_authority`.
    ///
    /// Filtering runs in SQL before the batch limit so notices for other machines or stores never
    /// crowd out this store's bounded reads. Legacy/unknown (`NULL`) authority notices never match
    /// an authority-scoped query (fail closed).
    ///
    /// # Errors
    /// [`FeedbackStoreError::Invalid`] for a bad limit or authority, or a database error.
    pub fn pending_notices(
        &self,
        query: &NoticeQuery,
    ) -> Result<Vec<ReportNotice>, FeedbackStoreError> {
        query.validate()?;
        block_on(async {
            let mut select = self
                .database
                .select(REPORTS)
                .where_eq("notice", NOTICE_PENDING);
            select = match query.session_authority.as_deref() {
                Some(authority) => select.where_eq("session_authority", authority),
                None => select.where_eq("session_authority", DatabaseValue::Null),
            };
            let rows = select
                .sort("id", SortDirection::Asc)
                .limit(query.limit)
                .execute(&*self.database)
                .await?;
            let mut notices = Vec::new();
            for row in &rows {
                let row = report_from_row(row)?;
                let (Some(session_id), Some(item)) =
                    (row.stored.reporter.session_id.clone(), row.stored.item)
                else {
                    continue;
                };
                let headline = headline(&*self.database, item).await?;
                let text = match row.stored.state {
                    ReportState::Filed => format!("Filed {item}: {headline}"),
                    _ => format!("+1 on {item}: {headline}"),
                };
                notices.push(ReportNotice {
                    report: row.stored.id,
                    session_id,
                    machine: row.stored.reporter.machine.clone(),
                    session_authority: row.session_authority,
                    text,
                });
            }
            Ok(notices)
        })
    }

    /// Mark notices shown, or given up on, verifying every targeted report belongs to
    /// `request.session_authority`.
    ///
    /// # Errors
    /// * [`FeedbackStoreError::Forbidden`] if any targeted report belongs to a different or
    ///   unknown session store authority.
    /// * [`FeedbackStoreError::Invalid`] for a malformed authority, or a database error.
    pub fn notices_shown(&self, request: &NoticesShownRequest) -> Result<(), FeedbackStoreError> {
        request.validate()?;
        if request.reports.is_empty() {
            return Ok(());
        }
        block_on(async {
            let ids = request
                .reports
                .iter()
                .map(|id| int(id.0))
                .collect::<Result<Vec<_>, _>>()?;
            let tx = self
                .database
                .begin_transaction_with_mode(TransactionMode::Immediate)
                .await?;
            let existing = tx
                .select(REPORTS)
                .columns(&["id", "session_authority"])
                .filter(Box::new(where_in("id", ids.clone())))
                .execute(&*tx)
                .await?;
            for row in &existing {
                let owner_authority = optional_text(row, "session_authority")?;
                if owner_authority != request.session_authority {
                    tx.rollback().await?;
                    return Err(FeedbackStoreError::Forbidden(
                        "cannot acknowledge report notices owned by another session store",
                    ));
                }
            }
            let mut update = tx.update(REPORTS).filter(Box::new(where_in("id", ids)));
            update = match request.session_authority.as_deref() {
                Some(authority) => update.where_eq("session_authority", authority),
                None => update.where_eq("session_authority", DatabaseValue::Null),
            };
            update.value("notice", NOTICE_SHOWN).execute(&*tx).await?;
            tx.commit().await?;
            Ok(())
        })
    }

    /// How reports were settled, and what deduplication cost.
    ///
    /// [`FeedbackStats::policy_problems`] is always empty, since the store does not read the
    /// configuration.
    ///
    /// # Errors
    /// A database error.
    pub fn stats(&self) -> Result<FeedbackStats, FeedbackStoreError> {
        block_on(async {
            let db = &*self.database;
            let reports = |state: Option<ReportState>, decided: Option<DecidedBy>| {
                let mut select = db
                    .select(REPORTS)
                    .project_as(switchy_database::query::count_all(), "n");
                if let Some(state) = state {
                    select = select.where_eq("state", state.as_str());
                }
                if let Some(decided) = decided {
                    select = select.where_eq("decided_by", decided.as_str());
                }
                select
            };
            let mut automatic = 0;
            let mut automatic_detached = 0;
            for matcher in [Matcher::Fingerprint, Matcher::Alias, Matcher::Similarity] {
                let select = db
                    .select(OCCURRENCES)
                    .project_as(switchy_database::query::count_all(), "n")
                    .where_eq("matcher", matcher.as_str());
                automatic += count(db, select).await?;
                let select = db
                    .select(OCCURRENCES)
                    .project_as(switchy_database::query::count_all(), "n")
                    .where_eq("matcher", matcher.as_str())
                    .where_not_eq("detached_at_ms", DatabaseValue::Null);
                automatic_detached += count(db, select).await?;
            }
            Ok(FeedbackStats {
                reports: count(db, reports(None, None)).await?,
                filter_attached: count(
                    db,
                    reports(Some(ReportState::Attached), Some(DecidedBy::Filter)),
                )
                .await?,
                filter_filed: count(
                    db,
                    reports(Some(ReportState::Filed), Some(DecidedBy::Filter)),
                )
                .await?,
                llm_decided: count(db, reports(None, Some(DecidedBy::Llm))).await?,
                llm_attached: count(
                    db,
                    reports(Some(ReportState::Attached), Some(DecidedBy::Llm)),
                )
                .await?,
                manual: count(db, reports(None, Some(DecidedBy::Manual))).await?,
                pending: count(db, reports(Some(ReportState::Pending), None)).await?
                    + count(db, reports(Some(ReportState::Received), None)).await?,
                held: count(db, reports(Some(ReportState::Held), None)).await?,
                automatic_attaches: automatic,
                automatic_detached,
                merges: count(
                    db,
                    db.select(MERGES)
                        .project_as(switchy_database::query::count_all(), "n"),
                )
                .await?,
                merges_undone: count(
                    db,
                    db.select(MERGES)
                        .project_as(switchy_database::query::count_all(), "n")
                        .where_not_eq("undone_at_ms", DatabaseValue::Null),
                )
                .await?,
                llm_turns: counter(db, COUNTER_LLM_TURNS).await?,
                llm_tokens: counter(db, COUNTER_LLM_TOKENS).await?,
                audits: count(
                    db,
                    db.select(REPORTS)
                        .project_as(switchy_database::query::count_all(), "n")
                        .where_not_eq("audit_verdict", DatabaseValue::Null),
                )
                .await?,
                audit_disagreements: count(
                    db,
                    db.select(REPORTS)
                        .project_as(switchy_database::query::count_all(), "n")
                        .where_eq("audit_verdict", "disagree"),
                )
                .await?,
                // The store does not read the configuration; its caller adds what is wrong there.
                policy_problems: Vec::new(),
            })
        })
    }
}

async fn count(
    db: &dyn Database,
    select: switchy_database::query::SelectQuery<'_>,
) -> Result<u64, FeedbackStoreError> {
    Ok(select
        .execute_first(db)
        .await?
        .and_then(|row| row.get("n")?.as_i64())
        .and_then(|n| u64::try_from(n).ok())
        .unwrap_or(0))
}

/// Counter of intake turns spent deciding reports.
pub(crate) const COUNTER_LLM_TURNS: &str = "llm_turns";
/// Counter of tokens those turns used.
pub(crate) const COUNTER_LLM_TOKENS: &str = "llm_tokens";
/// The received report the last settling pass stopped at.
const CURSOR_RECEIVED: &str = "settle_cursor_received";
/// The held report the last settling pass stopped at.
const CURSOR_HELD: &str = "settle_cursor_held";

/// Add `by` to a counter inside `db`'s transaction.
pub(crate) async fn bump(db: &dyn Database, name: &str, by: u64) -> Result<(), FeedbackStoreError> {
    let current = counter(db, name).await?;
    set_counter(db, name, current.saturating_add(by)).await
}

async fn set_counter(db: &dyn Database, name: &str, value: u64) -> Result<(), FeedbackStoreError> {
    db.insert(COUNTERS)
        .value("name", name)
        .value("value", 0)
        .or_ignore()
        .execute_count(db)
        .await?;
    db.update(COUNTERS)
        .where_eq("name", name)
        .value("value", int(value)?)
        .execute(db)
        .await?;
    Ok(())
}

async fn counter(db: &dyn Database, name: &str) -> Result<u64, FeedbackStoreError> {
    db.select(COUNTERS)
        .where_eq("name", name)
        .execute_first(db)
        .await?
        .map_or(Ok(0), |row| unsigned(&row, "value"))
}

/// The lookup key of a report's shape: its canonical fingerprint and key-entity signature.
pub(crate) fn shape(fingerprint: Option<&Fingerprint>, features: &dedup::Features) -> String {
    format!(
        "{}|{}",
        fingerprint.map_or_else(|| "-".to_owned(), ToString::to_string),
        features.entity_signature()
    )
}

/// What the filter, or the session's earlier reports, make of a report.
pub(crate) enum Settlement {
    /// Attach to an item.
    Attach(Scored),
    /// File as a new item.
    New(Option<Scored>),
    /// Queue for the intake agent with this shortlist.
    Review(Vec<Scored>),
}

async fn decide(
    db: &dyn Database,
    row: &ReportRow,
    policy: &ReportPolicy,
    now_ms: u64,
) -> Result<Settlement, FeedbackStoreError> {
    if let Some(item) = same_session_item(db, row).await? {
        return Ok(Settlement::Attach(Scored {
            id: item,
            score_permille: 1000,
            matcher: Matcher::Fingerprint,
            signals: vec!["same_session".into()],
        }));
    }
    Ok(
        match filter(db, row, &BTreeSet::new(), policy, now_ms).await? {
            Outcome::Attach(scored) => Settlement::Attach(scored),
            Outcome::New(best) => Settlement::New(best),
            Outcome::Review(shortlist) => Settlement::Review(shortlist),
        },
    )
}

/// Run the deterministic filter for `row`, never matching `exclude`.
pub(crate) async fn filter(
    db: &dyn Database,
    row: &ReportRow,
    exclude: &BTreeSet<FeedbackId>,
    policy: &ReportPolicy,
    now_ms: u64,
) -> Result<Outcome, FeedbackStoreError> {
    let report = &row.stored;
    let features = dedup::report_features(&report.report, report.fingerprint.clone());
    let mut learned = Learned::default();
    for alias in db
        .select(ALIASES)
        .where_eq("shape", row.shape.as_str())
        .execute(db)
        .await?
    {
        learned
            .aliases
            .insert(survivor(db, FeedbackId(unsigned(&alias, "item_id")?)).await?);
    }
    for pair in db
        .select(DISTINCT)
        .where_eq("shape", row.shape.as_str())
        .execute(db)
        .await?
    {
        learned
            .distinct
            .insert(FeedbackId(unsigned(&pair, "item_id")?));
    }
    learned.distinct.extend(exclude.iter().copied());
    learned.aliases.retain(|id| !learned.distinct.contains(id));
    let candidates = candidates(db, &report.report.app).await?;
    Ok(dedup::decide(
        &features,
        &candidates,
        &learned,
        policy,
        now_ms,
    ))
}

/// An item this session already reported this problem on, by an earlier report of the same
/// shape, so a repeat raises that occurrence's count instead of filing again.
async fn same_session_item(
    db: &dyn Database,
    row: &ReportRow,
) -> Result<Option<FeedbackId>, FeedbackStoreError> {
    let Some(session) = row.stored.reporter.session_id.as_deref() else {
        return Ok(None);
    };
    let states: Vec<DatabaseValue> = [ReportState::Attached, ReportState::Filed]
        .into_iter()
        .map(|state| DatabaseValue::from(state.as_str()))
        .collect();
    let select = filter_machine(
        db.select(REPORTS)
            .where_eq("session_id", session)
            .where_eq("shape", row.shape.as_str())
            .filter(Box::new(where_in("state", states)))
            .where_lt("id", int(row.stored.id.0)?),
        row.stored.reporter.machine.as_deref(),
    );
    let earlier = select
        .sort("id", SortDirection::Desc)
        .limit(1)
        .execute_first(db)
        .await?;
    let Some(earlier) = earlier else {
        return Ok(None);
    };
    match optional_unsigned(&earlier, "item_id")? {
        Some(item) => Ok(Some(survivor(db, FeedbackId(item)).await?)),
        None => Ok(None),
    }
}

/// Settle `row` as `settlement` decided, inside `db`'s transaction.
async fn apply(
    db: &dyn Database,
    row: &ReportRow,
    settlement: Settlement,
    policy: &ReportPolicy,
    now_ms: u64,
) -> Result<(), FeedbackStoreError> {
    match settlement {
        Settlement::Attach(scored) => {
            let item = attach(db, row, &scored, now_ms).await?;
            settled(
                db,
                row.stored.id,
                ReportState::Attached,
                item,
                DecidedBy::Filter,
                &scored,
                now_ms,
            )
            .await?;
            if audit_sampled(row.stored.id, policy) {
                let (generation, uncounted) = row.new_review();
                db.update(REPORTS)
                    .where_eq("id", int(row.stored.id.0)?)
                    .value("queue", queue::AUDIT)
                    .value("shortlist_json", json(&[scored_json(&scored)])?)
                    .value("generation", int(generation)?)
                    .value("uncounted", int(uncounted)?)
                    .value("attempts", 0)
                    .value("next_attempt_at_ms", int(now_ms)?)
                    .execute(db)
                    .await?;
            }
        }
        Settlement::New(best) => {
            let scored = best.unwrap_or_else(|| Scored {
                id: FeedbackId(0),
                score_permille: 0,
                matcher: Matcher::Origin,
                signals: vec!["no_candidate".into()],
            });
            file_or_hold(db, row, DecidedBy::Filter, &scored, &[], policy, now_ms).await?;
        }
        Settlement::Review(shortlist) => {
            let best = shortlist.first().map_or(0, |scored| scored.score_permille);
            let shortlist: Vec<_> = shortlist.iter().map(scored_json).collect();
            let (generation, uncounted) = row.new_review();
            db.update(REPORTS)
                .where_eq("id", int(row.stored.id.0)?)
                .value("state", ReportState::Pending.as_str())
                .value("score_permille", i64::from(best))
                .value("queue", queue::REVIEW)
                .value("shortlist_json", json(&shortlist)?)
                .value("generation", int(generation)?)
                .value("uncounted", int(uncounted)?)
                .value("attempts", 0)
                .value("next_attempt_at_ms", int(now_ms)?)
                .value("held_reason", DatabaseValue::Null)
                .execute(db)
                .await?;
        }
    }
    Ok(())
}

/// File `row` as a new item unless a cap holds it. Links it `related` to `related`.
pub(crate) async fn file_or_hold(
    db: &dyn Database,
    row: &ReportRow,
    decided_by: DecidedBy,
    scored: &Scored,
    related: &[FeedbackId],
    policy: &ReportPolicy,
    now_ms: u64,
) -> Result<Option<FeedbackId>, FeedbackStoreError> {
    if let Some(reason) = cap_reached(db, &row.stored.reporter, policy, now_ms).await? {
        db.update(REPORTS)
            .where_eq("id", int(row.stored.id.0)?)
            .value("state", ReportState::Held.as_str())
            .value("held_reason", reason)
            .value("queue", DatabaseValue::Null)
            .execute(db)
            .await?;
        return Ok(None);
    }
    let item = file_new(db, row, now_ms).await?;
    for target in related {
        let target = survivor(db, *target).await?;
        if target == item {
            continue;
        }
        let inserted = db
            .insert("feedback_links")
            .value("from_id", int(item.0)?)
            .value("to_id", int(target.0)?)
            .value("kind", "related")
            .or_ignore()
            .execute_count(db)
            .await?;
        if inserted > 0 {
            log(
                db,
                item,
                Actor::Agent,
                &FeedbackChange::Linked {
                    kind: bcode_feedback_models::LinkKind::Related,
                    target,
                },
                now_ms,
            )
            .await?;
        }
    }
    settled(
        db,
        row.stored.id,
        ReportState::Filed,
        item,
        decided_by,
        scored,
        now_ms,
    )
    .await?;
    Ok(Some(item))
}

/// Why a new item from `reporter` would exceed a cap, if it would.
///
/// `max_new_per_session` counts per `(machine, session_id)` and `max_new_per_day` counts across
/// all sessions and all machines together.
async fn cap_reached(
    db: &dyn Database,
    reporter: &Reporter,
    policy: &ReportPolicy,
    now_ms: u64,
) -> Result<Option<String>, FeedbackStoreError> {
    if let Some(session) = &reporter.session_id {
        let select = filter_machine(
            db.select(REPORTS)
                .project_as(switchy_database::query::count_all(), "n")
                .where_eq("session_id", session.as_str())
                .where_eq("state", ReportState::Filed.as_str()),
            reporter.machine.as_deref(),
        );
        let filed = select
            .execute_first(db)
            .await?
            .and_then(|row| row.get("n")?.as_i64())
            .unwrap_or(0);
        if filed >= i64::from(policy.max_new_per_session) {
            return Ok(Some(format!(
                "this session already filed {filed} new items (max_new_per_session)"
            )));
        }
    }
    let filed_today = db
        .select(REPORTS)
        .project_as(switchy_database::query::count_all(), "n")
        .where_eq("state", ReportState::Filed.as_str())
        .where_gte("settled_at_ms", int(now_ms.saturating_sub(DAY_MS))?)
        .execute_first(db)
        .await?
        .and_then(|row| row.get("n")?.as_i64())
        .unwrap_or(0);
    if filed_today >= i64::from(policy.max_new_per_day) {
        return Ok(Some(format!(
            "reports filed {filed_today} new items in the last day (max_new_per_day)"
        )));
    }
    Ok(None)
}

/// Create the item a report describes, with the report as its first occurrence.
///
/// The item carries the report's title and summary as provisional triage and is not queued for
/// routine triage; a person asks for triage when they want it.
async fn file_new(
    db: &dyn Database,
    row: &ReportRow,
    now_ms: u64,
) -> Result<FeedbackId, FeedbackStoreError> {
    let report = &row.stored.report;
    let triage = Triage {
        title: report.title.clone(),
        summary: Some(clip(&report.what_happened, MAX_NOTE_BYTES)),
        ..Triage::default()
    };
    let inserted = db
        .insert("feedback_items")
        .value("app", report.app.as_str())
        .value(
            "text",
            clip(&report.item_text(), bcode_feedback_models::MAX_TEXT_BYTES),
        )
        .value("created_at_ms", int(now_ms)?)
        .value("updated_at_ms", int(now_ms)?)
        .value("triage_state", "pending")
        .value("triage_json", json(&triage)?)
        .value("status", FeedbackStatus::Open.as_str())
        .value("reporter_json", json(&row.stored.reporter)?)
        .value(
            "fingerprint",
            row.stored
                .fingerprint
                .as_ref()
                .map_or(DatabaseValue::Null, |fingerprint| {
                    fingerprint.to_string().into()
                }),
        )
        .value("occurrence_count", 0)
        .value("session_count", 0)
        .execute(db)
        .await?;
    let item = FeedbackId(unsigned(&inserted, "id")?);
    if let Some(area) = &report.area {
        db.insert("feedback_facets")
            .value("item_id", int(item.0)?)
            .value("key", AREA_FACET)
            .value(
                "value",
                clip(area, bcode_feedback_models::MAX_FACET_VALUE_BYTES),
            )
            .value("sensitive", 0)
            .execute(db)
            .await?;
    }
    log(
        db,
        item,
        Actor::Agent,
        &FeedbackChange::Filed {
            report: row.stored.id,
            reporter: row.stored.reporter.kind,
        },
        now_ms,
    )
    .await?;
    let origin = Scored {
        id: item,
        score_permille: 1000,
        matcher: Matcher::Origin,
        signals: Vec::new(),
    };
    insert_occurrence(db, item, row, &origin, now_ms).await?;
    Ok(item)
}

/// Record `row` as an occurrence of `scored.id` (or the item that absorbed it), handling a
/// repeat within the session and a recurrence of a resolved item. Returns the item.
pub(crate) async fn attach(
    db: &dyn Database,
    row: &ReportRow,
    scored: &Scored,
    now_ms: u64,
) -> Result<FeedbackId, FeedbackStoreError> {
    let item = survivor(db, scored.id).await?;
    let current = item_status(db, item).await?;
    let existing = match &row.stored.reporter.session_id {
        Some(session) => {
            filter_machine(
                db.select(OCCURRENCES)
                    .where_eq("item_id", int(item.0)?)
                    .where_eq("session_id", session.as_str())
                    .where_eq("detached_at_ms", DatabaseValue::Null),
                row.stored.reporter.machine.as_deref(),
            )
            .sort("id", SortDirection::Desc)
            .limit(1)
            .execute_first(db)
            .await?
        }
        None => None,
    };
    let event_at_ms = row.stored.at_ms.min(now_ms);
    if let Some(existing) = existing {
        let occurrence = unsigned(&existing, "id")?;
        let mut update = db
            .update(OCCURRENCES)
            .where_eq("id", int(occurrence)?)
            .value(
                "repeat_count",
                int(unsigned(&existing, "repeat_count")? + 1)?,
            )
            .value(
                "last_at_ms",
                int(unsigned(&existing, "last_at_ms")?.max(event_at_ms))?,
            );
        if optional_text(&existing, "transcript_text")?.is_none()
            && let Some(transcript) = &row.transcript
        {
            update = update
                .value("transcript_text", transcript.text.as_str())
                .value("transcript_truncated", i64::from(transcript.truncated))
                .value(
                    "transcript_events",
                    transcript
                        .events
                        .map_or(DatabaseValue::Null, |events| i64::from(events).into()),
                );
        }
        update.execute(db).await?;
        log(
            db,
            item,
            Actor::Agent,
            &FeedbackChange::Occurred {
                occurrence,
                report: Some(row.stored.id),
                matcher: scored.matcher,
                score_permille: scored.score_permille,
                signals: scored.signals.clone(),
                repeat: true,
            },
            now_ms,
        )
        .await?;
        bump_summary(db, item, false, event_at_ms, now_ms).await?;
    } else {
        let scored = Scored {
            id: item,
            ..scored.clone()
        };
        insert_occurrence(db, item, row, &scored, now_ms).await?;
    }
    recurred(db, item, current, row.stored.id, now_ms).await?;
    Ok(item)
}

/// Insert a new occurrence and log it.
async fn insert_occurrence(
    db: &dyn Database,
    item: FeedbackId,
    row: &ReportRow,
    scored: &Scored,
    now_ms: u64,
) -> Result<(), FeedbackStoreError> {
    let report = &row.stored;
    let event_at_ms = report.at_ms.min(now_ms);
    let inserted = db
        .insert(OCCURRENCES)
        .value("item_id", int(item.0)?)
        .value("report_id", int(report.id.0)?)
        .value(
            "session_id",
            report
                .reporter
                .session_id
                .as_deref()
                .map_or(DatabaseValue::Null, DatabaseValue::from),
        )
        .value(
            "machine",
            report
                .reporter
                .machine
                .as_deref()
                .map_or(DatabaseValue::Null, DatabaseValue::from),
        )
        .value("reporter_json", json(&report.reporter)?)
        .value("app", report.report.app.as_str())
        .value("at_ms", int(event_at_ms)?)
        .value("last_at_ms", int(event_at_ms)?)
        .value("repeat_count", 1)
        .value("context", report.report.title.as_str())
        .value(
            "evidence",
            report
                .report
                .evidence
                .as_deref()
                .map_or(DatabaseValue::Null, DatabaseValue::from),
        )
        .value("matcher", scored.matcher.as_str())
        .value("score_permille", i64::from(scored.score_permille))
        .value("signals_json", json(&scored.signals)?)
        .value(
            "transcript_text",
            row.transcript
                .as_ref()
                .map_or(DatabaseValue::Null, |t| t.text.as_str().into()),
        )
        .value(
            "transcript_truncated",
            row.transcript
                .as_ref()
                .map_or(DatabaseValue::Null, |t| i64::from(t.truncated).into()),
        )
        .value(
            "transcript_events",
            row.transcript
                .as_ref()
                .and_then(|t| t.events)
                .map_or(DatabaseValue::Null, |events| i64::from(events).into()),
        )
        .execute(db)
        .await?;
    let occurrence = unsigned(&inserted, "id")?;
    log(
        db,
        item,
        Actor::Agent,
        &FeedbackChange::Occurred {
            occurrence,
            report: Some(report.id),
            matcher: scored.matcher,
            score_permille: scored.score_permille,
            signals: scored.signals.clone(),
            repeat: false,
        },
        now_ms,
    )
    .await?;
    bump_summary(db, item, true, event_at_ms, now_ms).await
}

/// A report recurred on `item`: reopen an agent's resolution, or flag a person's verification
/// as a suspected regression for them to decide.
async fn recurred(
    db: &dyn Database,
    item: FeedbackId,
    status: FeedbackStatus,
    report: ReportId,
    now_ms: u64,
) -> Result<(), FeedbackStoreError> {
    match status {
        FeedbackStatus::AgentResolved => {
            let note = format!("recurred ({report})");
            let change = StatusChange {
                by: Actor::Agent,
                at_ms: now_ms,
                note: Some(note.clone()),
                session_id: None,
                commits: Vec::new(),
            };
            db.update("feedback_items")
                .where_eq("id", int(item.0)?)
                .where_eq("status", FeedbackStatus::AgentResolved.as_str())
                .value("status", FeedbackStatus::Open.as_str())
                .value("status_change_json", json(&change)?)
                .execute(db)
                .await?;
            log(
                db,
                item,
                Actor::Agent,
                &FeedbackChange::StatusChanged {
                    from: FeedbackStatus::AgentResolved,
                    to: FeedbackStatus::Open,
                    note: Some(note),
                },
                now_ms,
            )
            .await
        }
        FeedbackStatus::Verified => {
            let flagged = db
                .update("feedback_items")
                .where_eq("id", int(item.0)?)
                .where_eq("suspected_regression", DatabaseValue::Null)
                .value("suspected_regression", 1)
                .execute(db)
                .await?;
            if flagged.is_empty() {
                return Ok(());
            }
            log(
                db,
                item,
                Actor::Agent,
                &FeedbackChange::RegressionSuspected {
                    report: Some(report),
                },
                now_ms,
            )
            .await
        }
        _ => Ok(()),
    }
}

/// Raise an item's counts for one more report; `new_session` when it is a new occurrence.
async fn bump_summary(
    db: &dyn Database,
    item: FeedbackId,
    new_session: bool,
    event_at_ms: u64,
    now_ms: u64,
) -> Result<(), FeedbackStoreError> {
    let row = db
        .select("feedback_items")
        .where_eq("id", int(item.0)?)
        .execute_first(db)
        .await?
        .ok_or(FeedbackStoreError::NotFound(item))?;
    let count = optional_unsigned(&row, "occurrence_count")?.unwrap_or(0) + 1;
    let sessions = optional_unsigned(&row, "session_count")?.unwrap_or(0) + u64::from(new_session);
    let first = optional_unsigned(&row, "first_seen_ms")?
        .map_or(event_at_ms, |existing| existing.min(event_at_ms));
    let last = optional_unsigned(&row, "last_seen_ms")?
        .map_or(event_at_ms, |existing| existing.max(event_at_ms));
    db.update("feedback_items")
        .where_eq("id", int(item.0)?)
        .value("occurrence_count", int(count)?)
        .value("session_count", int(sessions)?)
        .value("first_seen_ms", int(first)?)
        .value("last_seen_ms", int(last)?)
        .value("updated_at_ms", int(now_ms)?)
        .execute(db)
        .await?;
    Ok(())
}

/// Recompute an item's counts from its attached occurrences, after occurrences moved or were
/// detached.
pub(crate) async fn recount(db: &dyn Database, item: FeedbackId) -> Result<(), FeedbackStoreError> {
    let rows = db
        .select(OCCURRENCES)
        .where_eq("item_id", int(item.0)?)
        .where_eq("detached_at_ms", DatabaseValue::Null)
        .execute(db)
        .await?;
    let mut count = 0u64;
    let mut sessions = BTreeSet::new();
    let mut anonymous = 0u64;
    let mut first: Option<u64> = None;
    let mut last: Option<u64> = None;
    for row in &rows {
        count += unsigned(row, "repeat_count")?;
        let machine = optional_text(row, "machine")?;
        match optional_text(row, "session_id")? {
            Some(session) => {
                sessions.insert((machine, session));
            }
            None => anonymous += 1,
        }
        let at = unsigned(row, "at_ms")?;
        let last_at = unsigned(row, "last_at_ms")?;
        first = Some(first.map_or(at, |first| first.min(at)));
        last = Some(last.map_or(last_at, |last| last.max(last_at)));
    }
    let optional = |value: Option<u64>| value.map_or(Ok(DatabaseValue::Null), int);
    db.update("feedback_items")
        .where_eq("id", int(item.0)?)
        .value("occurrence_count", int(count)?)
        .value(
            "session_count",
            int(u64::try_from(sessions.len()).unwrap_or(u64::MAX) + anonymous)?,
        )
        .value("first_seen_ms", optional(first)?)
        .value("last_seen_ms", optional(last)?)
        .execute(db)
        .await?;
    Ok(())
}

/// Record how a report was settled and queue the notice for its session.
pub(crate) async fn settled(
    db: &dyn Database,
    report: ReportId,
    state: ReportState,
    item: FeedbackId,
    decided_by: DecidedBy,
    scored: &Scored,
    now_ms: u64,
) -> Result<(), FeedbackStoreError> {
    let row = read_report(db, report).await?;
    // A session hears once per problem: a repeat on an item it already reported is silent.
    let repeat = match &row.stored.reporter.session_id {
        Some(session) => {
            let states: Vec<DatabaseValue> = [ReportState::Attached, ReportState::Filed]
                .into_iter()
                .map(|state| DatabaseValue::from(state.as_str()))
                .collect();
            filter_machine(
                db.select(REPORTS)
                    .columns(&["id"])
                    .where_eq("session_id", session.as_str())
                    .where_eq("item_id", int(item.0)?)
                    .filter(Box::new(where_in("state", states)))
                    .where_lt("id", int(report.0)?),
                row.stored.reporter.machine.as_deref(),
            )
            .limit(1)
            .execute_first(db)
            .await?
            .is_some()
        }
        None => true,
    };
    let notice = if repeat {
        DatabaseValue::Null
    } else {
        DatabaseValue::from(NOTICE_PENDING)
    };
    db.update(REPORTS)
        .where_eq("id", int(report.0)?)
        .value("state", state.as_str())
        .value("item_id", int(item.0)?)
        .value("decided_by", decided_by.as_str())
        .value("score_permille", i64::from(scored.score_permille))
        .value("signals_json", json(&scored.signals)?)
        .value("held_reason", DatabaseValue::Null)
        .value("settled_at_ms", int(now_ms)?)
        .value("notice", notice)
        .execute(db)
        .await?;
    Ok(())
}

/// Whether the filter's decision on `report` is spot-checked by the intake agent.
fn audit_sampled(report: ReportId, policy: &ReportPolicy) -> bool {
    if policy.audit_sample == 0 {
        return false;
    }
    // A fixed mix of the id, so the sample is stable and spread across ids.
    let mixed = report.0.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32;
    mixed % 1000 < u64::from(policy.audit_sample)
}

/// The item that absorbed `id` through merges, or `id` itself.
pub(crate) async fn survivor(
    db: &dyn Database,
    id: FeedbackId,
) -> Result<FeedbackId, FeedbackStoreError> {
    let mut current = id;
    // Merges never form a cycle; damaged data that does ends the walk.
    let mut seen = BTreeSet::new();
    while seen.insert(current) {
        let row = db
            .select("feedback_items")
            .columns(&["status", "merged_into"])
            .where_eq("id", int(current.0)?)
            .execute_first(db)
            .await?
            .ok_or(FeedbackStoreError::NotFound(current))?;
        match (
            FeedbackStatus::parse(&text(&row, "status")?),
            optional_unsigned(&row, "merged_into")?,
        ) {
            (FeedbackStatus::Merged, Some(next)) => current = FeedbackId(next),
            _ => return Ok(current),
        }
    }
    Ok(current)
}

async fn item_status(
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
    Ok(FeedbackStatus::parse(&text(&row, "status")?))
}

async fn headline(db: &dyn Database, item: FeedbackId) -> Result<String, FeedbackStoreError> {
    let row = db
        .select("feedback_items")
        .where_eq("id", int(item.0)?)
        .execute_first(db)
        .await?
        .ok_or(FeedbackStoreError::NotFound(item))?;
    let triage = optional_text(&row, "triage_json")?
        .and_then(|json| serde_json::from_str::<Triage>(&json).ok());
    Ok(headline_of(triage.as_ref(), &text(&row, "text")?).to_owned())
}

/// Items of `app` the report may duplicate, newest first, at most [`dedup::MAX_CANDIDATES`].
async fn candidates(db: &dyn Database, app: &str) -> Result<Vec<Candidate>, FeedbackStoreError> {
    let statuses: Vec<DatabaseValue> = [
        FeedbackStatus::Open,
        FeedbackStatus::AgentResolved,
        FeedbackStatus::Verified,
    ]
    .into_iter()
    .map(|status| DatabaseValue::from(status.as_str()))
    .collect();
    let rows = db
        .select("feedback_items")
        .where_eq("app", app)
        .filter(Box::new(where_in("status", statuses)))
        .sort("id", SortDirection::Desc)
        .limit(dedup::MAX_CANDIDATES)
        .execute(db)
        .await?;
    let areas = areas(db, &rows).await?;
    rows.iter()
        .map(|row| {
            let id = FeedbackId(unsigned(row, "id")?);
            let triage = optional_text(row, "triage_json")?
                .and_then(|json| serde_json::from_str::<Triage>(&json).ok());
            let item_text = text(row, "text")?;
            let fingerprint =
                optional_text(row, "fingerprint")?.and_then(|value| value.parse().ok());
            let last_active_ms = unsigned(row, "updated_at_ms")?
                .max(optional_unsigned(row, "last_seen_ms")?.unwrap_or(0));
            let mut features = dedup::item_features(
                app,
                &clip(&item_text, dedup::MAX_CANDIDATE_TEXT_BYTES),
                triage.as_ref().map(|triage| triage.title.as_str()),
                triage.as_ref().and_then(|triage| triage.summary.as_deref()),
                fingerprint,
            );
            features.area = areas.get(&id).cloned();
            Ok(Candidate {
                id,
                status: FeedbackStatus::parse(&text(row, "status")?),
                last_active_ms,
                features,
            })
        })
        .collect()
}

/// The normalized area of each item in `items` that has one: the `area` facet a report's area
/// is filed as, or a person set. A sensitive one is left out: likeness to it would hint at it.
async fn areas(
    db: &dyn Database,
    items: &[Row],
) -> Result<BTreeMap<FeedbackId, String>, FeedbackStoreError> {
    if items.is_empty() {
        return Ok(BTreeMap::new());
    }
    let ids = items
        .iter()
        .map(|row| unsigned(row, "id").and_then(int))
        .collect::<Result<Vec<_>, _>>()?;
    let mut areas = BTreeMap::new();
    for row in db
        .select("feedback_facets")
        .where_eq("key", AREA_FACET)
        .where_eq("sensitive", 0)
        .filter(Box::new(where_in("item_id", ids)))
        .execute(db)
        .await?
    {
        let area = dedup::normalize_area(&text(&row, "value")?);
        if !area.is_empty() {
            areas.insert(FeedbackId(unsigned(&row, "item_id")?), area);
        }
    }
    Ok(areas)
}

/// Canonical SHA-256 hex digest of a report's content (report body, reporter provenance, and
/// optional transcript) used to distinguish idempotent replay from conflicting duplicate
/// `delivery_id` reuse.
pub(crate) fn report_payload_hash(
    report: &AgentReport,
    reporter: &Reporter,
    transcript: Option<&OccurrenceTranscript>,
) -> String {
    let payload = serde_json::json!({
        "report": report,
        "reporter": {
            "kind": reporter.kind,
            "session_id": reporter.session_id,
            "model": reporter.model,
            "profile": reporter.profile,
            "app_version": reporter.app_version,
            "repository": reporter.repository,
        },
        "transcript": transcript.map(|t| serde_json::json!({
            "text": t.text,
            "truncated": t.truncated,
            "events": t.events,
        })),
    });
    let digest = Sha256::digest(payload.to_string().as_bytes());
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

pub(crate) async fn insert_report(
    db: &dyn Database,
    request: &ReportFeedbackRequest,
    fingerprint: Option<&Fingerprint>,
    shape: &str,
    payload_hash: &str,
    now_ms: u64,
) -> Result<ReportId, FeedbackStoreError> {
    let row = db
        .insert(REPORTS)
        .value("at_ms", int(now_ms)?)
        .value("app", request.report.app.as_str())
        .value(
            "session_id",
            request
                .reporter
                .session_id
                .as_deref()
                .map_or(DatabaseValue::Null, DatabaseValue::from),
        )
        .value(
            "machine",
            request
                .reporter
                .machine
                .as_deref()
                .map_or(DatabaseValue::Null, DatabaseValue::from),
        )
        .value(
            "session_authority",
            request
                .session_authority
                .as_deref()
                .map_or(DatabaseValue::Null, DatabaseValue::from),
        )
        .value(
            "delivery_id",
            request
                .delivery_id
                .as_deref()
                .map_or(DatabaseValue::Null, DatabaseValue::from),
        )
        .value("payload_hash", payload_hash)
        .value("reporter_json", json(&request.reporter)?)
        .value("report_json", json(&request.report)?)
        .value(
            "fingerprint",
            fingerprint.map_or(DatabaseValue::Null, |fingerprint| {
                fingerprint.to_string().into()
            }),
        )
        .value("shape", shape)
        .value("state", ReportState::Received.as_str())
        .value(
            "transcript_text",
            request
                .transcript
                .as_ref()
                .map_or(DatabaseValue::Null, |t| t.text.as_str().into()),
        )
        .value(
            "transcript_truncated",
            request
                .transcript
                .as_ref()
                .map_or(DatabaseValue::Null, |t| i64::from(t.truncated).into()),
        )
        .value(
            "transcript_events",
            request
                .transcript
                .as_ref()
                .and_then(|t| t.events)
                .map_or(DatabaseValue::Null, |events| i64::from(events).into()),
        )
        .execute(db)
        .await?;
    Ok(ReportId(unsigned(&row, "id")?))
}

async fn find_by_delivery_id(
    db: &dyn Database,
    machine: Option<&str>,
    delivery_id: &str,
) -> Result<Option<ReportRow>, FeedbackStoreError> {
    let row = filter_machine(
        db.select(REPORTS).where_eq("delivery_id", delivery_id),
        machine,
    )
    .sort("id", SortDirection::Asc)
    .limit(1)
    .execute_first(db)
    .await?;
    row.as_ref().map(report_from_row).transpose()
}

fn filter_machine<'a>(
    select: switchy_database::query::SelectQuery<'a>,
    machine: Option<&str>,
) -> switchy_database::query::SelectQuery<'a> {
    match machine {
        Some(machine) => select.where_eq("machine", machine),
        None => select.where_eq("machine", DatabaseValue::Null),
    }
}

fn transcript_from_row(row: &Row) -> Result<Option<OccurrenceTranscript>, FeedbackStoreError> {
    let Some(text) = optional_text(row, "transcript_text")? else {
        return Ok(None);
    };
    let truncated = optional_unsigned(row, "transcript_truncated")?.is_some_and(|v| v != 0);
    let events =
        optional_unsigned(row, "transcript_events")?.map(|v| u32::try_from(v).unwrap_or(u32::MAX));
    Ok(Some(OccurrenceTranscript::new(text, truncated, events)))
}

pub(crate) async fn read_report(
    db: &dyn Database,
    id: ReportId,
) -> Result<ReportRow, FeedbackStoreError> {
    let row = db
        .select(REPORTS)
        .where_eq("id", int(id.0)?)
        .execute_first(db)
        .await?
        .ok_or(FeedbackStoreError::ReportNotFound(id))?;
    report_from_row(&row)
}

pub(crate) fn report_from_row(row: &Row) -> Result<ReportRow, FeedbackStoreError> {
    let state = text(row, "state")?;
    let shortlist = optional_text(row, "shortlist_json")?
        .map(|json| decode::<Vec<ScoredJson>>(&json))
        .transpose()?
        .unwrap_or_default()
        .into_iter()
        .map(ScoredJson::into_scored)
        .collect();
    let transcript = transcript_from_row(row)?;
    let delivery_id = optional_text(row, "delivery_id")?;
    let payload_hash = optional_text(row, "payload_hash")?;
    let session_authority = optional_text(row, "session_authority")?;
    Ok(ReportRow {
        stored: StoredReport {
            id: ReportId(unsigned(row, "id")?),
            at_ms: unsigned(row, "at_ms")?,
            report: decode::<AgentReport>(&text(row, "report_json")?)?,
            reporter: decode::<Reporter>(&text(row, "reporter_json")?)?,
            fingerprint: optional_text(row, "fingerprint")?.and_then(|value| value.parse().ok()),
            state: ReportState::parse(&state)
                .ok_or_else(|| FeedbackStoreError::Corrupt(format!("report state {state:?}")))?,
            item: optional_unsigned(row, "item_id")?.map(FeedbackId),
            decided_by: optional_text(row, "decided_by")?
                .as_deref()
                .and_then(DecidedBy::parse),
            score_permille: optional_unsigned(row, "score_permille")?
                .map(|score| u16::try_from(score).unwrap_or(u16::MAX)),
            signals: optional_text(row, "signals_json")?
                .map(|json| decode::<Vec<String>>(&json))
                .transpose()?
                .unwrap_or_default(),
            held_reason: optional_text(row, "held_reason")?,
            last_error: optional_text(row, "last_error")?,
        },
        shape: optional_text(row, "shape")?.unwrap_or_default(),
        queue: optional_text(row, "queue")?,
        shortlist,
        generation: optional_unsigned(row, "generation")?,
        delivery_id,
        payload_hash,
        session_authority,
        transcript,
    })
}

async fn receipt(
    db: &dyn Database,
    report: &StoredReport,
) -> Result<ReportReceipt, FeedbackStoreError> {
    let message = match (report.state, report.item) {
        (ReportState::Attached, Some(item)) => {
            format!(
                "received as {}; +1 on {item}: {}",
                report.id,
                headline(db, item).await?
            )
        }
        (ReportState::Filed, Some(item)) => {
            format!("received as {}; filed as {item}", report.id)
        }
        (ReportState::Held, _) => format!(
            "received as {}; kept for later: {}",
            report.id,
            report
                .held_reason
                .as_deref()
                .unwrap_or("a cap on new items was reached")
        ),
        _ => format!(
            "received as {}; triage will file it or attach it to a known problem",
            report.id
        ),
    };
    Ok(ReportReceipt {
        report: report.id,
        state: report.state,
        item: report.item,
        message,
        replayed: false,
    })
}

/// Latest attached occurrences of an item, newest first.
pub(crate) async fn item_occurrences(
    db: &dyn Database,
    item: FeedbackId,
) -> Result<Vec<Occurrence>, FeedbackStoreError> {
    db.select(OCCURRENCES)
        .where_eq("item_id", int(item.0)?)
        .where_eq("detached_at_ms", DatabaseValue::Null)
        .sort("id", SortDirection::Desc)
        .limit(MAX_ITEM_OCCURRENCES)
        .execute(db)
        .await?
        .iter()
        .map(occurrence_from_row)
        .collect()
}

pub(crate) fn occurrence_from_row(row: &Row) -> Result<Occurrence, FeedbackStoreError> {
    let matcher = text(row, "matcher")?;
    let transcript_text = optional_text(row, "transcript_text")?;
    let has_transcript = transcript_text.is_some();
    let transcript_bytes = transcript_text
        .as_ref()
        .map(|text| u64::try_from(text.len()).unwrap_or(u64::MAX));
    let transcript_truncated =
        optional_unsigned(row, "transcript_truncated")?.is_some_and(|v| v != 0);
    Ok(Occurrence {
        id: unsigned(row, "id")?,
        report: optional_unsigned(row, "report_id")?.map(ReportId),
        reporter: decode(&text(row, "reporter_json")?)?,
        app: text(row, "app")?,
        at_ms: unsigned(row, "at_ms")?,
        last_at_ms: unsigned(row, "last_at_ms")?,
        repeat_count: u32::try_from(unsigned(row, "repeat_count")?).unwrap_or(u32::MAX),
        context: text(row, "context")?,
        evidence: optional_text(row, "evidence")?,
        matcher: Matcher::parse(&matcher)
            .ok_or_else(|| FeedbackStoreError::Corrupt(format!("matcher {matcher:?}")))?,
        score_permille: u16::try_from(unsigned(row, "score_permille")?).unwrap_or(u16::MAX),
        signals: optional_text(row, "signals_json")?
            .map(|json| decode::<Vec<String>>(&json))
            .transpose()?
            .unwrap_or_default(),
        moved_from: optional_unsigned(row, "moved_from")?.map(FeedbackId),
        has_transcript,
        transcript_bytes,
        transcript_truncated,
    })
}

/// A scored candidate as stored in a report's shortlist.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct ScoredJson {
    item: u64,
    score_permille: u16,
    matcher: Matcher,
    #[serde(default)]
    signals: Vec<String>,
}

impl ScoredJson {
    fn into_scored(self) -> Scored {
        Scored {
            id: FeedbackId(self.item),
            score_permille: self.score_permille,
            matcher: self.matcher,
            signals: self.signals,
        }
    }
}

pub(crate) fn scored_json(scored: &Scored) -> ScoredJson {
    ScoredJson {
        item: scored.id.0,
        score_permille: scored.score_permille,
        matcher: scored.matcher,
        signals: scored.signals.clone(),
    }
}

pub(crate) fn json(value: &impl serde::Serialize) -> Result<String, FeedbackStoreError> {
    serde_json::to_string(value).map_err(|error| FeedbackStoreError::Corrupt(error.to_string()))
}

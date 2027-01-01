//! Local offline outbox for reports waiting to be delivered to a remote feedback service.
//!
//! When a remote feedback service is unreachable, reports are saved here bound to their intended
//! canonical target origin and reporting machine identity with a stable `delivery_id` and content
//! digest:
//!
//! * Switching to a different remote feedback service never discloses queued reports or
//!   transcripts intended for the previous service.
//! * Transient failures apply bounded exponential backoff without blocking later entries.
//! * Permanent 4xx rejections are quarantined (`status = "failed"`) so they never loop forever or
//!   starve valid reports behind them.
//! * Duplicate deliveries with differing content fail with [`FeedbackStoreError::Conflict`].

use bcode_feedback_models::{
    ExportedReport, MAX_NOTE_BYTES, ReportFeedbackRequest, bounded_note, clip,
};
use switchy_database::query::{FilterableQuery as _, SortDirection, where_eq, where_or};
use switchy_database::{DatabaseValue, Row, TransactionMode};

use super::schema::OUTBOX;
use super::{json, report_payload_hash};
use crate::database::block_on;
use crate::dispatch::{due, retry_delay_ms};
use crate::{
    FeedbackStore, FeedbackStoreError, decode, int, optional_text, optional_unsigned, text,
    unsigned,
};

/// Status of an entry queued for delivery.
const STATUS_PENDING: &str = "pending";
/// Status of an entry quarantined after a permanent service rejection.
const STATUS_FAILED: &str = "failed";

/// Delivery status of one local outbox row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutboxStatus {
    /// Eligible for delivery once its retry delay (if any) has elapsed.
    Pending,
    /// Quarantined after a permanent client/service rejection (`4xx`).
    Quarantined,
}

/// One report waiting in the local outbox for delivery to a remote feedback service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxEntry {
    /// Local outbox row id.
    pub id: u64,
    /// Stable idempotency key sent to the remote service.
    pub delivery_id: String,
    /// Canonical remote service origin this entry is bound to, if any.
    pub target_origin: Option<String>,
    /// Reporting machine identity this entry is bound to, if any.
    pub machine: Option<String>,
    /// When the report was originally recorded, in Unix milliseconds.
    pub at_ms: u64,
    /// The report request to deliver.
    pub request: ReportFeedbackRequest,
    /// Number of failed delivery attempts so far.
    pub attempts: u32,
    /// Delivery status (`Pending` or `Quarantined`).
    pub status: OutboxStatus,
    /// Earliest Unix-millisecond timestamp for the next retry attempt, if deferred.
    pub next_attempt_at_ms: Option<u64>,
    /// Error from the last failed attempt, if any.
    pub last_error: Option<String>,
}

impl OutboxEntry {
    /// Convert this queued outbox entry into an [`ExportedReport`].
    #[must_use]
    pub fn into_exported(self) -> ExportedReport {
        ExportedReport {
            id: None,
            at_ms: self.at_ms,
            delivery_id: Some(self.delivery_id),
            report: self.request.report,
            reporter: self.request.reporter,
            transcript: self.request.transcript,
        }
    }
}

impl FeedbackStore {
    /// Queue a report in the local outbox without binding it to a specific remote origin.
    ///
    /// Prefer [`Self::enqueue_outbox_for_target`] when queuing for a configured remote service so
    /// switching services never discloses queued transcripts.
    ///
    /// # Errors
    /// [`FeedbackStoreError::Invalid`] for an out-of-bounds request, [`FeedbackStoreError::Conflict`]
    /// when the same `delivery_id` is already queued with different content, or a database error.
    pub fn enqueue_outbox(
        &self,
        request: &ReportFeedbackRequest,
        now_ms: u64,
    ) -> Result<OutboxEntry, FeedbackStoreError> {
        self.enqueue_outbox_for_target(request, None, now_ms)
    }

    /// Queue a report in the local outbox bound to `target_origin` and `request.reporter.machine`.
    ///
    /// If the same `(target_origin, machine, delivery_id)` is already queued with identical
    /// canonical content, returns the existing entry idempotently. If its content differs, returns
    /// [`FeedbackStoreError::Conflict`].
    ///
    /// # Errors
    /// [`FeedbackStoreError::Invalid`], [`FeedbackStoreError::Conflict`], or a database error.
    pub fn enqueue_outbox_for_target(
        &self,
        request: &ReportFeedbackRequest,
        target_origin: Option<&str>,
        now_ms: u64,
    ) -> Result<OutboxEntry, FeedbackStoreError> {
        request.validate()?;
        let at_ms = request.reported_at_ms.unwrap_or(now_ms);
        let mut stored_request = request.clone();
        stored_request.reported_at_ms = Some(at_ms);
        let delivery_id = if let Some(existing) = &stored_request.delivery_id {
            existing.clone()
        } else {
            let generated = generate_delivery_id(at_ms);
            stored_request.delivery_id = Some(generated.clone());
            generated
        };
        let machine = stored_request.reporter.machine.clone();
        let payload_hash = report_payload_hash(
            &stored_request.report,
            &stored_request.reporter,
            stored_request.transcript.as_ref(),
        );
        let encoded = json(&stored_request)?;
        block_on(async {
            let tx = self
                .database
                .begin_transaction_with_mode(TransactionMode::Immediate)
                .await?;
            let existing_query = filter_optional(
                filter_optional(
                    tx.select(OUTBOX)
                        .where_eq("delivery_id", delivery_id.as_str()),
                    "target_origin",
                    target_origin,
                ),
                "machine",
                machine.as_deref(),
            );
            if let Some(existing) = existing_query
                .sort("id", SortDirection::Asc)
                .limit(1)
                .execute_first(&*tx)
                .await?
            {
                let existing_hash = optional_text(&existing, "payload_hash")?;
                let entry = entry_from_row(&existing)?;
                let existing_hash = existing_hash.unwrap_or_else(|| {
                    report_payload_hash(
                        &entry.request.report,
                        &entry.request.reporter,
                        entry.request.transcript.as_ref(),
                    )
                });
                tx.commit().await?;
                if existing_hash != payload_hash {
                    return Err(FeedbackStoreError::DeliveryConflict(format!(
                        "outbox delivery_id {delivery_id:?} already queued with different report content"
                    )));
                }
                return Ok(entry);
            }
            let inserted = tx
                .insert(OUTBOX)
                .value("delivery_id", delivery_id.as_str())
                .value(
                    "target_origin",
                    target_origin.map_or(DatabaseValue::Null, DatabaseValue::from),
                )
                .value(
                    "machine",
                    machine
                        .as_deref()
                        .map_or(DatabaseValue::Null, DatabaseValue::from),
                )
                .value("payload_hash", payload_hash.as_str())
                .value("at_ms", int(at_ms)?)
                .value("request_json", encoded.as_str())
                .value("attempts", 0)
                .value("status", STATUS_PENDING)
                .value("next_attempt_at_ms", DatabaseValue::Null)
                .value("last_error", DatabaseValue::Null)
                .execute(&*tx)
                .await?;
            let id = unsigned(&inserted, "id")?;
            tx.commit().await?;
            Ok(OutboxEntry {
                id,
                delivery_id,
                target_origin: target_origin.map(str::to_owned),
                machine,
                at_ms,
                request: stored_request,
                attempts: 0,
                status: OutboxStatus::Pending,
                next_attempt_at_ms: None,
                last_error: None,
            })
        })
    }

    /// Pending outbox entries regardless of target or backoff, oldest first.
    ///
    /// # Errors
    /// A database error.
    pub fn pending_outbox(&self, limit: usize) -> Result<Vec<OutboxEntry>, FeedbackStoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        block_on(async {
            self.database
                .select(OUTBOX)
                .filter(Box::new(where_or(vec![
                    Box::new(where_eq("status", DatabaseValue::Null)),
                    Box::new(where_eq("status", STATUS_PENDING)),
                ])))
                .sort("id", SortDirection::Asc)
                .limit(limit)
                .execute(&*self.database)
                .await?
                .iter()
                .map(entry_from_row)
                .collect()
        })
    }

    /// Due pending outbox entries bound to `target_origin` (and optionally `machine`) whose retry
    /// delay has elapsed by `now_ms`, oldest first.
    ///
    /// Quarantined entries and entries bound to a different target origin or machine are never
    /// returned.
    ///
    /// # Errors
    /// A database error.
    pub fn pending_outbox_for_target(
        &self,
        target_origin: &str,
        machine: Option<&str>,
        now_ms: u64,
        limit: usize,
    ) -> Result<Vec<OutboxEntry>, FeedbackStoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        block_on(async {
            let mut query = self
                .database
                .select(OUTBOX)
                .where_eq("target_origin", target_origin)
                .filter(Box::new(where_or(vec![
                    Box::new(where_eq("status", DatabaseValue::Null)),
                    Box::new(where_eq("status", STATUS_PENDING)),
                ])))
                .filter(Box::new(due(now_ms)?));
            if let Some(machine) = machine {
                query = query.where_eq("machine", machine);
            }
            query
                .sort("id", SortDirection::Asc)
                .limit(limit)
                .execute(&*self.database)
                .await?
                .iter()
                .map(entry_from_row)
                .collect()
        })
    }

    /// Page all outbox rows (pending and quarantined, across all targets) strictly after `after_id`
    /// for complete pull-based export.
    ///
    /// # Errors
    /// A database error.
    pub(crate) fn outbox_page(
        &self,
        after_id: Option<u64>,
        limit: usize,
    ) -> Result<Vec<OutboxEntry>, FeedbackStoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        block_on(async {
            let mut query = self.database.select(OUTBOX);
            if let Some(after_id) = after_id {
                query = query.where_gt("id", int(after_id)?);
            }
            query
                .sort("id", SortDirection::Asc)
                .limit(limit)
                .execute(&*self.database)
                .await?
                .iter()
                .map(entry_from_row)
                .collect()
        })
    }

    /// Remove an outbox entry after the remote feedback service accepted it.
    ///
    /// # Errors
    /// A database error.
    pub fn mark_outbox_sent(&self, id: u64) -> Result<(), FeedbackStoreError> {
        block_on(async {
            self.database
                .delete(OUTBOX)
                .where_eq("id", int(id)?)
                .execute(&*self.database)
                .await?;
            Ok(())
        })
    }

    /// Record a transient delivery failure on an outbox entry and schedule exponential backoff.
    ///
    /// Returns the Unix-millisecond timestamp of the next scheduled attempt.
    ///
    /// # Errors
    /// A database error.
    pub fn mark_outbox_retry(
        &self,
        id: u64,
        error: &str,
        now_ms: u64,
    ) -> Result<u64, FeedbackStoreError> {
        let error = clip(&bounded_note(error), MAX_NOTE_BYTES);
        block_on(async {
            let tx = self
                .database
                .begin_transaction_with_mode(TransactionMode::Immediate)
                .await?;
            let mut next_attempt = now_ms;
            if let Some(row) = tx
                .select(OUTBOX)
                .columns(&["attempts"])
                .where_eq("id", int(id)?)
                .execute_first(&*tx)
                .await?
            {
                let attempts = unsigned(&row, "attempts")?.saturating_add(1);
                let attempts_u32 = u32::try_from(attempts).unwrap_or(u32::MAX);
                next_attempt = now_ms.saturating_add(retry_delay_ms(attempts_u32));
                tx.update(OUTBOX)
                    .where_eq("id", int(id)?)
                    .value("attempts", int(attempts)?)
                    .value("status", STATUS_PENDING)
                    .value("next_attempt_at_ms", int(next_attempt)?)
                    .value("last_error", error.as_str())
                    .execute(&*tx)
                    .await?;
            }
            tx.commit().await?;
            Ok(next_attempt)
        })
    }

    /// Quarantine an outbox entry after a permanent rejection (`4xx`) so it never loops forever or
    /// starves later valid entries.
    ///
    /// # Errors
    /// A database error.
    pub fn mark_outbox_quarantined(&self, id: u64, error: &str) -> Result<(), FeedbackStoreError> {
        let error = clip(&bounded_note(error), MAX_NOTE_BYTES);
        block_on(async {
            let tx = self
                .database
                .begin_transaction_with_mode(TransactionMode::Immediate)
                .await?;
            if let Some(row) = tx
                .select(OUTBOX)
                .columns(&["attempts"])
                .where_eq("id", int(id)?)
                .execute_first(&*tx)
                .await?
            {
                let attempts = unsigned(&row, "attempts")?.saturating_add(1);
                tx.update(OUTBOX)
                    .where_eq("id", int(id)?)
                    .value("attempts", int(attempts)?)
                    .value("status", STATUS_FAILED)
                    .value("next_attempt_at_ms", DatabaseValue::Null)
                    .value("last_error", error.as_str())
                    .execute(&*tx)
                    .await?;
            }
            tx.commit().await?;
            Ok(())
        })
    }

    /// Record a transient failed delivery attempt without a caller clock (uses `now_ms = 0`).
    ///
    /// # Errors
    /// A database error.
    pub fn mark_outbox_failed(&self, id: u64, error: &str) -> Result<(), FeedbackStoreError> {
        let _ = self.mark_outbox_retry(id, error, 0)?;
        Ok(())
    }

    /// Number of pending (non-quarantined) reports still queued in the local outbox.
    ///
    /// # Errors
    /// A database error.
    pub fn outbox_count(&self) -> Result<u32, FeedbackStoreError> {
        let (pending, _, _) = self.outbox_summary()?;
        Ok(pending)
    }

    /// Return `(pending_count, quarantined_count, latest_error)` across the local outbox.
    ///
    /// # Errors
    /// A database error.
    pub fn outbox_summary(&self) -> Result<(u32, u32, Option<String>), FeedbackStoreError> {
        block_on(async {
            let pending = self
                .database
                .select(OUTBOX)
                .filter(Box::new(where_or(vec![
                    Box::new(where_eq("status", DatabaseValue::Null)),
                    Box::new(where_eq("status", STATUS_PENDING)),
                ])))
                .project_as(switchy_database::query::count_all(), "n")
                .execute_first(&*self.database)
                .await?
                .and_then(|row| row.get("n")?.as_i64())
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(0);
            let quarantined = self
                .database
                .select(OUTBOX)
                .where_eq("status", STATUS_FAILED)
                .project_as(switchy_database::query::count_all(), "n")
                .execute_first(&*self.database)
                .await?
                .and_then(|row| row.get("n")?.as_i64())
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(0);
            let last_error = self
                .database
                .select(OUTBOX)
                .columns(&["last_error"])
                .where_not_eq("last_error", DatabaseValue::Null)
                .sort("id", SortDirection::Desc)
                .limit(1)
                .execute_first(&*self.database)
                .await?
                .and_then(|row| optional_text(&row, "last_error").ok().flatten());
            Ok((pending, quarantined, last_error))
        })
    }
}

fn filter_optional<'a>(
    select: switchy_database::query::SelectQuery<'a>,
    column: &'static str,
    value: Option<&str>,
) -> switchy_database::query::SelectQuery<'a> {
    match value {
        Some(value) => select.where_eq(column, value),
        None => select.where_eq(column, DatabaseValue::Null),
    }
}

fn entry_from_row(row: &Row) -> Result<OutboxEntry, FeedbackStoreError> {
    let status = match optional_text(row, "status")?.as_deref() {
        Some(STATUS_FAILED) => OutboxStatus::Quarantined,
        _ => OutboxStatus::Pending,
    };
    Ok(OutboxEntry {
        id: unsigned(row, "id")?,
        delivery_id: text(row, "delivery_id")?,
        target_origin: optional_text(row, "target_origin")?,
        machine: optional_text(row, "machine")?,
        at_ms: unsigned(row, "at_ms")?,
        request: decode(&text(row, "request_json")?)?,
        attempts: u32::try_from(unsigned(row, "attempts")?).unwrap_or(u32::MAX),
        status,
        next_attempt_at_ms: optional_unsigned(row, "next_attempt_at_ms")?,
        last_error: optional_text(row, "last_error")?,
    })
}

/// Generate a unique local delivery id for idempotent replay.
fn generate_delivery_id(at_ms: u64) -> String {
    format!("outbox-{at_ms:x}-{}", uuid::Uuid::new_v4().simple())
}

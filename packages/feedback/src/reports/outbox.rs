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
use switchy_database::query::{FilterableQuery as _, SortDirection, where_and, where_eq, where_or};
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
/// Actionable diagnostic recorded when legacy or unbound outbox rows lack a destination origin.
pub const UNBOUND_TARGET_ERROR: &str = "outbox entry has no bound target origin; preserved locally for export instead of auto-forwarding";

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
    /// Originating machine provenance of the report, if any.
    pub machine: Option<String>,
    /// Authenticated local sender/collector machine identity that queued this delivery, if any.
    ///
    /// Distinct from [`Self::machine`] when a collector pulls and queues a report imported from
    /// another source machine.
    pub sender_machine: Option<String>,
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
    /// Convert this queued outbox entry into an [`ExportedReport`], preserving its bound
    /// [`Self::target_origin`] and marking unbound entries with `destination_unknown = true` so
    /// pull collection never forwards them to an unrelated active remote.
    #[must_use]
    pub fn into_exported(self) -> ExportedReport {
        let destination_unknown = self.target_origin.is_none();
        ExportedReport {
            id: None,
            at_ms: self.at_ms,
            delivery_id: Some(self.delivery_id),
            report: self.request.report,
            reporter: self.request.reporter,
            transcript: self.request.transcript,
            target_origin: self.target_origin,
            destination_unknown,
            session_authority: self.request.session_authority,
        }
    }
}

impl FeedbackStore {
    /// Queue a report in the local outbox without binding it to a specific remote origin.
    ///
    /// Unbound entries are never auto-forwarded to a remote service during flush (to prevent
    /// accidental cross-service transcript disclosure); they are quarantined with an actionable
    /// status on flush and preserved for explicit local export. Prefer
    /// [`Self::enqueue_outbox_for_target`] or [`Self::enqueue_outbox_for_sender`] when queuing for
    /// a configured remote service.
    ///
    /// # Errors
    /// [`FeedbackStoreError::Invalid`] for an out-of-bounds request,
    /// [`FeedbackStoreError::DeliveryConflict`] when the same `delivery_id` is already queued with
    /// different content, or a database error.
    pub fn enqueue_outbox(
        &self,
        request: &ReportFeedbackRequest,
        now_ms: u64,
    ) -> Result<OutboxEntry, FeedbackStoreError> {
        self.enqueue_outbox_for_sender(request, None, None, now_ms)
    }

    /// Queue a report in the local outbox bound to `target_origin` and (for non-imported reports)
    /// `request.reporter.machine` as the sender identity.
    ///
    /// # Errors
    /// [`FeedbackStoreError::Invalid`], [`FeedbackStoreError::DeliveryConflict`], or a database
    /// error.
    pub fn enqueue_outbox_for_target(
        &self,
        request: &ReportFeedbackRequest,
        target_origin: Option<&str>,
        now_ms: u64,
    ) -> Result<OutboxEntry, FeedbackStoreError> {
        let sender = (!request.imported)
            .then_some(request.reporter.machine.as_deref())
            .flatten();
        self.enqueue_outbox_for_sender(request, target_origin, sender, now_ms)
    }

    /// Preserve an unknown-destination report locally in quarantined outbox state for explicit
    /// recovery without ever auto-forwarding it to any remote service.
    ///
    /// # Errors
    /// [`FeedbackStoreError::Invalid`], [`FeedbackStoreError::DeliveryConflict`], or a database
    /// error.
    pub fn preserve_unbound_outbox(
        &self,
        request: &ReportFeedbackRequest,
        now_ms: u64,
    ) -> Result<OutboxEntry, FeedbackStoreError> {
        let mut stored = request.clone();
        stored.target_origin = None;
        stored.destination_unknown = true;
        self.insert_outbox_row(NewOutboxRow {
            request: &stored,
            target_origin: None,
            sender_machine: None,
            now_ms,
            status: OutboxStatus::Quarantined,
            last_error: Some(UNBOUND_TARGET_ERROR),
        })
    }

    /// Queue a report in the local outbox bound to `target_origin` and `sender_machine` while
    /// preserving `request.reporter.machine` as the report's originating provenance.
    ///
    /// If the same `(target_origin, machine, delivery_id)` is already queued with identical
    /// canonical content, returns the existing entry idempotently. If its content differs, returns
    /// [`FeedbackStoreError::DeliveryConflict`].
    ///
    /// # Errors
    /// [`FeedbackStoreError::Invalid`], [`FeedbackStoreError::DeliveryConflict`], or a database
    /// error.
    pub fn enqueue_outbox_for_sender(
        &self,
        request: &ReportFeedbackRequest,
        target_origin: Option<&str>,
        sender_machine: Option<&str>,
        now_ms: u64,
    ) -> Result<OutboxEntry, FeedbackStoreError> {
        self.insert_outbox_row(NewOutboxRow {
            request,
            target_origin,
            sender_machine,
            now_ms,
            status: OutboxStatus::Pending,
            last_error: None,
        })
    }

    fn insert_outbox_row(&self, row: NewOutboxRow<'_>) -> Result<OutboxEntry, FeedbackStoreError> {
        row.request.validate()?;
        let at_ms = row.request.reported_at_ms.unwrap_or(row.now_ms);
        let mut stored_request = row.request.clone();
        stored_request.reported_at_ms = Some(at_ms);
        if let Some(origin) = row.target_origin {
            stored_request.target_origin = Some(origin.to_owned());
            stored_request.destination_unknown = false;
        }
        let delivery_id = stored_request.delivery_id.clone().unwrap_or_else(|| {
            let generated = generate_delivery_id(at_ms);
            stored_request.delivery_id = Some(generated.clone());
            generated
        });
        let machine = stored_request.reporter.machine.clone();
        let sender = row.sender_machine.map(str::to_owned);
        let status_str = match row.status {
            OutboxStatus::Pending => STATUS_PENDING,
            OutboxStatus::Quarantined => STATUS_FAILED,
        };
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
            if let Some(existing) = find_existing_outbox(
                &*tx,
                &delivery_id,
                row.target_origin,
                machine.as_deref(),
                &payload_hash,
            )
            .await?
            {
                tx.commit().await?;
                return Ok(existing);
            }
            let inserted = tx
                .insert(OUTBOX)
                .value("delivery_id", delivery_id.as_str())
                .value("target_origin", opt_str(row.target_origin))
                .value("machine", opt_str(machine.as_deref()))
                .value("sender_machine", opt_str(sender.as_deref()))
                .value("imported", i64::from(stored_request.imported))
                .value("payload_hash", payload_hash.as_str())
                .value("at_ms", int(at_ms)?)
                .value("request_json", encoded.as_str())
                .value("attempts", 0)
                .value("status", status_str)
                .value("next_attempt_at_ms", DatabaseValue::Null)
                .value("last_error", opt_str(row.last_error))
                .execute(&*tx)
                .await?;
            let id = unsigned(&inserted, "id")?;
            tx.commit().await?;
            Ok(OutboxEntry {
                id,
                delivery_id,
                target_origin: row.target_origin.map(str::to_owned),
                machine,
                sender_machine: sender,
                at_ms,
                request: stored_request,
                attempts: 0,
                status: row.status,
                next_attempt_at_ms: None,
                last_error: row.last_error.map(str::to_owned),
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

    /// Due pending outbox entries bound to `target_origin` (and scoped to `sender_machine`) whose
    /// retry delay has elapsed by `now_ms`, oldest first.
    ///
    /// Quarantined entries and entries bound to a different target origin or sender machine are
    /// never returned.
    ///
    /// # Errors
    /// A database error.
    pub fn pending_outbox_for_target(
        &self,
        target_origin: &str,
        sender_machine: Option<&str>,
        now_ms: u64,
        limit: usize,
    ) -> Result<Vec<OutboxEntry>, FeedbackStoreError> {
        self.pending_outbox_for_target_with_owner(
            target_origin,
            sender_machine,
            false,
            now_ms,
            limit,
        )
    }

    /// Due pending outbox entries bound to `target_origin`, scoped to `sender_machine`.
    ///
    /// When `include_unbound_sender` is `true` (confirmed owner on `target_origin`), also includes
    /// rows bound to `target_origin` with `sender_machine IS NULL` (such as cross-target reports
    /// preserved locally during pull collection until the owner targets `target_origin`).
    ///
    /// # Errors
    /// A database error.
    pub fn pending_outbox_for_target_with_owner(
        &self,
        target_origin: &str,
        sender_machine: Option<&str>,
        include_unbound_sender: bool,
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
            query = match (sender_machine, include_unbound_sender) {
                (Some(sender), true) => query.filter(Box::new(where_or(vec![
                    Box::new(where_eq("sender_machine", sender)),
                    Box::new(where_eq("sender_machine", DatabaseValue::Null)),
                ]))),
                (Some(sender), false) => query.filter(Box::new(where_or(vec![
                    Box::new(where_eq("sender_machine", sender)),
                    Box::new(where_and(vec![
                        Box::new(where_eq("sender_machine", DatabaseValue::Null)),
                        Box::new(where_eq("machine", sender)),
                    ])),
                    Box::new(where_and(vec![
                        Box::new(where_eq("sender_machine", DatabaseValue::Null)),
                        Box::new(where_eq("imported", 1)),
                    ])),
                ]))),
                (None, _) => query.where_eq("sender_machine", DatabaseValue::Null),
            };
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

    /// Quarantine any pending outbox rows that have no bound `target_origin` (`target_origin IS
    /// NULL`), such as rows created prior to destination binding.
    ///
    /// These rows are never auto-forwarded to a remote service (preventing cross-service
    /// disclosure) and remain preserved for explicit local export while surfacing an actionable
    /// quarantined status instead of staying stuck as unreachable `pending` entries.
    ///
    /// # Errors
    /// A database error.
    pub fn quarantine_unbound_outbox(&self) -> Result<u32, FeedbackStoreError> {
        block_on(async {
            let tx = self
                .database
                .begin_transaction_with_mode(TransactionMode::Immediate)
                .await?;
            let rows = tx
                .select(OUTBOX)
                .columns(&["id"])
                .where_eq("target_origin", DatabaseValue::Null)
                .filter(Box::new(where_or(vec![
                    Box::new(where_eq("status", DatabaseValue::Null)),
                    Box::new(where_eq("status", STATUS_PENDING)),
                ])))
                .execute(&*tx)
                .await?;
            let mut updated = 0u32;
            for row in rows {
                let id = unsigned(&row, "id")?;
                tx.update(OUTBOX)
                    .where_eq("id", int(id)?)
                    .value("status", STATUS_FAILED)
                    .value("next_attempt_at_ms", DatabaseValue::Null)
                    .value("last_error", UNBOUND_TARGET_ERROR)
                    .execute(&*tx)
                    .await?;
                updated = updated.saturating_add(1);
            }
            tx.commit().await?;
            Ok(updated)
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

#[derive(Clone, Copy)]
struct NewOutboxRow<'a> {
    request: &'a ReportFeedbackRequest,
    target_origin: Option<&'a str>,
    sender_machine: Option<&'a str>,
    now_ms: u64,
    status: OutboxStatus,
    last_error: Option<&'a str>,
}

fn opt_str(value: Option<&str>) -> DatabaseValue {
    value.map_or(DatabaseValue::Null, DatabaseValue::from)
}

async fn find_existing_outbox(
    db: &dyn switchy_database::Database,
    delivery_id: &str,
    target_origin: Option<&str>,
    machine: Option<&str>,
    payload_hash: &str,
) -> Result<Option<OutboxEntry>, FeedbackStoreError> {
    let existing_query = filter_optional(
        filter_optional(
            db.select(OUTBOX).where_eq("delivery_id", delivery_id),
            "target_origin",
            target_origin,
        ),
        "machine",
        machine,
    );
    let Some(existing) = existing_query
        .sort("id", SortDirection::Asc)
        .limit(1)
        .execute_first(db)
        .await?
    else {
        return Ok(None);
    };
    let existing_hash = optional_text(&existing, "payload_hash")?;
    let entry = entry_from_row(&existing)?;
    let existing_hash = existing_hash.unwrap_or_else(|| {
        report_payload_hash(
            &entry.request.report,
            &entry.request.reporter,
            entry.request.transcript.as_ref(),
        )
    });
    if existing_hash != payload_hash {
        return Err(FeedbackStoreError::DeliveryConflict(format!(
            "outbox delivery_id {delivery_id:?} already queued with different report content"
        )));
    }
    Ok(Some(entry))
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
        sender_machine: optional_text(row, "sender_machine")?,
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

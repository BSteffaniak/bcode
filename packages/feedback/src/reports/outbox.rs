//! Local offline outbox for reports waiting to be delivered to a remote feedback service.
//!
//! When a remote feedback service is unreachable, reports are saved here with a stable
//! `delivery_id` so they can be retried later without creating duplicates.

use bcode_feedback_models::{
    ExportedReport, MAX_NOTE_BYTES, ReportFeedbackRequest, bounded_note, clip,
};
use switchy_database::query::{FilterableQuery as _, SortDirection};
use switchy_database::{DatabaseValue, Row, TransactionMode};

use super::json;
use super::schema::OUTBOX;
use crate::database::block_on;
use crate::{FeedbackStore, FeedbackStoreError, decode, int, optional_text, text, unsigned};

/// One report waiting in the local outbox for delivery to a remote feedback service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxEntry {
    /// Local outbox row id.
    pub id: u64,
    /// Stable idempotency key sent to the remote service.
    pub delivery_id: String,
    /// When the report was originally recorded, in Unix milliseconds.
    pub at_ms: u64,
    /// The report request to deliver.
    pub request: ReportFeedbackRequest,
    /// Number of failed delivery attempts so far.
    pub attempts: u32,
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
    /// Queue a report in the local outbox for later delivery to a remote feedback service.
    ///
    /// If `request.delivery_id` is already queued in the outbox, the existing entry is returned
    /// without creating a duplicate.
    ///
    /// # Errors
    /// [`FeedbackStoreError::Invalid`] for an out-of-bounds request, or a database error.
    pub fn enqueue_outbox(
        &self,
        request: &ReportFeedbackRequest,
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
        let encoded = json(&stored_request)?;
        block_on(async {
            let tx = self
                .database
                .begin_transaction_with_mode(TransactionMode::Immediate)
                .await?;
            if let Some(existing) = tx
                .select(OUTBOX)
                .where_eq("delivery_id", delivery_id.as_str())
                .sort("id", SortDirection::Asc)
                .limit(1)
                .execute_first(&*tx)
                .await?
            {
                let entry = entry_from_row(&existing)?;
                tx.commit().await?;
                return Ok(entry);
            }
            let inserted = tx
                .insert(OUTBOX)
                .value("delivery_id", delivery_id.as_str())
                .value("at_ms", int(at_ms)?)
                .value("request_json", encoded.as_str())
                .value("attempts", 0)
                .value("last_error", DatabaseValue::Null)
                .execute(&*tx)
                .await?;
            let id = unsigned(&inserted, "id")?;
            tx.commit().await?;
            Ok(OutboxEntry {
                id,
                delivery_id,
                at_ms,
                request: stored_request,
                attempts: 0,
                last_error: None,
            })
        })
    }

    /// Pending outbox entries, oldest first.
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

    /// Record a failed delivery attempt on an outbox entry.
    ///
    /// # Errors
    /// A database error.
    pub fn mark_outbox_failed(&self, id: u64, error: &str) -> Result<(), FeedbackStoreError> {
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
                    .value("last_error", error.as_str())
                    .execute(&*tx)
                    .await?;
            }
            tx.commit().await?;
            Ok(())
        })
    }

    /// Number of reports still queued in the local outbox.
    ///
    /// # Errors
    /// A database error.
    pub fn outbox_count(&self) -> Result<u32, FeedbackStoreError> {
        block_on(async {
            let n = self
                .database
                .select(OUTBOX)
                .project_as(switchy_database::query::count_all(), "n")
                .execute_first(&*self.database)
                .await?
                .and_then(|row| row.get("n")?.as_i64())
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(0);
            Ok(n)
        })
    }
}

fn entry_from_row(row: &Row) -> Result<OutboxEntry, FeedbackStoreError> {
    Ok(OutboxEntry {
        id: unsigned(row, "id")?,
        delivery_id: text(row, "delivery_id")?,
        at_ms: unsigned(row, "at_ms")?,
        request: decode(&text(row, "request_json")?)?,
        attempts: u32::try_from(unsigned(row, "attempts")?).unwrap_or(u32::MAX),
        last_error: optional_text(row, "last_error")?,
    })
}

/// Generate a unique local delivery id for idempotent replay.
fn generate_delivery_id(at_ms: u64) -> String {
    format!("outbox-{at_ms:x}-{}", uuid::Uuid::new_v4().simple())
}

//! Merging items, undoing merges, detaching occurrences and clearing regressions.
//!
//! A merge moves the loser's attached occurrences and its notes to the survivor, links the
//! loser to the survivor as a duplicate, and sets the loser [`FeedbackStatus::Merged`]. The
//! merge row records the loser's previous status and which notes moved, so undoing it moves
//! exactly those occurrences and notes back. Occurrences keep their own session, so an item may
//! hold two occurrences from one session after a merge.

use std::collections::BTreeSet;

use bcode_feedback_models::{
    Actor, ClearRegressionRequest, DetachOccurrenceRequest, FeedbackChange, FeedbackId,
    FeedbackItem, FeedbackStatus, FeedbackValidationError, Matcher, MergeFeedbackRequest,
    ReportPolicy, ReportState, StatusChange, UnmergeFeedbackRequest, validate_note,
};
use switchy_database::query::{FilterableQuery as _, SortDirection, where_in};
use switchy_database::{Database, DatabaseValue, TransactionMode};

use super::queue::{REVIEW, learn};
use super::{
    ALIASES, DISTINCT, MERGES, OCCURRENCES, REPORTS, filter, json, read_report, recount,
    report_from_row, scored_json,
};
use crate::database::block_on;
use crate::dedup::Outcome;
use crate::{
    EVENTS, FeedbackStore, FeedbackStoreError, actor_name, decode, int, log, optional_text,
    optional_unsigned, text, unsigned,
};

impl FeedbackStore {
    /// Merge `loser` into `survivor`, as `actor`. Returns the survivor.
    ///
    /// # Errors
    /// * [`FeedbackStoreError::Invalid`] for a self-merge, malformed reasoning, or an item whose
    ///   status is not known to this build.
    /// * [`FeedbackStoreError::Forbidden`] when either item is merged already, or an agent
    ///   merges away an item a person verified or dismissed.
    /// * [`FeedbackStoreError::NotFound`], or a database error.
    pub fn merge(
        &self,
        request: &MergeFeedbackRequest,
        actor: Actor,
        now_ms: u64,
    ) -> Result<FeedbackItem, FeedbackStoreError> {
        request.validate()?;
        let survivor_item = self.get(request.survivor)?;
        let loser = self.get(request.loser)?;
        check_mergeable(&survivor_item, &loser, actor)?;
        block_on(async {
            let tx = self
                .database
                .begin_transaction_with_mode(TransactionMode::Immediate)
                .await?;
            let notes = tx
                .select(EVENTS)
                .columns(&["id"])
                .where_eq("item_id", int(loser.id.0)?)
                .where_eq("kind", "note")
                .execute(&*tx)
                .await?
                .iter()
                .map(|row| unsigned(row, "id"))
                .collect::<Result<Vec<_>, _>>()?;
            let merge = tx
                .insert(MERGES)
                .value("survivor", int(request.survivor.0)?)
                .value("loser", int(loser.id.0)?)
                .value("at_ms", int(now_ms)?)
                .value("actor", actor_name(actor))
                .value("reasoning", request.reasoning.as_str())
                .value("previous_status", loser.status.as_str())
                .value(
                    "previous_status_change_json",
                    loser
                        .status_change
                        .as_ref()
                        .map_or(Ok(DatabaseValue::Null), |change| {
                            json(change).map(Into::into)
                        })?,
                )
                .value("moved_notes_json", json(&notes)?)
                .execute(&*tx)
                .await?;
            let merge = unsigned(&merge, "id")?;
            let moved = move_to_survivor(&*tx, loser.id, request.survivor, merge, &notes).await?;
            mark_merged(&*tx, loser.id, request.survivor, actor, now_ms).await?;
            log(
                &*tx,
                loser.id,
                actor,
                &FeedbackChange::MergedInto {
                    survivor: request.survivor,
                    merge,
                    reasoning: request.reasoning.clone(),
                },
                now_ms,
            )
            .await?;
            log(
                &*tx,
                request.survivor,
                actor,
                &FeedbackChange::Absorbed {
                    loser: loser.id,
                    merge,
                    occurrences: u32::try_from(moved).unwrap_or(u32::MAX),
                    notes: u32::try_from(notes.len()).unwrap_or(u32::MAX),
                },
                now_ms,
            )
            .await?;
            // Reports shaped like the loser's now belong to the survivor.
            for report in tx
                .select(REPORTS)
                .where_eq("item_id", int(loser.id.0)?)
                .execute(&*tx)
                .await?
            {
                let report = report_from_row(&report)?;
                learn(
                    &*tx,
                    ALIASES,
                    &report.shape,
                    request.survivor,
                    &report,
                    now_ms,
                )
                .await?;
            }
            recount(&*tx, loser.id).await?;
            recount(&*tx, request.survivor).await?;
            tx.commit().await?;
            Ok::<_, FeedbackStoreError>(())
        })?;
        self.get(request.survivor)
    }

    /// Undo the latest merge of `item`, as `actor`: its occurrences and notes move back and its
    /// previous status returns. Returns the restored item. The request's reason is not recorded.
    ///
    /// # Errors
    /// * [`FeedbackStoreError::Forbidden`] when the item is not merged or no merge of it is
    ///   recorded.
    /// * [`FeedbackStoreError::Invalid`] for a malformed reason.
    /// * [`FeedbackStoreError::NotFound`], or a database error.
    pub fn unmerge(
        &self,
        request: &UnmergeFeedbackRequest,
        actor: Actor,
        now_ms: u64,
    ) -> Result<FeedbackItem, FeedbackStoreError> {
        if let Some(reason) = &request.reason {
            validate_note(reason)?;
        }
        let item = self.get(request.item)?;
        if item.status != FeedbackStatus::Merged {
            return Err(FeedbackStoreError::Forbidden("this item is not merged"));
        }
        block_on(async {
            let tx = self
                .database
                .begin_transaction_with_mode(TransactionMode::Immediate)
                .await?;
            let merge = tx
                .select(MERGES)
                .where_eq("loser", int(item.id.0)?)
                .where_eq("undone_at_ms", DatabaseValue::Null)
                .sort("id", SortDirection::Desc)
                .limit(1)
                .execute_first(&*tx)
                .await?
                .ok_or(FeedbackStoreError::Forbidden(
                    "no merge of this item is recorded",
                ))?;
            let id = unsigned(&merge, "id")?;
            let survivor = FeedbackId(unsigned(&merge, "survivor")?);
            let notes: Vec<u64> = decode(&text(&merge, "moved_notes_json")?)?;
            tx.update(OCCURRENCES)
                .where_eq("merge_id", int(id)?)
                .value("item_id", int(item.id.0)?)
                .value("moved_from", DatabaseValue::Null)
                .value("merge_id", DatabaseValue::Null)
                .execute(&*tx)
                .await?;
            if !notes.is_empty() {
                let ids = notes
                    .iter()
                    .map(|id| int(*id))
                    .collect::<Result<Vec<_>, _>>()?;
                tx.update(EVENTS)
                    .filter(Box::new(where_in("id", ids)))
                    .value("item_id", int(item.id.0)?)
                    .execute(&*tx)
                    .await?;
            }
            tx.update("feedback_items")
                .where_eq("id", int(item.id.0)?)
                .value("status", text(&merge, "previous_status")?)
                .value(
                    "status_change_json",
                    optional_text(&merge, "previous_status_change_json")?
                        .map_or(DatabaseValue::Null, DatabaseValue::from),
                )
                .value("merged_into", DatabaseValue::Null)
                .value("updated_at_ms", int(now_ms)?)
                .execute(&*tx)
                .await?;
            tx.delete("feedback_links")
                .where_eq("from_id", int(item.id.0)?)
                .where_eq("to_id", int(survivor.0)?)
                .where_eq("kind", "duplicate")
                .execute(&*tx)
                .await?;
            // Forget the aliases the merge taught.
            for report in tx
                .select(REPORTS)
                .columns(&["id"])
                .where_eq("item_id", int(item.id.0)?)
                .execute(&*tx)
                .await?
            {
                tx.delete(ALIASES)
                    .where_eq("item_id", int(survivor.0)?)
                    .where_eq("report_id", int(unsigned(&report, "id")?)?)
                    .execute(&*tx)
                    .await?;
            }
            tx.update(MERGES)
                .where_eq("id", int(id)?)
                .value("undone_at_ms", int(now_ms)?)
                .execute(&*tx)
                .await?;
            for (on, other) in [(item.id, survivor), (survivor, item.id)] {
                log(
                    &*tx,
                    on,
                    actor,
                    &FeedbackChange::MergeUndone { merge: id, other },
                    now_ms,
                )
                .await?;
            }
            recount(&*tx, item.id).await?;
            recount(&*tx, survivor).await?;
            tx.commit().await?;
            Ok::<_, FeedbackStoreError>(())
        })?;
        self.get(request.item)
    }

    /// Detach an occurrence, as `actor`. Its report goes back to the intake agent with a fresh
    /// shortlist that never includes this item, the report's shape stops being an alias of the
    /// item, and the pair is recorded as known-distinct.
    ///
    /// # Errors
    /// * [`FeedbackStoreError::Forbidden`] for the occurrence that created the item.
    /// * [`FeedbackStoreError::NotFound`] when the item or attached occurrence is missing.
    /// * [`FeedbackStoreError::Invalid`] for a malformed reason or an invalid policy.
    /// * A database error.
    pub fn detach_occurrence(
        &self,
        request: &DetachOccurrenceRequest,
        actor: Actor,
        policy: &ReportPolicy,
        now_ms: u64,
    ) -> Result<FeedbackItem, FeedbackStoreError> {
        if let Some(reason) = &request.reason {
            validate_note(reason)?;
        }
        policy.validate()?;
        block_on(async {
            let tx = self
                .database
                .begin_transaction_with_mode(TransactionMode::Immediate)
                .await?;
            let row = tx
                .select(OCCURRENCES)
                .where_eq("id", int(request.occurrence)?)
                .where_eq("item_id", int(request.item.0)?)
                .where_eq("detached_at_ms", DatabaseValue::Null)
                .execute_first(&*tx)
                .await?
                .ok_or(FeedbackStoreError::NotFound(request.item))?;
            if text(&row, "matcher")? == Matcher::Origin.as_str() {
                tx.rollback().await?;
                return Err(FeedbackStoreError::Forbidden(
                    "this occurrence created the item; dismiss or merge the item instead",
                ));
            }
            tx.update(OCCURRENCES)
                .where_eq("id", int(request.occurrence)?)
                .value("detached_at_ms", int(now_ms)?)
                .execute(&*tx)
                .await?;
            let report = optional_unsigned(&row, "report_id")?.map(bcode_feedback_models::ReportId);
            log(
                &*tx,
                request.item,
                actor,
                &FeedbackChange::OccurrenceDetached {
                    occurrence: request.occurrence,
                    report,
                    reason: request.reason.clone(),
                },
                now_ms,
            )
            .await?;
            recount(&*tx, request.item).await?;
            if let Some(report) = report {
                let report = read_report(&*tx, report).await?;
                tx.delete(ALIASES)
                    .where_eq("shape", report.shape.as_str())
                    .where_eq("item_id", int(request.item.0)?)
                    .execute(&*tx)
                    .await?;
                learn(&*tx, DISTINCT, &report.shape, request.item, &report, now_ms).await?;
                let exclude = BTreeSet::from([request.item]);
                let shortlist = match filter(&*tx, &report, &exclude, policy, now_ms).await? {
                    Outcome::Attach(scored) => vec![scored],
                    Outcome::Review(shortlist) => shortlist,
                    Outcome::New(best) => best.into_iter().collect(),
                };
                let shortlist: Vec<_> = shortlist.iter().map(scored_json).collect();
                tx.update(REPORTS)
                    .where_eq("id", int(report.stored.id.0)?)
                    .value("state", ReportState::Pending.as_str())
                    .value("item_id", DatabaseValue::Null)
                    .value("decided_by", DatabaseValue::Null)
                    .value("queue", REVIEW)
                    .value("shortlist_json", json(&shortlist)?)
                    .value("batch_key", DatabaseValue::Null)
                    .value("generation", 1)
                    .value("attempts", 0)
                    .value("next_attempt_at_ms", int(now_ms)?)
                    .value("turn_id", DatabaseValue::Null)
                    .value("lease_holder", DatabaseValue::Null)
                    .value("lease_until_ms", DatabaseValue::Null)
                    .value("notice", DatabaseValue::Null)
                    .execute(&*tx)
                    .await?;
            }
            tx.commit().await?;
            Ok::<_, FeedbackStoreError>(())
        })?;
        self.get(request.item)
    }

    /// Clear an item's suspected regression, as the person.
    ///
    /// # Errors
    /// [`FeedbackStoreError::NotFound`], or a database error.
    pub fn clear_regression(
        &self,
        request: &ClearRegressionRequest,
        now_ms: u64,
    ) -> Result<FeedbackItem, FeedbackStoreError> {
        let item = self.get(request.item)?;
        if !item.suspected_regression {
            return Ok(item);
        }
        block_on(async {
            let tx = self
                .database
                .begin_transaction_with_mode(TransactionMode::Immediate)
                .await?;
            tx.update("feedback_items")
                .where_eq("id", int(item.id.0)?)
                .value("suspected_regression", DatabaseValue::Null)
                .value("updated_at_ms", int(now_ms)?)
                .execute(&*tx)
                .await?;
            log(
                &*tx,
                item.id,
                Actor::User,
                &FeedbackChange::RegressionCleared,
                now_ms,
            )
            .await?;
            tx.commit().await?;
            Ok::<_, FeedbackStoreError>(())
        })?;
        self.get(request.item)
    }
}

/// Move the loser's attached occurrences and its notes to the survivor; returns how many
/// occurrences moved.
async fn move_to_survivor(
    db: &dyn Database,
    loser: FeedbackId,
    survivor: FeedbackId,
    merge: u64,
    notes: &[u64],
) -> Result<usize, FeedbackStoreError> {
    let moved = db
        .update(OCCURRENCES)
        .where_eq("item_id", int(loser.0)?)
        .where_eq("detached_at_ms", DatabaseValue::Null)
        .value("item_id", int(survivor.0)?)
        .value("moved_from", int(loser.0)?)
        .value("merge_id", int(merge)?)
        .execute(db)
        .await?
        .len();
    if !notes.is_empty() {
        let ids = notes
            .iter()
            .map(|id| int(*id))
            .collect::<Result<Vec<_>, _>>()?;
        db.update(EVENTS)
            .filter(Box::new(where_in("id", ids)))
            .value("item_id", int(survivor.0)?)
            .execute(db)
            .await?;
    }
    Ok(moved)
}

/// Set the loser merged into the survivor and link it as a duplicate.
async fn mark_merged(
    db: &dyn Database,
    loser: FeedbackId,
    survivor: FeedbackId,
    actor: Actor,
    now_ms: u64,
) -> Result<(), FeedbackStoreError> {
    let change = StatusChange {
        by: actor,
        at_ms: now_ms,
        note: Some(format!("merged into {survivor}")),
        session_id: None,
        commits: Vec::new(),
    };
    db.update("feedback_items")
        .where_eq("id", int(loser.0)?)
        .value("status", FeedbackStatus::Merged.as_str())
        .value("status_change_json", json(&change)?)
        .value("merged_into", int(survivor.0)?)
        .value("updated_at_ms", int(now_ms)?)
        .execute(db)
        .await?;
    db.insert("feedback_links")
        .value("from_id", int(loser.0)?)
        .value("to_id", int(survivor.0)?)
        .value("kind", "duplicate")
        .or_ignore()
        .execute_count(db)
        .await?;
    Ok(())
}

/// Refuse merges involving merged or unknown items, and agents merging away an item a person
/// verified or dismissed.
fn check_mergeable(
    survivor: &FeedbackItem,
    loser: &FeedbackItem,
    actor: Actor,
) -> Result<(), FeedbackStoreError> {
    for status in [survivor.status, loser.status] {
        match status {
            FeedbackStatus::Merged => {
                return Err(FeedbackStoreError::Forbidden(
                    "an item that was merged away cannot take part in another merge",
                ));
            }
            FeedbackStatus::Unrecognized => {
                return Err(FeedbackValidationError::UnrecognizedStatus.into());
            }
            _ => {}
        }
    }
    if actor == Actor::Agent
        && matches!(
            loser.status,
            FeedbackStatus::Verified | FeedbackStatus::Dismissed
        )
    {
        return Err(FeedbackStoreError::Forbidden(
            "a person verified or dismissed this item; agents cannot merge it away",
        ));
    }
    Ok(())
}

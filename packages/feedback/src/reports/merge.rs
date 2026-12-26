//! Merging items, undoing merges, detaching occurrences and clearing regressions.
//!
//! A merge moves the loser's attached occurrences and its notes to the survivor, links the
//! loser to the survivor as a duplicate, and sets the loser [`FeedbackStatus::Merged`]. The
//! merge row records the loser's previous status and which notes moved.
//!
//! Every entry has a home, the item it was recorded on: an occurrence's is the item its report
//! was settled on, a note's the loser of the first merge that moved it. An entry is always held
//! by the item its home was merged into, directly or through further merges. Undoing the merge
//! of an item therefore moves back the entries whose home is that item or an item still merged
//! into it, wherever later merges took them. Occurrences keep their own session, so an item may
//! hold two occurrences from one session after a merge.

use std::collections::{BTreeMap, BTreeSet};

use bcode_feedback_models::{
    Actor, ClearRegressionRequest, DetachOccurrenceRequest, FeedbackChange, FeedbackId,
    FeedbackItem, FeedbackStatus, FeedbackValidationError, Matcher, MergeFeedbackRequest,
    ReportPolicy, ReportState, StatusChange, UnmergeFeedbackRequest, validate_note,
};
use switchy_database::query::{FilterableQuery as _, SortDirection, where_in};
use switchy_database::{Database, DatabaseValue, TransactionMode};

use super::queue::{REVIEW, learn};
use super::{
    ALIASES, DISTINCT, MERGES, OCCURRENCES, REPORTS, filter, item_status, json, read_report,
    recount, report_from_row, scored_json,
};
use crate::database::block_on;
use crate::dedup::Outcome;
use crate::{
    EVENTS, FeedbackStore, FeedbackStoreError, actor_name, decode, int, log, optional_text,
    optional_unsigned, text, unsigned,
};

/// Most ids named in one statement.
const IDS_PER_STATEMENT: usize = 500;

impl FeedbackStore {
    /// Merge `loser` into `survivor`, as `actor`. Returns the survivor.
    ///
    /// # Errors
    /// * [`FeedbackStoreError::Invalid`] for a self-merge, malformed reasoning, or an item whose
    ///   status is not known to this build.
    /// * [`FeedbackStoreError::Forbidden`] when either item is merged already, or an agent
    ///   merges away an item a person verified or dismissed.
    /// * [`FeedbackStoreError::Conflict`] when either item's status changed since it was read.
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
            unchanged(&*tx, &[&survivor_item, &loser]).await?;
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
            let linked = mark_merged(&*tx, loser.id, request.survivor, actor, now_ms).await?;
            tx.update(MERGES)
                .where_eq("id", int(merge)?)
                .value("added_link", i64::from(linked))
                .execute(&*tx)
                .await?;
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
    /// Merges can be undone in any order. When the survivor was itself merged away since, the
    /// entries come back from the item that holds them now. Entries of items still merged into
    /// `item` come back with it.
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
            // The survivor may have been merged on since; the entries are where that ended.
            let holder = super::survivor(&*tx, item.id).await?;
            let absorbed = Absorbed::read(&*tx, item.id).await?;
            restore_occurrences(&*tx, &absorbed, holder).await?;
            let notes: Vec<u64> = decode(&text(&merge, "moved_notes_json")?)?;
            restore_notes(&*tx, &absorbed, id, &notes).await?;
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
            // Older merges do not say whether they added the link; they are taken to have.
            if optional_unsigned(&merge, "added_link")? != Some(0) {
                tx.delete("feedback_links")
                    .where_eq("from_id", int(item.id.0)?)
                    .where_eq("to_id", int(survivor.0)?)
                    .where_eq("kind", "duplicate")
                    .execute(&*tx)
                    .await?;
            }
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
            let mut told = vec![(item.id, survivor), (survivor, item.id)];
            if holder != survivor {
                told.push((holder, item.id));
            }
            for (on, other) in told {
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
            recount(&*tx, holder).await?;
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
    /// * [`FeedbackStoreError::Forbidden`] for an occurrence that created the item or an item
    ///   merged into it.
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
                let (generation, uncounted) = report.new_review();
                tx.update(REPORTS)
                    .where_eq("id", int(report.stored.id.0)?)
                    .value("state", ReportState::Pending.as_str())
                    .value("item_id", DatabaseValue::Null)
                    .value("decided_by", DatabaseValue::Null)
                    .value("queue", REVIEW)
                    .value("shortlist_json", json(&shortlist)?)
                    .value("batch_key", DatabaseValue::Null)
                    .value("generation", int(generation)?)
                    .value("uncounted", int(uncounted)?)
                    .value("attempts", 0)
                    .value("next_attempt_at_ms", int(now_ms)?)
                    .value("turn_id", DatabaseValue::Null)
                    .value("lease_holder", DatabaseValue::Null)
                    .value("lease_until_ms", DatabaseValue::Null)
                    .value("last_error", DatabaseValue::Null)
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
    move_notes(db, notes, survivor).await?;
    Ok(moved)
}

/// An item whose merge is being undone, with the items still merged into it.
struct Absorbed {
    item: FeedbackId,
    /// Each item merged into `item`, directly or through others, with the item directly below
    /// `item` on its way there and that one's merge.
    under: BTreeMap<FeedbackId, (FeedbackId, u64)>,
}

impl Absorbed {
    async fn read(db: &dyn Database, item: FeedbackId) -> Result<Self, FeedbackStoreError> {
        let mut absorbed = Self {
            item,
            under: BTreeMap::new(),
        };
        let mut open = vec![item];
        while let Some(parent) = open.pop() {
            for row in db
                .select(MERGES)
                .columns(&["id", "loser"])
                .where_eq("survivor", int(parent.0)?)
                .where_eq("undone_at_ms", DatabaseValue::Null)
                .execute(db)
                .await?
            {
                let loser = FeedbackId(unsigned(&row, "loser")?);
                let through = match absorbed.under.get(&parent) {
                    Some(through) => *through,
                    None => (loser, unsigned(&row, "id")?),
                };
                if loser != item && absorbed.under.insert(loser, through).is_none() {
                    open.push(loser);
                }
            }
        }
        Ok(absorbed)
    }

    fn holds(&self, home: FeedbackId) -> bool {
        home == self.item || self.under.contains_key(&home)
    }
}

/// Move the occurrences whose home `absorbed` holds from `holder` back to its item.
async fn restore_occurrences(
    db: &dyn Database,
    absorbed: &Absorbed,
    holder: FeedbackId,
) -> Result<(), FeedbackStoreError> {
    for home in std::iter::once(absorbed.item).chain(absorbed.under.keys().copied()) {
        let reports = db
            .select(REPORTS)
            .columns(&["id"])
            .where_eq("item_id", int(home.0)?)
            .execute(db)
            .await?
            .iter()
            .map(|row| unsigned(row, "id"))
            .collect::<Result<Vec<_>, _>>()?;
        let (moved_from, merge) = match absorbed.under.get(&home) {
            Some((from, merge)) => (int(from.0)?, int(*merge)?),
            None => (DatabaseValue::Null, DatabaseValue::Null),
        };
        for reports in reports.chunks(IDS_PER_STATEMENT) {
            let ids = reports
                .iter()
                .map(|id| int(*id))
                .collect::<Result<Vec<_>, _>>()?;
            db.update(OCCURRENCES)
                .where_eq("item_id", int(holder.0)?)
                .where_eq("detached_at_ms", DatabaseValue::Null)
                .filter(Box::new(where_in("report_id", ids)))
                .value("item_id", int(absorbed.item.0)?)
                .value("moved_from", moved_from.clone())
                .value("merge_id", merge.clone())
                .execute(db)
                .await?;
        }
    }
    Ok(())
}

/// Move the notes merge `merge` moved back to the item of `absorbed`, except those an undone
/// earlier merge has already returned to their home.
async fn restore_notes(
    db: &dyn Database,
    absorbed: &Absorbed,
    merge: u64,
    notes: &[u64],
) -> Result<(), FeedbackStoreError> {
    if notes.is_empty() {
        return Ok(());
    }
    let mut homes: BTreeMap<u64, FeedbackId> = BTreeMap::new();
    for row in db
        .select(MERGES)
        .columns(&["loser", "moved_notes_json"])
        .where_lte("id", int(merge)?)
        .sort("id", SortDirection::Asc)
        .execute(db)
        .await?
    {
        let loser = FeedbackId(unsigned(&row, "loser")?);
        for note in decode::<Vec<u64>>(&text(&row, "moved_notes_json")?)? {
            homes.entry(note).or_insert(loser);
        }
    }
    let returned: Vec<u64> = notes
        .iter()
        .copied()
        .filter(|note| homes.get(note).is_some_and(|home| absorbed.holds(*home)))
        .collect();
    move_notes(db, &returned, absorbed.item).await
}

async fn move_notes(
    db: &dyn Database,
    notes: &[u64],
    to: FeedbackId,
) -> Result<(), FeedbackStoreError> {
    for notes in notes.chunks(IDS_PER_STATEMENT) {
        let ids = notes
            .iter()
            .map(|id| int(*id))
            .collect::<Result<Vec<_>, _>>()?;
        db.update(EVENTS)
            .filter(Box::new(where_in("id", ids)))
            .value("item_id", int(to.0)?)
            .execute(db)
            .await?;
    }
    Ok(())
}

/// Set the loser merged into the survivor and link it as a duplicate; returns whether the link
/// is new.
async fn mark_merged(
    db: &dyn Database,
    loser: FeedbackId,
    survivor: FeedbackId,
    actor: Actor,
    now_ms: u64,
) -> Result<bool, FeedbackStoreError> {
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
    let added = db
        .insert("feedback_links")
        .value("from_id", int(loser.0)?)
        .value("to_id", int(survivor.0)?)
        .value("kind", "duplicate")
        .or_ignore()
        .execute_count(db)
        .await?;
    Ok(added > 0)
}

/// Refuse when another process changed an item's status, as by a merge, since it was read.
async fn unchanged(db: &dyn Database, items: &[&FeedbackItem]) -> Result<(), FeedbackStoreError> {
    for item in items {
        if item_status(db, item.id).await? != item.status {
            return Err(FeedbackStoreError::Conflict(item.id));
        }
    }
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

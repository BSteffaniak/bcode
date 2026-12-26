//! Changes to an item after it was recorded: its text, notes, answers to triage questions, the
//! fields and facets a person sets, and removing attachments.
//!
//! Each change is one transaction that updates the item and records the change in its history.
//! Changes that make earlier triage stale queue the item for triage again in the same
//! transaction: editing the text of an item that was triaged or had triage asked for, and
//! answering a triage question, unless the caller says otherwise. Other changes queue it only
//! when asked.

use std::path::Path;

use bcode_feedback_models::{
    Actor, AnswerFeedbackRequest, DetachFeedbackRequest, EditFeedbackRequest, FeedbackChange,
    FeedbackId, FeedbackItem, FeedbackValidationError, MAX_EVENTS, MAX_FACETS, MAX_TAGS,
    NoteFeedbackRequest, TriageDispatchState, TriageOverrides, TriageState, UpdateFeedbackRequest,
};
use switchy_database::query::FilterableQuery as _;
use switchy_database::{Database, TransactionMode};

use crate::database::block_on;
use crate::{EVENTS, FeedbackStore, FeedbackStoreError, OVERRIDES, dispatch, int, log};

impl FeedbackStore {
    /// Replace an item's text, as the person, keeping the previous wording in its history.
    ///
    /// Triage runs again when `retriage` says so, or by default when the item was triaged or
    /// triage was asked for. An unchanged text changes nothing, unless `retriage` asks for
    /// triage, which then runs again.
    ///
    /// # Errors
    /// * [`FeedbackStoreError::Invalid`] for empty or oversized text, or a full history.
    /// * [`FeedbackStoreError::NotFound`] for an unknown item, or a database error.
    pub fn edit(
        &self,
        request: &EditFeedbackRequest,
        now_ms: u64,
    ) -> Result<FeedbackItem, FeedbackStoreError> {
        request.validate()?;
        let item = self.get(request.id)?;
        if item.text == request.text {
            if request.retriage != Some(true) {
                return Ok(item);
            }
            return self.change(&item, now_ms, async |tx| {
                requeue(tx, item.id, true, "asked to triage again", now_ms).await
            });
        }
        let retriage = request.retriage.unwrap_or_else(|| triage_was_wanted(&item));
        self.change(&item, now_ms, async |tx| {
            tx.update("feedback_items")
                .where_eq("id", int(item.id.0)?)
                .value("text", request.text.as_str())
                .execute(tx)
                .await?;
            log(
                tx,
                item.id,
                Actor::User,
                &FeedbackChange::Edited {
                    previous: item.text.clone(),
                    text: request.text.clone(),
                },
                now_ms,
            )
            .await?;
            requeue(tx, item.id, retriage, "the text was edited", now_ms).await
        })
    }

    /// Add a note to an item's history; triage runs again only when asked.
    ///
    /// # Errors
    /// * [`FeedbackStoreError::Invalid`] for an empty or oversized note, or a full history.
    /// * [`FeedbackStoreError::NotFound`] for an unknown item, or a database error.
    pub fn note(
        &self,
        request: &NoteFeedbackRequest,
        now_ms: u64,
    ) -> Result<FeedbackItem, FeedbackStoreError> {
        request.validate()?;
        let item = self.get(request.id)?;
        self.change(&item, now_ms, async |tx| {
            log(
                tx,
                item.id,
                request.actor,
                &FeedbackChange::Note {
                    text: request.text.clone(),
                },
                now_ms,
            )
            .await?;
            requeue(tx, item.id, request.retriage, "a note was added", now_ms).await
        })
    }

    /// Answer one of an item's unanswered triage questions, as the person. Triage runs again
    /// with the answer unless `retriage` is `Some(false)`.
    ///
    /// # Errors
    /// * [`FeedbackStoreError::Forbidden`] when the item has no unanswered question, has more
    ///   than one and none was chosen, or the chosen one does not exist.
    /// * [`FeedbackStoreError::Invalid`] for an empty or oversized answer, or a full history.
    /// * [`FeedbackStoreError::NotFound`] for an unknown item, or a database error.
    pub fn answer(
        &self,
        request: &AnswerFeedbackRequest,
        now_ms: u64,
    ) -> Result<FeedbackItem, FeedbackStoreError> {
        request.validate()?;
        let item = self.get(request.id)?;
        let unanswered = item.unanswered_questions();
        let question = match (request.question, unanswered.as_slice()) {
            (_, []) => {
                return Err(FeedbackStoreError::Forbidden(
                    "this item has no unanswered question",
                ));
            }
            (None, [only]) => (*only).to_owned(),
            (None, _) => {
                return Err(FeedbackStoreError::Forbidden(
                    "this item has several unanswered questions; choose one by number",
                ));
            }
            (Some(number), questions) => usize::try_from(number)
                .ok()
                .and_then(|number| number.checked_sub(1))
                .and_then(|index| questions.get(index))
                .map(|question| (*question).to_owned())
                .ok_or(FeedbackStoreError::Forbidden(
                    "no unanswered question has that number",
                ))?,
        };
        let retriage = request.retriage.unwrap_or(true);
        self.change(&item, now_ms, async |tx| {
            log(
                tx,
                item.id,
                Actor::User,
                &FeedbackChange::Answered {
                    question: question.clone(),
                    answer: request.answer.clone(),
                },
                now_ms,
            )
            .await?;
            requeue(
                tx,
                item.id,
                retriage,
                "a triage question was answered",
                now_ms,
            )
            .await
        })
    }

    /// Set fields and facets as the person. Fields set this way win over triage until cleared;
    /// adding or removing tags sets the whole resulting tag set.
    ///
    /// # Errors
    /// * [`FeedbackStoreError::Invalid`] for out-of-bounds values, too many tags or facets, or a
    ///   full history.
    /// * [`FeedbackStoreError::Forbidden`] for an empty request.
    /// * [`FeedbackStoreError::NotFound`] for an unknown item, or a database error.
    pub fn update(
        &self,
        request: &UpdateFeedbackRequest,
        now_ms: u64,
    ) -> Result<FeedbackItem, FeedbackStoreError> {
        request.validate()?;
        if request.is_empty() {
            return Err(FeedbackStoreError::Forbidden("nothing to change"));
        }
        let item = self.get(request.id)?;
        let mut set = request.set.clone();
        if !request.add_tags.is_empty() || !request.remove_tags.is_empty() {
            let mut tags = set.tags.take().unwrap_or_else(|| {
                item.triage
                    .as_ref()
                    .map_or_default(|triage| triage.tags.clone())
            });
            tags.extend(request.add_tags.iter().cloned());
            tags.retain(|tag| !request.remove_tags.contains(tag));
            if tags.len() > MAX_TAGS {
                return Err(FeedbackValidationError::TooManyTags.into());
            }
            set.tags = Some(tags);
        }
        let mut overrides = item.overrides.clone();
        overrides.clear(&request.clear);
        overrides.merge(&set);
        let kept = item
            .facets
            .iter()
            .filter(|facet| {
                !request.remove_facets.contains(&facet.key)
                    && !request.set_facets.iter().any(|new| new.key == facet.key)
            })
            .count();
        if kept + request.set_facets.len() > MAX_FACETS {
            return Err(FeedbackValidationError::TooManyFacets.into());
        }
        self.change(&item, now_ms, async |tx| {
            save_overrides(tx, item.id, &overrides).await?;
            if !request.clear.is_empty() {
                log(
                    tx,
                    item.id,
                    Actor::User,
                    &FeedbackChange::FieldsCleared {
                        fields: request.clear.clone(),
                    },
                    now_ms,
                )
                .await?;
            }
            if !set.is_empty() {
                log(
                    tx,
                    item.id,
                    Actor::User,
                    &FeedbackChange::FieldsSet {
                        fields: set.clone(),
                    },
                    now_ms,
                )
                .await?;
            }
            change_facets(tx, item.id, request, now_ms).await?;
            requeue(tx, item.id, request.retriage, "fields were changed", now_ms).await
        })
    }

    /// Remove an attachment, as the person, and delete its stored copy.
    ///
    /// # Errors
    /// * [`FeedbackStoreError::Forbidden`] when an agent asks (only people remove attachments),
    ///   or the item has no attachment with that number.
    /// * [`FeedbackStoreError::NotFound`] for an unknown item.
    /// * [`FeedbackStoreError::Invalid`] for a full history, or a database error.
    pub fn detach(
        &self,
        request: &DetachFeedbackRequest,
        now_ms: u64,
    ) -> Result<FeedbackItem, FeedbackStoreError> {
        if request.actor != Actor::User {
            return Err(FeedbackStoreError::Forbidden(
                "only a person can remove an attachment",
            ));
        }
        let item = self.get(request.id)?;
        let attachment = item
            .attachments
            .iter()
            .find(|attachment| attachment.ordinal == request.ordinal)
            .cloned()
            .ok_or(FeedbackStoreError::Forbidden(
                "no attachment of this item has that number",
            ))?;
        let changed = self.change(&item, now_ms, async |tx| {
            tx.delete("feedback_attachments")
                .where_eq("item_id", int(item.id.0)?)
                .where_eq("ordinal", i64::from(attachment.ordinal))
                .execute(tx)
                .await?;
            log(
                tx,
                item.id,
                request.actor,
                &FeedbackChange::Detached {
                    ordinal: attachment.ordinal,
                    name: attachment.name.clone(),
                },
                now_ms,
            )
            .await
        })?;
        // The row is gone, so nothing refers to the copy; a failed removal only leaks space.
        crate::attachments::remove(Path::new(&attachment.path));
        Ok(changed)
    }

    /// Run `apply` in one transaction that also refuses a full history and stamps the item.
    fn change(
        &self,
        item: &FeedbackItem,
        now_ms: u64,
        apply: impl AsyncFnOnce(&dyn Database) -> Result<(), FeedbackStoreError>,
    ) -> Result<FeedbackItem, FeedbackStoreError> {
        block_on(async {
            let tx = self
                .database
                .begin_transaction_with_mode(TransactionMode::Immediate)
                .await?;
            let recorded = tx
                .select(EVENTS)
                .columns(&["id"])
                .where_eq("item_id", int(item.id.0)?)
                .limit(MAX_EVENTS)
                .execute(&*tx)
                .await?;
            if recorded.len() >= MAX_EVENTS {
                tx.rollback().await?;
                return Err(FeedbackValidationError::HistoryFull.into());
            }
            if let Err(error) = apply(&*tx).await {
                tx.rollback().await?;
                return Err(error);
            }
            tx.update("feedback_items")
                .where_eq("id", int(item.id.0)?)
                .value("updated_at_ms", int(now_ms)?)
                .execute(&*tx)
                .await?;
            tx.commit().await?;
            Ok(())
        })?;
        self.get(item.id)
    }
}

/// Remove and set `request`'s facets of `id`, recording each change.
async fn change_facets(
    tx: &dyn Database,
    id: FeedbackId,
    request: &UpdateFeedbackRequest,
    now_ms: u64,
) -> Result<(), FeedbackStoreError> {
    for key in &request.remove_facets {
        let removed = tx
            .delete("feedback_facets")
            .where_eq("item_id", int(id.0)?)
            .where_eq("key", key.as_str())
            .execute(tx)
            .await?;
        if !removed.is_empty() {
            log(
                tx,
                id,
                Actor::User,
                &FeedbackChange::FacetRemoved { key: key.clone() },
                now_ms,
            )
            .await?;
        }
    }
    for facet in &request.set_facets {
        tx.delete("feedback_facets")
            .where_eq("item_id", int(id.0)?)
            .where_eq("key", facet.key.as_str())
            .execute(tx)
            .await?;
        tx.insert("feedback_facets")
            .value("item_id", int(id.0)?)
            .value("key", facet.key.as_str())
            .value("value", facet.value.as_str())
            .value("sensitive", i64::from(facet.sensitive))
            .execute(tx)
            .await?;
        log(
            tx,
            id,
            Actor::User,
            &FeedbackChange::FacetSet {
                facet: facet.clone(),
            },
            now_ms,
        )
        .await?;
    }
    Ok(())
}

/// Whether triage was wanted for `item`: it was triaged, or triage was asked for and not
/// skipped.
fn triage_was_wanted(item: &FeedbackItem) -> bool {
    item.triage_state == TriageState::Triaged
        || item
            .triage_dispatch
            .as_ref()
            .is_some_and(|dispatch| dispatch.state != TriageDispatchState::Skipped)
}

/// Queue `id` for triage again when `retriage`, recording why.
async fn requeue(
    database: &dyn Database,
    id: FeedbackId,
    retriage: bool,
    reason: &str,
    now_ms: u64,
) -> Result<(), FeedbackStoreError> {
    if !retriage {
        return Ok(());
    }
    log(
        database,
        id,
        Actor::User,
        &FeedbackChange::RetriageRequested {
            reason: reason.to_owned(),
        },
        now_ms,
    )
    .await?;
    dispatch::queue(database, id, now_ms).await
}

/// Store the fields a person set, removing the row when none are.
async fn save_overrides(
    database: &dyn Database,
    id: FeedbackId,
    overrides: &TriageOverrides,
) -> Result<(), FeedbackStoreError> {
    database
        .delete(OVERRIDES)
        .where_eq("item_id", int(id.0)?)
        .execute(database)
        .await?;
    if overrides.is_empty() {
        return Ok(());
    }
    let json = serde_json::to_string(overrides)
        .map_err(|error| FeedbackStoreError::Corrupt(error.to_string()))?;
    database
        .insert(OVERRIDES)
        .value("item_id", int(id.0)?)
        .value("overrides_json", json)
        .execute(database)
        .await?;
    Ok(())
}

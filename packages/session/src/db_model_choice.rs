//! The last model change of a session that no skill made.
//!
//! An extension projection with one row, so that the model to return to when a skill ends is read
//! without passing over the changes skills made since. A checkpoint behind the canonical tail is
//! left by a build that does not maintain the projection. Readers then look at the model changes
//! after it, newest first, through the event-type index, and never replay or mutate the session.

use bcode_session_models::{SessionEvent, SessionEventKind, SessionId};
use switchy::database::Database;
use switchy::database::query::{FilterableQuery as _, SortDirection};
use switchy::database::schema::{Column, DataType, create_table};

use crate::db::{SessionDbError, SessionDbResult};
use crate::db_event_store::{last_sequence, seq_to_value, strict_event_from_row};
use crate::db_row::required_non_negative_u64;
use crate::storage_upgrade::{
    AdditiveSchemaOperation, ExtensionProjection, SchemaStep, maintained_through,
};

const TABLE: &str = "model_choice";

/// Identifies the only row.
const ROW: i64 = 1;

/// Model changes decoded per page of a read behind the projection.
const PAGE_EVENTS: usize = 32;

/// The schema step that stores this projection.
pub const SCHEMA_STEP: SchemaStep = SchemaStep {
    id: "model_choice.table",
    feature: "model_choice",
    operation: create_model_choice_table,
};

fn column(name: &str) -> Column {
    Column {
        name: name.into(),
        data_type: DataType::BigInt,
        nullable: false,
        auto_increment: false,
        default: None,
    }
}

fn create_model_choice_table() -> AdditiveSchemaOperation {
    AdditiveSchemaOperation::CreateTable(
        create_table(TABLE)
            .if_not_exists(true)
            .column(column("projection_id"))
            .primary_key("projection_id")
            .column(column("changed_event_seq")),
    )
}

/// Whether `kind` changes the model, and no skill made the change.
pub const fn is_choice(kind: &SessionEventKind) -> bool {
    matches!(kind, SessionEventKind::ModelChanged { selection_source, .. } if !selection_source.is_from_skill())
}

/// Keeps the sequence of the last model change that no skill made.
pub struct ModelChoice;

impl ExtensionProjection for ModelChoice {
    fn id(&self) -> &'static str {
        "model_choice"
    }

    fn version(&self) -> u32 {
        1
    }

    fn seed<'a>(
        &'a self,
        db: &'a dyn Database,
        session_id: SessionId,
    ) -> std::pin::Pin<Box<dyn Future<Output = SessionDbResult<bool>> + Send + 'a>> {
        Box::pin(async move {
            if let Some(event) = newest_choice_after(db, session_id, None).await? {
                self.project(db, &event).await?;
            }
            Ok(true)
        })
    }

    fn project<'a>(
        &'a self,
        db: &'a dyn Database,
        event: &'a SessionEvent,
    ) -> std::pin::Pin<Box<dyn Future<Output = SessionDbResult<()>> + Send + 'a>> {
        Box::pin(async move {
            if is_choice(&event.kind) {
                db.upsert(TABLE)
                    .unique(&["projection_id"])
                    .value("projection_id", ROW)
                    .value("changed_event_seq", seq_to_value(event.sequence))
                    .execute(db)
                    .await?;
            }
            Ok(())
        })
    }

    fn reset<'a>(
        &'a self,
        db: &'a dyn Database,
    ) -> std::pin::Pin<Box<dyn Future<Output = SessionDbResult<()>> + Send + 'a>> {
        Box::pin(async move {
            db.delete(TABLE).execute(db).await?;
            Ok(())
        })
    }
}

/// The newest choice after `after`, passing over the changes skills made since.
async fn newest_choice_after(
    db: &dyn Database,
    session_id: SessionId,
    after: Option<u64>,
) -> SessionDbResult<Option<SessionEvent>> {
    let mut before = None;
    loop {
        let mut select = db
            .select("events")
            .columns(&["event_seq", "payload"])
            .where_eq("event_type", "model_changed")
            .sort("event_seq", SortDirection::Desc)
            .limit(PAGE_EVENTS);
        if let Some(after) = after {
            select = select.where_gt("event_seq", seq_to_value(after));
        }
        if let Some(before) = before {
            select = select.where_lt("event_seq", seq_to_value(before));
        }
        let rows = select.execute(db).await?;
        for row in &rows {
            let event = strict_event_from_row(row, session_id)?;
            if is_choice(&event.kind) {
                return Ok(Some(event));
            }
            before = Some(event.sequence);
        }
        if rows.len() < PAGE_EVENTS {
            return Ok(None);
        }
    }
}

/// The last model change that no skill made, at the canonical tail.
///
/// # Errors
/// A checkpoint ahead of the tail, a row that names no such event, malformed rows or events, or
/// database failures.
pub async fn last_model_choice(
    db: &dyn Database,
    session_id: SessionId,
) -> SessionDbResult<Option<SessionEvent>> {
    // The checkpoint first, as in `db_active_skills`: history only grows between these reads.
    let checkpoint = maintained_through(db, &ModelChoice).await?;
    let tail = last_sequence(db).await?;
    let projected_through = checkpoint
        .as_ref()
        .and_then(|checkpoint| checkpoint.last_event_seq);
    if projected_through > tail {
        return Err(SessionDbError::ProjectionStale {
            projection: ModelChoice.id(),
            checkpoint: projected_through,
            expected: tail.unwrap_or(0),
        });
    }
    if projected_through < tail
        && let Some(event) = newest_choice_after(db, session_id, projected_through).await?
    {
        return Ok(Some(event));
    }
    if checkpoint.is_none() {
        return Ok(None);
    }
    let Some(row) = db
        .select(TABLE)
        .columns(&["changed_event_seq"])
        .where_eq("projection_id", ROW)
        .execute_first(db)
        .await?
    else {
        return Ok(None);
    };
    let sequence = required_non_negative_u64(&row, "changed_event_seq")?;
    let invalid = || SessionDbError::InvalidRow {
        column: format!("{TABLE}.changed_event_seq"),
    };
    let row = db
        .select("events")
        .columns(&["event_seq", "payload"])
        .where_eq("event_seq", seq_to_value(sequence))
        .execute_first(db)
        .await?
        .ok_or_else(invalid)?;
    let event = strict_event_from_row(&row, session_id)?;
    if is_choice(&event.kind) {
        Ok(Some(event))
    } else {
        Err(invalid())
    }
}

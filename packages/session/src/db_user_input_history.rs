//! The user's own inputs, for composer input history and `has_user_message`.
//!
//! Every feature-era build maintains the base `input_messages` table, which indexes every accepted
//! submission, including those a producer submitted for the session (a host notification, an
//! observer follow-up, a workflow turn). This extension projection indexes only the inputs the
//! user wrote, so it is a new projection beside the base one rather than a change to it: older
//! builds keep maintaining `input_messages`, and this build maintains both.
//!
//! Rows appended by a build that does not maintain this projection lie after its checkpoint until
//! the next write open catches it up. Readers take those rows from `input_messages`, which cannot
//! tell producer submissions apart, and a session this build never caught up reads entirely from
//! `input_messages`. Reads therefore stay bounded and never replay or mutate the session.

use bcode_session_models::{SessionEvent, SessionInputHistoryEntry};
use switchy::database::Database;
use switchy::database::query::{FilterableQuery as _, SortDirection};
use switchy::database::schema::{Column, DataType, create_table};

use crate::db::SessionDbResult;
use crate::db_event_store::{event_created_at_ms, seq_to_value};
use crate::db_projection_row::input_history_entry_from_row;
use crate::storage_upgrade::{
    AdditiveSchemaOperation, Checkpoint, ExtensionProjection, SchemaStep, maintained_through,
};

/// The base input-history table every feature-era build maintains.
const BASE_TABLE: &str = "input_messages";
/// This projection's table.
const TABLE: &str = "user_input_messages";
const COLUMNS: &[&str] = &["event_seq", "created_at_ms", "text"];

/// The schema step that stores this projection.
pub const SCHEMA_STEP: SchemaStep = SchemaStep {
    id: "user_input_history.table",
    feature: "user_input_history",
    operation: create_user_input_table,
};

fn column(name: &str, data_type: DataType, nullable: bool) -> Column {
    Column {
        name: name.into(),
        data_type,
        nullable,
        auto_increment: false,
        default: None,
    }
}

fn create_user_input_table() -> AdditiveSchemaOperation {
    AdditiveSchemaOperation::CreateTable(
        create_table(TABLE)
            .if_not_exists(true)
            .column(column("event_seq", DataType::Int, false))
            .primary_key("event_seq")
            .column(column("created_at_ms", DataType::Int, true))
            .column(column("text", DataType::Text, false)),
    )
}

/// Indexes the inputs the user wrote, leaving out producer submissions.
pub struct UserInputHistory;

impl ExtensionProjection for UserInputHistory {
    fn id(&self) -> &'static str {
        "user_input_history"
    }

    fn version(&self) -> u32 {
        1
    }

    fn project<'a>(
        &'a self,
        db: &'a dyn Database,
        event: &'a SessionEvent,
    ) -> std::pin::Pin<Box<dyn Future<Output = SessionDbResult<()>> + Send + 'a>> {
        Box::pin(async move {
            if let Some(text) = crate::user_input_text(&event.kind) {
                db.insert(TABLE)
                    .value("event_seq", seq_to_value(event.sequence))
                    .value("created_at_ms", seq_to_value(event_created_at_ms(event)))
                    .value("text", text.to_owned())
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

/// This projection's checkpoint, when the session maintains it.
///
/// Its `last_event_seq` is the last event the projection classified; base rows after it (all
/// rows when it is `None`, or without a checkpoint) are unclassified.
async fn coverage(db: &dyn Database) -> SessionDbResult<Option<Checkpoint>> {
    maintained_through(db, &UserInputHistory).await
}

fn classified_through(coverage: Option<&Checkpoint>) -> Option<u64> {
    coverage.and_then(|checkpoint| checkpoint.last_event_seq)
}

/// Base rows after `classified_through`, which this projection has not classified.
async fn unclassified(
    db: &dyn Database,
    classified_through: Option<u64>,
    direction: SortDirection,
    before: Option<u64>,
    limit: Option<usize>,
) -> SessionDbResult<Vec<SessionInputHistoryEntry>> {
    let mut select = db
        .select(BASE_TABLE)
        .columns(COLUMNS)
        .sort("input_seq", direction);
    if let Some(through) = classified_through {
        select = select.where_gt("event_seq", seq_to_value(through));
    }
    if let Some(before) = before {
        select = select.where_lt("event_seq", seq_to_value(before));
    }
    if let Some(limit) = limit {
        select = select.limit(limit);
    }
    let rows = select.execute(db).await?;
    rows.iter().map(input_history_entry_from_row).collect()
}

async fn classified(
    db: &dyn Database,
    direction: SortDirection,
    before: Option<u64>,
    limit: Option<usize>,
) -> SessionDbResult<Vec<SessionInputHistoryEntry>> {
    let mut select = db
        .select(TABLE)
        .columns(COLUMNS)
        .sort("event_seq", direction);
    if let Some(before) = before {
        select = select.where_lt("event_seq", seq_to_value(before));
    }
    if let Some(limit) = limit {
        select = select.limit(limit);
    }
    let rows = select.execute(db).await?;
    rows.iter().map(input_history_entry_from_row).collect()
}

/// The user's inputs, oldest first.
///
/// # Errors
/// Database failures or malformed rows.
pub async fn input_history(db: &dyn Database) -> SessionDbResult<Vec<SessionInputHistoryEntry>> {
    let Some(coverage) = coverage(db).await? else {
        return unclassified(db, None, SortDirection::Asc, None, None).await;
    };
    let mut entries = classified(db, SortDirection::Asc, None, None).await?;
    entries
        .extend(unclassified(db, coverage.last_event_seq, SortDirection::Asc, None, None).await?);
    Ok(entries)
}

/// One bounded newest-first page of the user's inputs before `before_sequence`.
///
/// # Errors
/// Database failures or malformed rows.
pub async fn input_history_page(
    db: &dyn Database,
    before_sequence: Option<u64>,
    limit: usize,
) -> SessionDbResult<Vec<SessionInputHistoryEntry>> {
    let coverage = coverage(db).await?;
    let mut entries = unclassified(
        db,
        classified_through(coverage.as_ref()),
        SortDirection::Desc,
        before_sequence,
        Some(limit),
    )
    .await?;
    if coverage.is_some() && entries.len() < limit {
        entries.extend(
            classified(
                db,
                SortDirection::Desc,
                before_sequence,
                Some(limit - entries.len()),
            )
            .await?,
        );
    }
    Ok(entries)
}

/// Whether the user has written at least one input.
///
/// # Errors
/// Database failures or malformed rows.
pub async fn has_user_input(db: &dyn Database) -> SessionDbResult<bool> {
    let coverage = coverage(db).await?;
    if coverage.is_some()
        && !classified(db, SortDirection::Asc, None, Some(1))
            .await?
            .is_empty()
    {
        return Ok(true);
    }
    Ok(!unclassified(
        db,
        classified_through(coverage.as_ref()),
        SortDirection::Asc,
        None,
        Some(1),
    )
    .await?
    .is_empty())
}

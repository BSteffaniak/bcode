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

use bcode_session_models::{
    SESSION_INPUT_HISTORY_PAGE_BYTES, SESSION_INPUT_HISTORY_PAGE_ENTRIES, SessionEvent,
    SessionInputHistoryEntry, SessionInputHistoryPage,
};
use switchy::database::query::{FilterableQuery as _, SortDirection, byte_length, identifier};
use switchy::database::schema::{Column, DataType, create_table};
use switchy::database::{Database, Row};

use crate::db::SessionDbResult;
use crate::db_event_store::{event_created_at_ms, seq_to_value};
use crate::db_projection_row::input_history_entry_from_row;
use crate::db_row::{i64_to_u64, required_i64};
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

/// Which rows of a table to read, and how much of each.
#[derive(Clone, Copy)]
struct Slice {
    /// Read the length of each text instead of the text.
    sizes: bool,
    /// Lowest sequence, inclusive.
    from: Option<u64>,
    /// Highest sequence, exclusive.
    before: Option<u64>,
    direction: SortDirection,
    limit: Option<usize>,
}

impl Slice {
    const fn entries(before: Option<u64>, direction: SortDirection, limit: Option<usize>) -> Self {
        Self {
            sizes: false,
            from: None,
            before,
            direction,
            limit,
        }
    }

    async fn read(self, db: &dyn Database, table: &'static str) -> SessionDbResult<Vec<Row>> {
        // `event_seq` is indexed in both tables, so that a limited read touches only its rows.
        let mut select = db.select(table).sort("event_seq", self.direction);
        select = if self.sizes {
            select
                .project_as(identifier("event_seq"), "event_seq")
                .project_as(byte_length(identifier("text")), "bytes")
        } else {
            select.columns(COLUMNS)
        };
        if let Some(from) = self.from {
            select = select.where_gte("event_seq", seq_to_value(from));
        }
        if let Some(before) = self.before {
            select = select.where_lt("event_seq", seq_to_value(before));
        }
        if let Some(limit) = self.limit {
            select = select.limit(limit);
        }
        Ok(select.execute(db).await?)
    }
}

/// Rows that the projection classified, and base rows after its checkpoint, which it has not.
async fn read(
    db: &dyn Database,
    coverage: Option<&Checkpoint>,
    slice: Slice,
) -> SessionDbResult<Vec<Row>> {
    let first_unclassified = classified_through(coverage).map(|through| through.saturating_add(1));
    let unclassified = Slice {
        from: slice.from.max(first_unclassified),
        ..slice
    };
    if coverage.is_none() {
        return unclassified.read(db, BASE_TABLE).await;
    }
    let (first, second) = match slice.direction {
        SortDirection::Asc => ((slice, TABLE), (unclassified, BASE_TABLE)),
        SortDirection::Desc => ((unclassified, BASE_TABLE), (slice, TABLE)),
    };
    let mut rows = first.0.read(db, first.1).await?;
    let remaining = slice.limit.map(|limit| limit.saturating_sub(rows.len()));
    if remaining != Some(0) {
        let rest = Slice {
            limit: remaining,
            ..second.0
        };
        rows.extend(rest.read(db, second.1).await?);
    }
    Ok(rows)
}

fn entries(rows: &[Row]) -> SessionDbResult<Vec<SessionInputHistoryEntry>> {
    rows.iter().map(input_history_entry_from_row).collect()
}

/// The user's inputs, oldest first.
///
/// # Errors
/// Database failures or malformed rows.
pub async fn input_history(db: &dyn Database) -> SessionDbResult<Vec<SessionInputHistoryEntry>> {
    let coverage = coverage(db).await?;
    let all = Slice::entries(None, SortDirection::Asc, None);
    entries(&read(db, coverage.as_ref(), all).await?)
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
    let page = Slice::entries(before_sequence, SortDirection::Desc, Some(limit));
    entries(&read(db, coverage.as_ref(), page).await?)
}

/// The newest inputs before `before` that `limits` allows.
///
/// Reads the lengths of the candidates first, so that no text beyond the limit is read.
///
/// # Errors
/// Database failures or malformed rows.
pub async fn input_history_window(
    db: &dyn Database,
    before: Option<u64>,
    limits: InputHistoryLimits,
) -> SessionDbResult<SessionInputHistoryPage> {
    let coverage = coverage(db).await?;
    let candidates = Slice {
        sizes: true,
        ..Slice::entries(
            before,
            SortDirection::Desc,
            Some(limits.entries.saturating_add(1)),
        )
    };
    let sizes = read(db, coverage.as_ref(), candidates)
        .await?
        .iter()
        .map(|row| {
            Ok((
                required_i64(row, "event_seq").map(i64_to_u64)?,
                required_i64(row, "bytes").map(i64_to_u64)?,
            ))
        })
        .collect::<SessionDbResult<Vec<_>>>()?;
    let (count, older_before) = limits.apply(&sizes);
    let entries = if let [(newest, _), ..] = sizes[..count] {
        let window = Slice {
            from: Some(sizes[count - 1].0),
            // Nothing newer than the candidates, whose lengths are not known.
            ..Slice::entries(
                Some(newest.saturating_add(1)),
                SortDirection::Asc,
                Some(count),
            )
        };
        entries(&read(db, coverage.as_ref(), window).await?)?
    } else {
        Vec::new()
    };
    Ok(SessionInputHistoryPage {
        entries,
        older_before,
    })
}

/// How much of the input history to read at once.
#[derive(Debug, Clone, Copy)]
pub struct InputHistoryLimits {
    entries: usize,
    bytes: u64,
    /// Read the newest prompt also when it is longer than `bytes`.
    at_least_one: bool,
}

impl InputHistoryLimits {
    /// What an attachment carries. A prompt that is too long for it is left to a page.
    pub const ATTACH: Self = Self {
        entries: SESSION_INPUT_HISTORY_PAGE_ENTRIES,
        bytes: SESSION_INPUT_HISTORY_PAGE_BYTES as u64,
        at_least_one: false,
    };
    /// What a page carries. It always gets further, however long a prompt is.
    pub const PAGE: Self = Self {
        at_least_one: true,
        ..Self::ATTACH
    };

    /// How many of `newest_first`, given by sequence and length, fit, and the sequence that the
    /// others come before, if any are left.
    pub fn apply(self, newest_first: &[(u64, u64)]) -> (usize, Option<u64>) {
        let mut total = 0_u64;
        let count = newest_first
            .iter()
            .take(self.entries)
            .enumerate()
            .take_while(|(index, (_, bytes))| {
                total = total.saturating_add(*bytes);
                total <= self.bytes || (self.at_least_one && *index == 0)
            })
            .count();
        let older_before = newest_first
            .get(count)
            .map(|(next, _)| next.saturating_add(1));
        (count, older_before)
    }
}

/// Whether the user has written at least one input.
///
/// # Errors
/// Database failures or malformed rows.
pub async fn has_user_input(db: &dyn Database) -> SessionDbResult<bool> {
    let coverage = coverage(db).await?;
    let any = Slice {
        sizes: true,
        ..Slice::entries(None, SortDirection::Asc, Some(1))
    };
    Ok(!read(db, coverage.as_ref(), any).await?.is_empty())
}

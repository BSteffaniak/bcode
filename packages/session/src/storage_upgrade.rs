//! Bring a session up to the schema and extension projections this build maintains.
//!
//! Schema steps only add, and extension projections catch up from their own checkpoints, so
//! neither records a storage feature: upgrading never narrows which builds can use a session.

use std::collections::{BTreeMap, BTreeSet};

use bcode_session_models::{SessionEvent, SessionId};
use switchy::database::schema::{Column, CreateIndexStatement, CreateTableStatement, alter_table};
use switchy::database::{Database, DatabaseValue, Row, query::FilterableQuery as _};

use crate::db::{SessionDbError, SessionDbResult};
use crate::db_event_store::{last_sequence, seq_to_value};
use crate::db_row::required_string;

const SCHEMA_STEP_TABLE: &str = "__bcode_session_schema_steps";
const CHECKPOINT_TABLE: &str = "projection_checkpoints";

/// Events projected per catch-up transaction.
pub const CATCH_UP_PAGE_EVENTS: usize = 256;

/// A schema change that only adds, so builds that do not know it keep working.
pub enum AdditiveSchemaOperation {
    /// A new table.
    CreateTable(CreateTableStatement<'static>),
    /// A new column, which must be nullable or have a default so other builds' inserts succeed.
    AddColumn {
        /// The existing table.
        table: &'static str,
        /// The new column.
        column: Column,
    },
    /// A new index that no append depends on for correctness.
    CreateIndex(CreateIndexStatement<'static>),
}

impl AdditiveSchemaOperation {
    fn validate(&self, step: &str) -> SessionDbResult<()> {
        match self {
            Self::AddColumn { table, column } if !column.nullable && column.default.is_none() => {
                Err(SessionDbError::MigrationHistoryIncompatible {
                    reason: format!(
                        "schema step {step} adds {table}.{} without a default; other builds could \
                         no longer insert rows",
                        column.name
                    ),
                })
            }
            Self::CreateTable(_) | Self::AddColumn { .. } | Self::CreateIndex(_) => Ok(()),
        }
    }

    pub(crate) async fn execute(self, db: &dyn Database) -> SessionDbResult<()> {
        match self {
            Self::CreateTable(statement) => statement.execute(db).await?,
            Self::AddColumn { table, column } => {
                alter_table(table)
                    .add_column(
                        column.name,
                        column.data_type,
                        column.nullable,
                        column.default,
                    )
                    .execute(db)
                    .await?;
            }
            Self::CreateIndex(statement) => statement.execute(db).await?,
        }
        Ok(())
    }
}

/// An additive schema change owned by a storage feature.
#[derive(Clone, Copy)]
pub struct SchemaStep {
    /// Stable identifier, recorded when applied; never reused.
    pub id: &'static str,
    /// The storage feature whose data the step stores.
    pub feature: &'static str,
    /// Build the operation.
    pub operation: fn() -> AdditiveSchemaOperation,
}

/// Every schema step this build maintains, in application order.
pub const SCHEMA_STEPS: &[SchemaStep] = &[
    crate::db_user_input_history::SCHEMA_STEP,
    crate::db_durable_interaction_storage::SCHEMA_STEPS[0],
    crate::db_durable_interaction_storage::SCHEMA_STEPS[1],
    crate::db_durable_interaction_storage::SCHEMA_STEPS[2],
    crate::db_durable_interaction_storage::SCHEMA_STEPS[3],
    crate::db_durable_interaction_storage::SCHEMA_STEPS[4],
    crate::db_durable_interaction_storage::SCHEMA_STEPS[5],
    crate::db_durable_interaction_storage::SCHEMA_STEPS[6],
    crate::db_durable_interaction_storage::SCHEMA_STEPS[7],
    crate::db_durable_interaction_storage::SCHEMA_STEPS[8],
    crate::db_active_skills::SCHEMA_STEP,
    crate::db_work_submissions::SCHEMA_STEPS[0],
    crate::db_work_submissions::SCHEMA_STEPS[1],
    crate::db_model_choice::SCHEMA_STEP,
];

/// A projection added after writer epoch 31, maintained by the builds that know it.
///
/// A changed projection is a new identifier, never a new version of an existing one, so builds
/// that know only the earlier one keep maintaining it.
pub trait ExtensionProjection: Send + Sync {
    /// Stable identifier, used as its checkpoint name.
    fn id(&self) -> &'static str;
    /// The version of its stored shape.
    fn version(&self) -> u32;
    /// The storage feature that every event it projects records, when there is one.
    ///
    /// A session that does not record the feature holds no such event, so its catch-up starts at
    /// the canonical tail without reading history. In one that does, a missing checkpoint is
    /// damage: the projection was maintained when the feature was recorded.
    fn feature(&self) -> Option<&'static str> {
        None
    }
    /// Store what the whole history up to the tail projects, from bounded reads instead of a replay,
    /// in the transaction that sets the first checkpoint. `false` when the projection cannot: its
    /// events are then projected one by one.
    ///
    /// # Errors
    /// Events that cannot be read or database failures.
    fn seed<'a>(
        &'a self,
        _db: &'a dyn Database,
        _session_id: SessionId,
    ) -> std::pin::Pin<Box<dyn Future<Output = SessionDbResult<bool>> + Send + 'a>> {
        Box::pin(std::future::ready(Ok(false)))
    }
    /// Apply one canonical event, in the transaction that stores or catches up to it.
    ///
    /// # Errors
    /// Database failures.
    fn project<'a>(
        &'a self,
        db: &'a dyn Database,
        event: &'a SessionEvent,
    ) -> std::pin::Pin<Box<dyn Future<Output = SessionDbResult<()>> + Send + 'a>>;
    /// Remove every row it projected, in the transaction that rebuilds it.
    ///
    /// # Errors
    /// Database failures.
    fn reset<'a>(
        &'a self,
        db: &'a dyn Database,
    ) -> std::pin::Pin<Box<dyn Future<Output = SessionDbResult<()>> + Send + 'a>>;
}

/// Every extension projection this build maintains.
pub static EXTENSION_PROJECTIONS: &[&dyn ExtensionProjection] = &[
    &crate::db_user_input_history::UserInputHistory,
    &crate::db_durable_interaction_storage::InteractionExchangeLocators,
    &crate::db_durable_interaction_storage::TurnContinuations,
    &crate::db_durable_interaction_storage::DurableInteractions,
    &crate::db_active_skills::ActiveSkills,
    &crate::db_work_submissions::WorkSubmissions,
    &crate::db_model_choice::ModelChoice,
];

/// Apply the schema steps the session lacks, in one transaction.
///
/// Steps recorded by other builds that this build does not know are left alone.
///
/// # Errors
/// A non-additive step, or database failures; nothing is applied then.
pub async fn apply_schema_steps(db: &dyn Database, steps: &[SchemaStep]) -> SessionDbResult<usize> {
    if steps.is_empty() {
        return Ok(0);
    }
    let missing = missing_steps(db, steps).await?;
    if missing.is_empty() {
        return Ok(0);
    }
    let tx = db.begin_transaction().await?;
    match apply_steps(&*tx, &missing).await {
        Ok(()) => {
            tx.commit().await?;
            Ok(missing.len())
        }
        Err(error) => {
            let _ = tx.rollback().await;
            Err(error)
        }
    }
}

async fn apply_steps(db: &dyn Database, steps: &[&SchemaStep]) -> SessionDbResult<()> {
    for step in steps {
        let operation = (step.operation)();
        operation.validate(step.id)?;
        operation.execute(db).await?;
        db.insert(SCHEMA_STEP_TABLE)
            .value("step_id", step.id)
            .value("feature_id", step.feature)
            .value(
                "applied_at_ms",
                seq_to_value(bcode_session_models::current_unix_timestamp_ms()),
            )
            .execute(db)
            .await?;
    }
    Ok(())
}

async fn missing_steps<'a>(
    db: &dyn Database,
    steps: &'a [SchemaStep],
) -> SessionDbResult<Vec<&'a SchemaStep>> {
    let applied = db
        .select(SCHEMA_STEP_TABLE)
        .columns(&["step_id"])
        .execute(db)
        .await?
        .iter()
        .map(|row| required_string(row, "step_id"))
        .collect::<SessionDbResult<BTreeSet<_>>>()?;
    Ok(steps
        .iter()
        .filter(|step| !applied.contains(step.id))
        .collect())
}

/// Rebuild every extension projection from empty inside a caller's rebuild transaction.
///
/// Applies the missing schema steps, removes projected rows and checkpoints each projection
/// before the first event, so the rebuild's replay projects every event through
/// [`project_extension_projections`].
///
/// # Errors
/// A non-additive schema step or database failures; the caller's transaction then rolls back.
pub(crate) async fn reset_extension_projections_within(
    db: &dyn Database,
    steps: &[SchemaStep],
    projections: &[&dyn ExtensionProjection],
) -> SessionDbResult<()> {
    apply_steps(db, &missing_steps(db, steps).await?).await?;
    for projection in projections {
        projection.reset(db).await?;
        set_checkpoint(db, *projection, None).await?;
    }
    Ok(())
}

/// A projection's checkpoint: the last event it reflects, `None` before the first event.
pub(crate) struct Checkpoint {
    pub(crate) last_event_seq: Option<u64>,
    version: u32,
}

async fn checkpoint(db: &dyn Database, id: &str) -> SessionDbResult<Option<Checkpoint>> {
    db.select(CHECKPOINT_TABLE)
        .columns(&["last_event_seq", "projection_version"])
        .where_eq("projection_name", id)
        .execute_first(db)
        .await?
        .as_ref()
        .map(checkpoint_from_row)
        .transpose()
}

/// Every projection's checkpoint, by projection id.
async fn checkpoints(
    db: &dyn Database,
    projections: &[&dyn ExtensionProjection],
) -> SessionDbResult<BTreeMap<String, Checkpoint>> {
    db.select(CHECKPOINT_TABLE)
        .columns(&["projection_name", "last_event_seq", "projection_version"])
        .where_in(
            "projection_name",
            projections
                .iter()
                .map(|projection| DatabaseValue::String(projection.id().to_owned()))
                .collect::<Vec<_>>(),
        )
        .execute(db)
        .await?
        .iter()
        .map(|row| {
            Ok((
                required_string(row, "projection_name")?,
                checkpoint_from_row(row)?,
            ))
        })
        .collect()
}

fn checkpoint_from_row(row: &Row) -> SessionDbResult<Checkpoint> {
    let integer = |column: &str| {
        row.get(column)
            .and_then(|value| value.as_i64())
            .ok_or_else(|| SessionDbError::InvalidRow {
                column: column.to_owned(),
            })
    };
    let last = integer("last_event_seq")?;
    Ok(Checkpoint {
        last_event_seq: u64::try_from(last).ok(),
        version: u32::try_from(integer("projection_version")?).map_err(|_| {
            SessionDbError::InvalidRow {
                column: "projection_version".to_owned(),
            }
        })?,
    })
}

/// The projection's checkpoint, when this session maintains this version of it.
///
/// `None` when the session has no checkpoint for it, or one of another version: the projection
/// was never caught up here, so readers fall back to what every build maintains.
///
/// # Errors
/// A malformed checkpoint row or database failures.
pub(crate) async fn maintained_through(
    db: &dyn Database,
    projection: &dyn ExtensionProjection,
) -> SessionDbResult<Option<Checkpoint>> {
    Ok(checkpoint(db, projection.id())
        .await?
        .filter(|checkpoint| checkpoint.version == projection.version()))
}

/// Whether this session maintains a projection of a storage feature; `false` when it holds no
/// event of that feature.
///
/// # Errors
/// [`SessionDbError::ProjectionStale`] when the feature is recorded but the checkpoint is gone:
/// the rows cannot be trusted, and must not read as if there were none. Malformed rows or
/// database failures.
pub(crate) async fn maintains_feature(
    db: &dyn Database,
    projection: &dyn ExtensionProjection,
) -> SessionDbResult<bool> {
    if maintained_through(db, projection).await?.is_some() {
        return Ok(true);
    }
    if let Some(feature) = projection.feature()
        && records_feature(db, feature).await?
    {
        return Err(stale(projection, None, last_sequence(db).await?));
    }
    Ok(false)
}

async fn records_feature(db: &dyn Database, feature: &str) -> SessionDbResult<bool> {
    Ok(crate::db_storage_features::recorded_storage_features(db)
        .await?
        .iter()
        .any(|recorded| recorded.id == feature))
}

/// Rebuild one extension projection from the whole canonical history, inside a caller's explicit
/// maintenance transaction.
///
/// # Errors
/// A non-additive schema step, events that cannot be projected, or database failures.
pub(crate) async fn rebuild_extension_projection_within(
    db: &dyn Database,
    steps: &[SchemaStep],
    projection: &dyn ExtensionProjection,
    events: &[SessionEvent],
) -> SessionDbResult<()> {
    reset_extension_projections_within(db, steps, &[projection]).await?;
    for event in events {
        projection.project(db, event).await?;
    }
    set_checkpoint(db, projection, events.last().map(|event| event.sequence)).await
}

async fn set_checkpoint(
    db: &dyn Database,
    projection: &dyn ExtensionProjection,
    last_event_seq: Option<u64>,
) -> SessionDbResult<()> {
    db.upsert(CHECKPOINT_TABLE)
        .unique(&["projection_name"])
        .value("projection_name", projection.id())
        .value(
            "last_event_seq",
            last_event_seq.map_or(DatabaseValue::Int64(-1), seq_to_value),
        )
        .value(
            "projection_version",
            DatabaseValue::Int64(i64::from(projection.version())),
        )
        .value(
            "updated_at_ms",
            seq_to_value(bcode_session_models::current_unix_timestamp_ms()),
        )
        .execute(db)
        .await?;
    Ok(())
}

fn stale(
    projection: &dyn ExtensionProjection,
    checkpoint: Option<u64>,
    expected: Option<u64>,
) -> SessionDbError {
    SessionDbError::ProjectionStale {
        projection: projection.id(),
        checkpoint,
        expected: expected.unwrap_or(0),
    }
}

/// Where a projection's catch-up starts: the first event it has not reflected.
async fn catch_up_start(
    db: &dyn Database,
    projection: &dyn ExtensionProjection,
    tail: Option<u64>,
) -> SessionDbResult<u64> {
    let Some(checkpoint) = checkpoint(db, projection.id()).await? else {
        let Some(feature) = projection.feature() else {
            // A projection this session never had is backfilled from the first event.
            return Ok(0);
        };
        if records_feature(db, feature).await? {
            return Err(stale(projection, None, tail));
        }
        return Ok(tail.map_or(0, |tail| tail + 1));
    };
    if checkpoint.version != projection.version() {
        return Err(SessionDbError::ProjectionIncompatible {
            projection: projection.id(),
            actual: u64::from(checkpoint.version),
            expected: u64::from(projection.version()),
        });
    }
    if checkpoint.last_event_seq > tail {
        return Err(stale(projection, checkpoint.last_event_seq, tail));
    }
    Ok(checkpoint.last_event_seq.map_or(0, |last| last + 1))
}

/// Catch every extension projection up to the canonical tail in bounded transactions.
///
/// A checkpoint behind the tail means a build that does not maintain the projection appended
/// events; the canonical events are authoritative, so the projection is caught up from them. Each
/// page advances the checkpoint with its projected rows, so an interrupted catch-up resumes.
///
/// # Errors
/// A checkpoint ahead of the tail or of another version, undecodable events, database failures.
pub async fn catch_up_extension_projections(
    db: &dyn Database,
    session_id: SessionId,
    projections: &[&dyn ExtensionProjection],
    page_events: usize,
) -> SessionDbResult<u64> {
    let tail = last_sequence(db).await?;
    let mut projected = 0;
    for projection in projections {
        let mut next = catch_up_start(db, *projection, tail).await?;
        let Some(tail) = tail else {
            set_checkpoint(db, *projection, None).await?;
            continue;
        };
        if next > tail {
            // Nothing to project; a first checkpoint is still recorded.
            if checkpoint(db, projection.id()).await?.is_none() {
                set_checkpoint(db, *projection, Some(tail)).await?;
            }
            continue;
        }
        if next == 0 && seed_projection(db, session_id, *projection, tail).await? {
            continue;
        }
        while next <= tail {
            let rows = crate::db::read_canonical_payload_page(db, next, page_events.max(1)).await?;
            let Some(last) = rows.last().map(|row| row.sequence) else {
                return Err(stale(*projection, next.checked_sub(1), Some(tail)));
            };
            let tx = db.begin_transaction().await?;
            let result = async {
                for row in &rows {
                    let event = crate::persisted::decode_session_event(&row.payload)?;
                    projection.project(&*tx, &event).await?;
                }
                set_checkpoint(&*tx, *projection, Some(last)).await
            }
            .await;
            match result {
                Ok(()) => tx.commit().await?,
                Err(error) => {
                    let _ = tx.rollback().await;
                    return Err(error);
                }
            }
            projected += rows.len() as u64;
            next = last + 1;
        }
    }
    Ok(projected)
}

/// Let a projection without any projected event seed itself up to `tail`, in one transaction.
async fn seed_projection(
    db: &dyn Database,
    session_id: SessionId,
    projection: &dyn ExtensionProjection,
    tail: u64,
) -> SessionDbResult<bool> {
    let tx = db.begin_transaction().await?;
    let result = async {
        let seeded = projection.seed(&*tx, session_id).await?;
        if seeded {
            set_checkpoint(&*tx, projection, Some(tail)).await?;
        }
        Ok(seeded)
    }
    .await;
    if matches!(result, Ok(true)) {
        tx.commit().await?;
    } else {
        let _ = tx.rollback().await;
    }
    result
}

/// Advance every projection's checkpoint to `sequence` in one statement.
async fn advance_checkpoints(
    db: &dyn Database,
    projections: &[&dyn ExtensionProjection],
    sequence: u64,
) -> SessionDbResult<()> {
    if projections.is_empty() {
        return Ok(());
    }
    let updated_at_ms = bcode_session_models::current_unix_timestamp_ms();
    let rows = projections
        .iter()
        .map(|projection| {
            vec![
                (
                    "projection_name",
                    DatabaseValue::String(projection.id().to_owned()),
                ),
                ("last_event_seq", seq_to_value(sequence)),
                (
                    "projection_version",
                    DatabaseValue::Int64(i64::from(projection.version())),
                ),
                ("updated_at_ms", seq_to_value(updated_at_ms)),
            ]
        })
        .collect();
    let mut statement = db.upsert_multi(CHECKPOINT_TABLE);
    statement
        .values(rows)
        .unique(vec![Box::new(switchy::database::query::identifier(
            "projection_name",
        ))]);
    statement.execute(db).await?;
    Ok(())
}

/// Apply an appended event to every extension projection, in the append transaction.
///
/// The checkpoints are read once and written once for all projections: this runs for every
/// appended event, and each statement is a database round trip. No projection reads another's
/// checkpoint while it projects.
///
/// # Errors
/// A projection whose checkpoint is not at the previous event (catch-up did not run), or
/// database failures; the append then rolls back.
pub async fn project_extension_projections(
    db: &dyn Database,
    projections: &[&dyn ExtensionProjection],
    event: &SessionEvent,
) -> SessionDbResult<()> {
    let previous = event.sequence.checked_sub(1);
    let checkpoints = checkpoints(db, projections).await?;
    for projection in projections {
        match checkpoints.get(projection.id()) {
            Some(current)
                if current.version == projection.version()
                    && current.last_event_seq == previous => {}
            other => {
                return Err(stale(
                    *projection,
                    other.and_then(|checkpoint| checkpoint.last_event_seq),
                    previous,
                ));
            }
        }
        projection.project(db, event).await?;
    }
    advance_checkpoints(db, projections, event.sequence).await
}

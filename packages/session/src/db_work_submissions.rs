//! Queued work: submissions that carry a skill invocation or a compaction.
//!
//! An extension projection of `work_submission_changed` events with one row per submission, kept
//! apart from the base `submissions` projection because other builds read that one as prompts.
//! Only builds that maintain this projection append those events, so a checkpoint behind the
//! canonical tail never means that a row is missing. The first such event records the storage
//! feature, so a session without the feature has no rows, and one that has the feature but lost
//! the checkpoint needs its projections rebuilt.

use bcode_session_models::{
    SessionEvent, SessionEventKind, SubmissionId, SubmissionRecord, TurnId,
};
use switchy::database::Database;
use switchy::database::query::{FilterableQuery as _, SortDirection};
use switchy::database::schema::{Column, DataType, create_table};

use crate::db::{SessionDbError, SessionDbResult};
use crate::db_event_store::seq_to_value;
use crate::db_row::{required_non_negative_u64, required_string};
use crate::storage_upgrade::{
    AdditiveSchemaOperation, ExtensionProjection, SchemaStep, maintains_feature,
};
use crate::submission::{recovery_identity, work_transition};

const TABLE: &str = "work_submissions";
const OPERATIONS: &str = "work_submission_operations";

/// The schema steps that store this projection.
pub const SCHEMA_STEPS: [SchemaStep; 2] = [
    SchemaStep {
        id: "work_submissions.table",
        feature: bcode_session_models::storage_features::WORK_SUBMISSIONS.id,
        operation: create_submissions_table,
    },
    SchemaStep {
        id: "work_submissions.operations",
        feature: bcode_session_models::storage_features::WORK_SUBMISSIONS.id,
        operation: create_operations_table,
    },
];

fn column(name: &str, data_type: DataType) -> Column {
    Column {
        name: name.into(),
        data_type,
        nullable: false,
        auto_increment: false,
        default: None,
    }
}

fn create_submissions_table() -> AdditiveSchemaOperation {
    AdditiveSchemaOperation::CreateTable(
        create_table(TABLE)
            .if_not_exists(true)
            .column(column("submission_id", DataType::Text))
            .primary_key("submission_id")
            .column(column("accepted_seq", DataType::BigInt))
            .column(column("target_turn_id", DataType::Text))
            .column(column("pending", DataType::BigInt))
            // Started and not over.
            .column(column("started", DataType::BigInt))
            .column(column("record", DataType::Text)),
    )
}

fn create_operations_table() -> AdditiveSchemaOperation {
    AdditiveSchemaOperation::CreateTable(
        create_table(OPERATIONS)
            .if_not_exists(true)
            .column(column("operation_id", DataType::Text))
            .primary_key("operation_id")
            .column(column("event_kind", DataType::Text))
            .column(column("record", DataType::Text)),
    )
}

/// Keeps one row per submission that carries work.
pub struct WorkSubmissions;

impl ExtensionProjection for WorkSubmissions {
    fn id(&self) -> &'static str {
        "work_submissions"
    }

    fn version(&self) -> u32 {
        1
    }

    fn feature(&self) -> Option<&'static str> {
        Some(bcode_session_models::storage_features::WORK_SUBMISSIONS.id)
    }

    fn project<'a>(
        &'a self,
        db: &'a dyn Database,
        event: &'a SessionEvent,
    ) -> std::pin::Pin<Box<dyn Future<Output = SessionDbResult<()>> + Send + 'a>> {
        Box::pin(async move {
            let SessionEventKind::WorkSubmissionChanged {
                submission_id: id,
                change,
            } = &event.kind
            else {
                return Ok(());
            };
            let conflict = |what: &str| SessionDbError::InvalidData(format!("conflicting {what}"));
            if crate::submission::lookup(db, id).await?.is_some() {
                return Err(conflict("submission identity"));
            }
            let (record, started) =
                work_transition(row(db, id).await?, id, change, event.sequence)?;
            if let Some(kind) = change.submission_event(id)
                && let Some(operation_id) = recovery_identity(&kind)
            {
                if operation(db, operation_id).await?.is_some()
                    || crate::submission::recovery_operation(db, operation_id)
                        .await?
                        .is_some()
                {
                    return Err(conflict("submission recovery"));
                }
                db.insert(OPERATIONS)
                    .value("operation_id", operation_id.to_owned())
                    .value("event_kind", serde_json::to_string(&kind)?)
                    .value("record", serde_json::to_string(&record)?)
                    .execute(db)
                    .await?;
            }
            db.upsert(TABLE)
                .unique(&["submission_id"])
                .value("submission_id", id.0.clone())
                .value(
                    "accepted_seq",
                    seq_to_value(record.receipt.accepted_event_sequence),
                )
                .value(
                    "target_turn_id",
                    record.submission.target.turn_id().0.clone(),
                )
                .value(
                    "pending",
                    i64::from(record.status == bcode_session_models::SubmissionStatus::Pending),
                )
                .value("started", i64::from(started))
                .value("record", serde_json::to_string(&record)?)
                .execute(db)
                .await?;
            Ok(())
        })
    }

    fn reset<'a>(
        &'a self,
        db: &'a dyn Database,
    ) -> std::pin::Pin<Box<dyn Future<Output = SessionDbResult<()>> + Send + 'a>> {
        Box::pin(async move {
            db.delete(TABLE).execute(db).await?;
            db.delete(OPERATIONS).execute(db).await?;
            Ok(())
        })
    }
}

/// Whether this session has the rows; one that does not record the feature holds no queued work.
/// A lost checkpoint is an error: queued work must never go unnoticed.
async fn maintained(db: &dyn Database) -> SessionDbResult<bool> {
    maintains_feature(db, &WorkSubmissions).await
}

async fn row(
    db: &dyn Database,
    id: &SubmissionId,
) -> SessionDbResult<Option<(SubmissionRecord, bool)>> {
    db.select(TABLE)
        .columns(&["record", "started"])
        .where_eq("submission_id", id.0.clone())
        .execute_first(db)
        .await?
        .map(|row| {
            Ok((
                serde_json::from_str(&required_string(&row, "record")?)?,
                required_non_negative_u64(&row, "started")? != 0,
            ))
        })
        .transpose()
}

async fn operation(
    db: &dyn Database,
    operation_id: &str,
) -> SessionDbResult<Option<(SessionEventKind, SubmissionRecord)>> {
    db.select(OPERATIONS)
        .columns(&["event_kind", "record"])
        .where_eq("operation_id", operation_id.to_owned())
        .execute_first(db)
        .await?
        .map(|row| {
            Ok((
                serde_json::from_str(&required_string(&row, "event_kind")?)?,
                serde_json::from_str(&required_string(&row, "record")?)?,
            ))
        })
        .transpose()
}

/// One submission that carries work, and whether that work is started but not over.
///
/// # Errors
/// Malformed rows or database failures.
pub async fn lookup(
    db: &dyn Database,
    id: &SubmissionId,
) -> SessionDbResult<Option<(SubmissionRecord, bool)>> {
    if maintained(db).await? {
        row(db, id).await
    } else {
        Ok(None)
    }
}

/// The recorded targeted operation with this retry identity, as the event a prompt would have.
///
/// # Errors
/// Malformed rows or database failures.
pub async fn recovery_operation(
    db: &dyn Database,
    operation_id: &str,
) -> SessionDbResult<Option<(SessionEventKind, SubmissionRecord)>> {
    if maintained(db).await? {
        operation(db, operation_id).await
    } else {
        Ok(None)
    }
}

/// An acceptance-ordered page of pending work, of at most 256 records, all of it or that which
/// starts one turn.
///
/// # Errors
/// Malformed rows or database failures.
pub async fn pending(
    db: &dyn Database,
    turn_id: Option<&TurnId>,
    after: Option<u64>,
    limit: usize,
) -> SessionDbResult<Vec<SubmissionRecord>> {
    if !maintained(db).await? {
        return Ok(Vec::new());
    }
    let mut query = db
        .select(TABLE)
        .columns(&["record"])
        .where_eq("pending", 1_i64)
        .sort("accepted_seq", SortDirection::Asc)
        .limit(limit.min(256));
    if let Some(turn_id) = turn_id {
        query = query.where_eq("target_turn_id", turn_id.0.clone());
    }
    if let Some(after) = after {
        query = query.where_gt("accepted_seq", seq_to_value(after));
    }
    records(&query.execute(db).await?)
}

/// The work started and not over, in acceptance order. A session runs one at a time.
///
/// # Errors
/// Malformed rows or database failures.
pub async fn started(db: &dyn Database) -> SessionDbResult<Vec<SubmissionRecord>> {
    if !maintained(db).await? {
        return Ok(Vec::new());
    }
    records(
        &db.select(TABLE)
            .columns(&["record"])
            .where_eq("started", 1_i64)
            .sort("accepted_seq", SortDirection::Asc)
            .limit(256)
            .execute(db)
            .await?,
    )
}

/// Whether work waits or runs: a session with such work is not settled.
///
/// # Errors
/// Malformed rows or database failures.
pub async fn unfinished(db: &dyn Database) -> SessionDbResult<bool> {
    if !maintained(db).await? {
        return Ok(false);
    }
    for column in ["pending", "started"] {
        if db
            .select(TABLE)
            .columns(&["accepted_seq"])
            .where_eq(column, 1_i64)
            .limit(1)
            .execute_first(db)
            .await?
            .is_some()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn records(rows: &[switchy::database::Row]) -> SessionDbResult<Vec<SubmissionRecord>> {
    rows.iter()
        .map(|row| Ok(serde_json::from_str(&required_string(row, "record")?)?))
        .collect()
}

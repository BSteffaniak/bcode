//! Table definitions and schema version checks, through Switchy's typed schema API.

use switchy_database::query::FilterableQuery as _;
use switchy_database::schema::{Column, DataType, create_index, create_table};
use switchy_database::{Database, TransactionMode};

use crate::error::StorageError;

/// The schema version this build reads and writes.
pub const SCHEMA_VERSION: i64 = 3;

/// The oldest schema version this build upgrades in place.
const UPGRADABLE_FROM: i64 = 1;

pub const META: &str = "wf_meta";
pub const RUNS: &str = "wf_runs";
pub const COMMITS: &str = "wf_commits";
pub const TASKS: &str = "wf_tasks";
pub const SIGNALS: &str = "wf_signals";
pub const DOCUMENTS: &str = "wf_documents";
pub const OUTPUTS: &str = "wf_outputs";
pub const RUN_OUTPUTS: &str = "wf_run_outputs";
pub const SUBMISSIONS: &str = "wf_submissions";
pub const DEFINITIONS: &str = "wf_definitions";
pub const TRIGGER_CURSORS: &str = "wf_trigger_cursors";
pub const TRIGGER_LEASES: &str = "wf_trigger_leases";

fn column(name: &str, data_type: DataType, nullable: bool) -> Column {
    Column {
        name: name.into(),
        nullable,
        auto_increment: false,
        data_type,
        default: None,
    }
}

fn text(name: &str) -> Column {
    column(name, DataType::Text, false)
}

fn optional_text(name: &str) -> Column {
    column(name, DataType::Text, true)
}

fn integer(name: &str) -> Column {
    column(name, DataType::BigInt, false)
}

/// Create the schema on first open, upgrade older supported versions in place, and reject
/// unknown versions without modifying them.
///
/// Version 2 adds the trigger binding lease table. Version 3 adds the per-run output
/// projection, filled from the latest outputs on upgrade, and the admission-time run index.
///
/// # Errors
///
/// * The database fails.
/// * The store was written by a schema version this build does not support.
pub async fn initialize(database: &dyn Database) -> Result<(), StorageError> {
    let tx = database
        .begin_transaction_with_mode(TransactionMode::Immediate)
        .await?;
    let existing = tx
        .select("sqlite_master")
        .columns(&["name"])
        .where_eq("type", "table")
        .where_eq("name", META)
        .execute(&*tx)
        .await?;
    if existing.is_empty() {
        create(&*tx).await?;
        tx.insert(META)
            .value("id", 1)
            .value("version", SCHEMA_VERSION)
            .execute(&*tx)
            .await?;
    }
    let version = tx
        .select(META)
        .where_eq("id", 1)
        .execute_first(&*tx)
        .await?
        .and_then(|row| row.get("version"))
        .and_then(|value| value.as_i64())
        .ok_or_else(|| StorageError::Corrupt("missing workflow schema version".into()))?;
    if (UPGRADABLE_FROM..SCHEMA_VERSION).contains(&version) {
        if version < 2 {
            create_trigger_leases(&*tx).await?;
        }
        create_run_outputs(&*tx).await?;
        backfill_run_outputs(&*tx).await?;
        create_run_order_indexes(&*tx).await?;
        tx.update(META)
            .value("version", SCHEMA_VERSION)
            .where_eq("id", 1)
            .execute(&*tx)
            .await?;
        tx.commit().await?;
        return Ok(());
    }
    if version != SCHEMA_VERSION {
        tx.rollback().await?;
        return Err(StorageError::UnsupportedSchema(version));
    }
    tx.commit().await?;
    Ok(())
}

async fn create(db: &dyn Database) -> Result<(), StorageError> {
    create_table(META)
        .columns(vec![integer("id"), integer("version")])
        .primary_key("id")
        .check_integer_equals("id", 1)
        .execute(db)
        .await?;
    create_table(RUNS)
        .columns(vec![
            text("run_id"),
            text("definition_name"),
            text("definition_hash"),
            text("status"),
            text("root_run"),
            optional_text("parent_run"),
            integer("depth"),
            integer("priority"),
            optional_text("pool"),
            integer("created_at"),
            integer("head_seq"),
            optional_text("lease_owner"),
            integer("lease_epoch"),
            text("record_json"),
        ])
        .primary_key("run_id")
        .execute(db)
        .await?;
    create_table(COMMITS)
        .columns(vec![
            text("run_id"),
            integer("seq"),
            integer("at"),
            text("commit_json"),
        ])
        .primary_key_columns(["run_id", "seq"])
        .foreign_key_column("run_id", RUNS, "run_id")
        .execute(db)
        .await?;
    create_projections(db).await?;
    create_table(SUBMISSIONS)
        .columns(vec![
            text("idempotency_key"),
            text("run_id"),
            integer("created_at"),
        ])
        .primary_key("idempotency_key")
        .foreign_key_column("run_id", RUNS, "run_id")
        .execute(db)
        .await?;
    create_table(DEFINITIONS)
        .columns(vec![
            text("name"),
            text("hash"),
            integer("ordinal"),
            integer("pinned_at"),
            text("body_json"),
        ])
        .primary_key_columns(["name", "hash"])
        .execute(db)
        .await?;
    create_table(TRIGGER_CURSORS)
        .columns(vec![
            text("binding"),
            text("cursor_json"),
            integer("updated_at"),
        ])
        .primary_key("binding")
        .execute(db)
        .await?;
    create_trigger_leases(db).await?;
    create_run_outputs(db).await?;
    create_run_order_indexes(db).await?;
    for (name, table, columns) in [
        ("wf_runs_status", RUNS, vec!["status", "run_id"]),
        ("wf_runs_root", RUNS, vec!["root_run", "run_id"]),
        (
            "wf_tasks_owner",
            TASKS,
            vec!["run_id", "owner_task_id", "task_id"],
        ),
        (
            "wf_definitions_ordinal",
            DEFINITIONS,
            vec!["name", "ordinal"],
        ),
    ] {
        create_index(name)
            .table(table)
            .columns(columns)
            .execute(db)
            .await?;
    }
    Ok(())
}

/// Every output record a run wrote, keyed by its task.
async fn create_run_outputs(db: &dyn Database) -> Result<(), StorageError> {
    create_table(RUN_OUTPUTS)
        .columns(vec![
            text("run_id"),
            integer("task_id"),
            text("step_key"),
            text("record_json"),
        ])
        .primary_key_columns(["run_id", "task_id"])
        .foreign_key_column("run_id", RUNS, "run_id")
        .execute(db)
        .await?;
    Ok(())
}

/// Fill the per-run projection from the latest outputs, the only output records an older
/// store kept.
async fn backfill_run_outputs(db: &dyn Database) -> Result<(), StorageError> {
    let rows = db
        .select(OUTPUTS)
        .columns(&["run_id", "task_id", "step_key", "record_json"])
        .execute(db)
        .await?;
    for row in rows {
        let (Some(run), Some(task), Some(step), Some(record)) = (
            row.get("run_id"),
            row.get("task_id"),
            row.get("step_key"),
            row.get("record_json"),
        ) else {
            continue;
        };
        db.insert(RUN_OUTPUTS)
            .value("run_id", run)
            .value("task_id", task)
            .value("step_key", step)
            .value("record_json", record)
            .execute(db)
            .await?;
    }
    Ok(())
}

/// Indexes for listing runs newest first, overall and by status.
async fn create_run_order_indexes(db: &dyn Database) -> Result<(), StorageError> {
    for (name, columns) in [
        ("wf_runs_created", vec!["created_at", "run_id"]),
        (
            "wf_runs_status_created",
            vec!["status", "created_at", "run_id"],
        ),
    ] {
        create_index(name)
            .table(RUNS)
            .columns(columns)
            .execute(db)
            .await?;
    }
    Ok(())
}

/// One lease per trigger binding, so one engine at a time runs each binding's trigger.
async fn create_trigger_leases(db: &dyn Database) -> Result<(), StorageError> {
    create_table(TRIGGER_LEASES)
        .columns(vec![
            text("binding"),
            text("owner"),
            integer("epoch"),
            integer("heartbeat_at"),
            text("lease_json"),
        ])
        .primary_key("binding")
        .execute(db)
        .await?;
    Ok(())
}

/// Tables derived from the commit log, written in the same transaction as each commit.
async fn create_projections(db: &dyn Database) -> Result<(), StorageError> {
    create_table(TASKS)
        .columns(vec![
            text("run_id"),
            integer("task_id"),
            column("owner_task_id", DataType::BigInt, true),
            text("kind"),
            text("status"),
            optional_text("step_key"),
            integer("revision"),
            text("record_json"),
        ])
        .primary_key_columns(["run_id", "task_id"])
        .foreign_key_column("run_id", RUNS, "run_id")
        .execute(db)
        .await?;
    create_table(SIGNALS)
        .columns(vec![
            text("run_id"),
            integer("task_id"),
            text("signal"),
            text("signal_key"),
            text("state"),
            integer("revision"),
            text("record_json"),
        ])
        .primary_key_columns(["run_id", "task_id", "signal", "signal_key"])
        .foreign_key_column("run_id", RUNS, "run_id")
        .execute(db)
        .await?;
    create_table(DOCUMENTS)
        .columns(vec![
            text("run_id"),
            text("document_id"),
            text("kind"),
            integer("retired"),
            integer("revision"),
            text("record_json"),
        ])
        .primary_key_columns(["run_id", "document_id"])
        .foreign_key_column("run_id", RUNS, "run_id")
        .execute(db)
        .await?;
    create_table(OUTPUTS)
        .columns(vec![
            text("definition_name"),
            text("step_key"),
            text("partition_key"),
            text("definition_hash"),
            text("run_id"),
            integer("task_id"),
            text("content_hash"),
            integer("at"),
            text("record_json"),
        ])
        .primary_key_columns(["definition_name", "step_key", "partition_key"])
        .execute(db)
        .await?;
    Ok(())
}

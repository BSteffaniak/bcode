//! Connection, schema creation and the synchronous boundary over Switchy's async API.

use std::path::Path;
use std::time::Duration;

use switchy_database::query::FilterableQuery as _;
use switchy_database::schema::{Column, DataType, alter_table, create_index, create_table};
use switchy_database::{Database, DatabaseValue, TransactionMode};
use switchy_database_connection::{SqliteAccess, SqliteOpenOptions, open_sqlite_rusqlite};

use crate::{FeedbackStoreError, SCHEMA_VERSION};

/// Run a store future to completion on the calling thread.
///
/// Store calls come from synchronous plugin service handlers; the future keeps its database
/// lease and runs without borrowing the caller's Tokio cooperative budget.
pub fn block_on<F: std::future::Future>(future: F) -> F::Output {
    futures::executor::block_on(tokio::task::unconstrained(future))
}

pub fn open(
    path: &Path,
    busy_timeout: Duration,
) -> Result<switchy_database::rusqlite::RusqliteDatabase, FeedbackStoreError> {
    let options = SqliteOpenOptions {
        access: SqliteAccess::ReadWriteCreate,
        allow_uri: false,
        busy_timeout,
        foreign_keys: true,
        connections: std::num::NonZeroUsize::MIN,
    };
    Ok(open_sqlite_rusqlite(path, &options)?)
}

/// Create the schema on first open and reject unknown versions without modifying them.
pub async fn initialize(database: &dyn Database) -> Result<(), FeedbackStoreError> {
    let tx = database
        .begin_transaction_with_mode(TransactionMode::Immediate)
        .await?;
    let existing = tx
        .select("sqlite_master")
        .columns(&["name"])
        .where_eq("type", "table")
        .where_eq("name", "feedback_meta")
        .execute(&*tx)
        .await?;
    if existing.is_empty() {
        create_schema(&*tx).await?;
        tx.insert("feedback_meta")
            .value("id", 1)
            .value("version", SCHEMA_VERSION)
            .value("intake_session_id", DatabaseValue::Null)
            .execute(&*tx)
            .await?;
    }
    let meta = tx
        .select("feedback_meta")
        .where_eq("id", 1)
        .execute_first(&*tx)
        .await?
        .ok_or_else(|| FeedbackStoreError::Corrupt("missing meta row".into()))?;
    let version = meta
        .get("version")
        .and_then(|value| value.as_i64())
        .ok_or_else(|| FeedbackStoreError::Corrupt("schema version".into()))?;
    if version != SCHEMA_VERSION {
        tx.rollback().await?;
        return Err(FeedbackStoreError::UnsupportedSchema(version));
    }
    let triage_requests = tx
        .select("sqlite_master")
        .columns(&["name"])
        .where_eq("type", "table")
        .where_eq("name", crate::dispatch::TABLE)
        .execute(&*tx)
        .await?;
    if triage_requests.is_empty() {
        // Additive: stores created before triage requests gain the table on open.
        create_triage_schema(&*tx).await?;
    }
    let history = tx
        .select("sqlite_master")
        .columns(&["name"])
        .where_eq("type", "table")
        .where_eq("name", crate::EVENTS)
        .execute(&*tx)
        .await?;
    if history.is_empty() {
        // Additive: stores created before item history gain its tables on open.
        create_history_schema(&*tx).await?;
    }
    ensure_session_authority_schema(&*tx).await?;
    for name in [
        // Additive: the generation that started the current triage round; absent means 1.
        // Triaging again starts a new round, so the limit on turns that end without triage
        // counts per round.
        "round_start",
        // Additive: generations of that round whose turn never started; absent means 0.
        "uncounted",
    ] {
        if !tx.column_exists(crate::dispatch::TABLE, name).await? {
            alter_table(crate::dispatch::TABLE)
                .add_column(name.into(), DataType::BigInt, true, None)
                .execute(&*tx)
                .await?;
        }
    }
    crate::reports::schema::upgrade(&*tx).await?;
    tx.commit().await?;
    Ok(())
}

async fn ensure_session_authority_schema(db: &dyn Database) -> Result<(), FeedbackStoreError> {
    if !db
        .column_exists("feedback_meta", "session_authority")
        .await?
    {
        // Additive: durable opaque identity of this state location's session store so multi-owner
        // remote services bind started intake turns and report notices to their owning store.
        alter_table("feedback_meta")
            .add_column("session_authority".into(), DataType::Text, true, None)
            .execute(db)
            .await?;
    }
    if !db
        .column_exists(crate::dispatch::TABLE, "session_authority")
        .await?
    {
        alter_table(crate::dispatch::TABLE)
            .add_column("session_authority".into(), DataType::Text, true, None)
            .execute(db)
            .await?;
    }
    let has_triage_authority_index = !db
        .select("sqlite_master")
        .columns(&["name"])
        .where_eq("type", "index")
        .where_eq("name", "feedback_triage_requests_authority")
        .execute(db)
        .await?
        .is_empty();
    if !has_triage_authority_index {
        create_index("feedback_triage_requests_authority")
            .table(crate::dispatch::TABLE)
            .columns(vec!["state", "session_authority", "item_id"])
            .execute(db)
            .await?;
    }
    Ok(())
}

async fn create_triage_schema(db: &dyn Database) -> Result<(), FeedbackStoreError> {
    create_table(crate::dispatch::TABLE)
        .columns(vec![
            column("item_id", DataType::BigInt, false),
            column("state", DataType::Text, false),
            column("generation", DataType::BigInt, false),
            column("attempts", DataType::BigInt, false),
            column("requested_at_ms", DataType::BigInt, false),
            column("updated_at_ms", DataType::BigInt, false),
            column("next_attempt_at_ms", DataType::BigInt, true),
            column("last_error", DataType::Text, true),
            column("blocked_reason", DataType::Text, true),
            column("session_id", DataType::Text, true),
            column("turn_id", DataType::Text, true),
            column("lease_holder", DataType::Text, true),
            column("lease_until_ms", DataType::BigInt, true),
            column("instructions", DataType::Text, true),
        ])
        .primary_key("item_id")
        .foreign_key_column("item_id", "feedback_items", "id")
        .execute(db)
        .await?;
    create_index("feedback_triage_requests_state")
        .table(crate::dispatch::TABLE)
        .columns(vec!["state", "item_id"])
        .execute(db)
        .await?;
    Ok(())
}

async fn create_history_schema(db: &dyn Database) -> Result<(), FeedbackStoreError> {
    create_table(crate::EVENTS)
        .columns(vec![
            Column {
                auto_increment: true,
                ..column("id", DataType::BigInt, false)
            },
            column("item_id", DataType::BigInt, false),
            column("at_ms", DataType::BigInt, false),
            column("actor", DataType::Text, false),
            column("kind", DataType::Text, false),
            column("change_json", DataType::Text, false),
        ])
        .primary_key("id")
        .foreign_key_column("item_id", "feedback_items", "id")
        .execute(db)
        .await?;
    create_index("feedback_events_item")
        .table(crate::EVENTS)
        .columns(vec!["item_id", "id"])
        .execute(db)
        .await?;
    create_index("feedback_events_kind")
        .table(crate::EVENTS)
        .columns(vec!["kind", "item_id"])
        .execute(db)
        .await?;
    create_table(crate::OVERRIDES)
        .columns(vec![
            column("item_id", DataType::BigInt, false),
            column("overrides_json", DataType::Text, false),
        ])
        .primary_key("item_id")
        .foreign_key_column("item_id", "feedback_items", "id")
        .execute(db)
        .await?;
    Ok(())
}

async fn create_schema(db: &dyn Database) -> Result<(), FeedbackStoreError> {
    create_table("feedback_meta")
        .columns(vec![
            column("id", DataType::BigInt, false),
            column("version", DataType::BigInt, false),
            column("intake_session_id", DataType::Text, true),
        ])
        .primary_key("id")
        .check_integer_equals("id", 1)
        .execute(db)
        .await?;
    create_table("feedback_items")
        .columns(vec![
            Column {
                auto_increment: true,
                ..column("id", DataType::BigInt, false)
            },
            column("app", DataType::Text, false),
            column("text", DataType::Text, false),
            column("created_at_ms", DataType::BigInt, false),
            column("updated_at_ms", DataType::BigInt, false),
            column("triage_state", DataType::Text, false),
            column("triage_json", DataType::Text, true),
            column("status", DataType::Text, false),
            column("status_change_json", DataType::Text, true),
        ])
        .primary_key("id")
        .execute(db)
        .await?;
    create_table("feedback_facets")
        .columns(vec![
            column("item_id", DataType::BigInt, false),
            column("key", DataType::Text, false),
            column("value", DataType::Text, false),
            column("sensitive", DataType::BigInt, false),
        ])
        .primary_key_columns(["item_id", "key"])
        .foreign_key_column("item_id", "feedback_items", "id")
        .execute(db)
        .await?;
    create_table("feedback_links")
        .columns(vec![
            column("from_id", DataType::BigInt, false),
            column("to_id", DataType::BigInt, false),
            column("kind", DataType::Text, false),
        ])
        .primary_key_columns(["from_id", "to_id", "kind"])
        .foreign_key_column("from_id", "feedback_items", "id")
        .foreign_key_column("to_id", "feedback_items", "id")
        .execute(db)
        .await?;
    create_table("feedback_attachments")
        .columns(vec![
            column("item_id", DataType::BigInt, false),
            column("ordinal", DataType::BigInt, false),
            column("name", DataType::Text, false),
            column("kind", DataType::Text, false),
            column("media_type", DataType::Text, false),
            column("bytes", DataType::BigInt, false),
            column("description", DataType::Text, true),
            column("sensitive", DataType::BigInt, false),
            column("stored_path", DataType::Text, false),
            column("created_at_ms", DataType::BigInt, false),
        ])
        .primary_key_columns(["item_id", "ordinal"])
        .foreign_key_column("item_id", "feedback_items", "id")
        .execute(db)
        .await?;
    for (name, table, columns) in [
        ("feedback_items_app", "feedback_items", vec!["app", "id"]),
        (
            "feedback_items_status",
            "feedback_items",
            vec!["status", "id"],
        ),
        (
            "feedback_facets_key_value",
            "feedback_facets",
            vec!["key", "value"],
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

pub fn column(name: &str, data_type: DataType, nullable: bool) -> Column {
    Column {
        name: name.into(),
        nullable,
        auto_increment: false,
        data_type,
        default: None,
    }
}

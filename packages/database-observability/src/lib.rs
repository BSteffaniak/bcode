#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Centralized, value-blind instrumentation for Switchy database operations, and the reading of
//! their errors.

use async_trait::async_trait;
use bcode_metrics::{DatabaseMetrics, DatabaseOperation};
use std::sync::Arc;
use std::time::Instant;

use switchy_database::query::{
    DeleteStatement, InsertStatement, SelectQuery, UpdateStatement, UpsertMultiStatement,
    UpsertStatement,
};
use switchy_database::schema;
use switchy_database::{
    Database, DatabaseError, DatabaseTransaction, DatabaseValue, Row, Savepoint, TransactionMode,
};

/// Whether `error` says that somebody else has the database now, so that trying again can help.
///
/// Turso reports a file that another process has open only in words, and an error of Bcode may have
/// kept nothing but these.
#[must_use]
pub fn is_database_lock_error(error: &(impl std::fmt::Display + ?Sized)) -> bool {
    let message = error.to_string().to_ascii_lowercase();
    [
        "locking error",
        "failed locking file",
        "database is locked",
        "busy",
    ]
    .iter()
    .any(|words| message.contains(words))
}

fn elapsed_ms(started: Option<Instant>) -> u64 {
    started.map_or(0, |started| {
        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
    })
}

// Fixed buckets only: never SQL, expressions, values, or user-supplied identifiers.
fn record_timing(
    timings: &bcode_metrics::MetricsRegistry,
    operation: DatabaseOperation,
    table: Option<&str>,
    started: Option<Instant>,
) {
    if !timings.is_enabled() {
        return;
    }
    let operation = match operation {
        DatabaseOperation::Select => "select",
        DatabaseOperation::Insert => "insert",
        DatabaseOperation::Update => "update",
        DatabaseOperation::Delete => "delete",
        DatabaseOperation::Upsert => "upsert",
        DatabaseOperation::Begin => "begin",
        DatabaseOperation::Commit => "commit",
        DatabaseOperation::Rollback => "rollback",
        _ => "other",
    };
    let table = match table {
        Some("events") => "events",
        Some("turn_evidence") => "turn_evidence",
        Some("snapshots") => "snapshots",
        None => "none",
        Some(_) => "other",
    };
    // One sample per physical operation: aggregate only, never one timeline event each.
    timings.record_histogram_aggregate(
        format!("database.physical.{operation}.{table}.duration_ms"),
        elapsed_ms(started),
    );
}

fn record_select_timing(
    timings: &bcode_metrics::MetricsRegistry,
    query: &SelectQuery<'_>,
    started: Option<Instant>,
) {
    if !timings.is_enabled() {
        return;
    }
    let table = match query.table_name {
        "turn_evidence" => "turn_evidence",
        "events" => "events",
        "snapshots" => "snapshots",
        _ => "other",
    };
    // Inspect only structural flags, never format expressions or inspect bound values.
    let sorted = query.sorts.as_ref().is_some_and(|sorts| !sorts.is_empty());
    let shape = match (sorted, query.limit) {
        (true, Some(1)) => "sorted_one",
        (true, Some(_)) => "sorted_bounded",
        (true, None) => "sorted_unbounded",
        (false, Some(1)) => "one",
        (false, Some(_)) => "bounded",
        (false, None) => "unbounded",
    };
    timings.record_histogram_aggregate(
        format!("database.physical.select_shape.{table}.{shape}.duration_ms"),
        elapsed_ms(started),
    );
}

/// Record how many rows a select returned, and the bytes of the values in them.
fn record_rows<'a>(
    timings: &bcode_metrics::MetricsRegistry,
    rows: Option<impl IntoIterator<Item = &'a Row>>,
) {
    let Some(rows) = rows.filter(|_| timings.is_enabled()) else {
        return;
    };
    let (count, bytes) = rows
        .into_iter()
        .fold((0_u64, 0_u64), |(count, bytes), row| {
            let row_bytes: usize = row
                .columns
                .iter()
                .map(|(_, value)| match value {
                    DatabaseValue::String(text) | DatabaseValue::StringOpt(Some(text)) => {
                        text.len()
                    }
                    DatabaseValue::Bytes(bytes) | DatabaseValue::BytesOpt(Some(bytes)) => {
                        bytes.len()
                    }
                    _ => size_of::<u64>(),
                })
                .sum();
            (
                count.saturating_add(1),
                bytes.saturating_add(u64::try_from(row_bytes).unwrap_or(u64::MAX)),
            )
        });
    timings.record_histogram_aggregate("database.physical.select.returned_rows", count);
    timings.record_histogram_aggregate("database.physical.select.returned_bytes", bytes);
}

/// A database decorator that records stable operation metadata without SQL or values.
///
/// Transactions and savepoints opened through it are observed too, except for a transaction's
/// cascade-target and dependent lookups, which are forwarded without being recorded.
#[derive(Debug)]
pub struct ObservedDatabase {
    inner: Arc<Box<dyn Database>>,
    metrics: DatabaseMetrics,
    timings: bcode_metrics::MetricsRegistry,
}

#[derive(Debug)]
struct ObservedTransaction {
    inner: Box<dyn DatabaseTransaction>,
    metrics: DatabaseMetrics,
    timings: bcode_metrics::MetricsRegistry,
}

impl ObservedTransaction {
    /// Whoever is given a database learns from `AlreadyInTransaction` that it is a transaction, as
    /// a migration runner does. Nothing began or failed then, so nothing is recorded.
    fn record_begin<T>(&self, started: Option<Instant>, result: &Result<T, DatabaseError>) {
        if !matches!(result, Err(DatabaseError::AlreadyInTransaction)) {
            self.record(DatabaseOperation::Begin, None, started, result);
        }
    }

    fn record<T>(
        &self,
        operation: DatabaseOperation,
        table: Option<&str>,
        started: Option<Instant>,
        result: &Result<T, DatabaseError>,
    ) {
        record_timing(&self.timings, operation, table, started);
        self.metrics.record(
            operation,
            table,
            "active",
            result.is_ok(),
            elapsed_ms(started),
        );
    }
}

struct ObservedSavepoint {
    inner: Box<dyn Savepoint>,
    metrics: DatabaseMetrics,
}

impl ObservedDatabase {
    /// Wrap a database with centralized observability.
    ///
    /// Measurements go to `metrics`; nothing is recorded while it is disabled. `role` and `backend`
    /// label only the `database.operation.timeline` events, emitted for failed operations and those
    /// taking at least 100 ms, not the counters or histograms. Those events also carry table names
    /// as given. Use fixed, low-cardinality names for all three, never user data.
    #[must_use]
    pub fn new(
        inner: Box<dyn Database>,
        metrics: bcode_metrics::MetricsRegistry,
        role: impl Into<String>,
        backend: impl Into<String>,
    ) -> Self {
        Self {
            inner: Arc::new(inner),
            metrics: DatabaseMetrics::new(metrics.clone(), role, backend),
            timings: metrics,
        }
    }

    fn record<T>(
        &self,
        operation: DatabaseOperation,
        table: Option<&str>,
        started: Option<Instant>,
        result: &Result<T, DatabaseError>,
    ) {
        record_timing(&self.timings, operation, table, started);
        self.metrics.record(
            operation,
            table,
            "none",
            result.is_ok(),
            elapsed_ms(started),
        );
    }
}

#[async_trait]
impl Database for ObservedDatabase {
    async fn sqlite_change_observation(
        &self,
    ) -> Result<switchy_database::SqliteChangeObservation, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.sqlite_change_observation().await;
        self.record(DatabaseOperation::RawQuery, None, started, &result);
        result
    }

    async fn check_connection(&self) -> Result<(), DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.check_connection().await;
        self.record(DatabaseOperation::RawQuery, None, started, &result);
        result
    }

    async fn sqlite_integrity_check(&self) -> Result<Vec<Row>, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.sqlite_integrity_check().await;
        self.record(DatabaseOperation::RawQuery, None, started, &result);
        result
    }

    async fn sqlite_foreign_key_check(&self) -> Result<Vec<Row>, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.sqlite_foreign_key_check().await;
        self.record(DatabaseOperation::RawQuery, None, started, &result);
        result
    }

    async fn sqlite_checkpoint_truncate(&self) -> Result<Vec<Row>, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.sqlite_checkpoint_truncate().await;
        self.record(DatabaseOperation::RawQuery, None, started, &result);
        result
    }

    async fn sqlite_temp_store_memory(&self) -> Result<(), DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.sqlite_temp_store_memory().await;
        self.record(DatabaseOperation::RawExec, None, started, &result);
        result
    }

    async fn exec_update_count(
        &self,
        statement: &UpdateStatement<'_>,
    ) -> Result<u64, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.exec_update_count(statement).await;
        self.record(
            DatabaseOperation::Update,
            Some(statement.table_name),
            started,
            &result,
        );
        result
    }

    async fn exec_delete_count(
        &self,
        statement: &DeleteStatement<'_>,
    ) -> Result<u64, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.exec_delete_count(statement).await;
        self.record(
            DatabaseOperation::Delete,
            Some(statement.table_name),
            started,
            &result,
        );
        result
    }

    async fn begin_transaction_with_mode(
        &self,
        mode: TransactionMode,
    ) -> Result<Box<dyn DatabaseTransaction>, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.begin_transaction_with_mode(mode).await;
        self.record(DatabaseOperation::Begin, None, started, &result);
        result.map(|inner| {
            Box::new(ObservedTransaction {
                inner,
                metrics: self.metrics.clone(),
                timings: self.timings.clone(),
            }) as Box<dyn DatabaseTransaction>
        })
    }

    async fn query(&self, query: &SelectQuery<'_>) -> Result<Vec<Row>, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.query(query).await;
        record_rows(&self.timings, result.as_ref().ok());
        record_select_timing(&self.timings, query, started);
        self.record(
            DatabaseOperation::Select,
            Some(query.table_name),
            started,
            &result,
        );
        result
    }

    async fn query_first(&self, query: &SelectQuery<'_>) -> Result<Option<Row>, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.query_first(query).await;
        record_rows(&self.timings, result.as_ref().ok());
        record_select_timing(&self.timings, query, started);
        self.record(
            DatabaseOperation::Select,
            Some(query.table_name),
            started,
            &result,
        );
        result
    }

    async fn exec_update(
        &self,
        statement: &UpdateStatement<'_>,
    ) -> Result<Vec<Row>, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.exec_update(statement).await;
        self.record(
            DatabaseOperation::Update,
            Some(statement.table_name),
            started,
            &result,
        );
        result
    }

    async fn exec_update_first(
        &self,
        statement: &UpdateStatement<'_>,
    ) -> Result<Option<Row>, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.exec_update_first(statement).await;
        self.record(
            DatabaseOperation::Update,
            Some(statement.table_name),
            started,
            &result,
        );
        result
    }

    async fn exec_insert(&self, statement: &InsertStatement<'_>) -> Result<Row, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.exec_insert(statement).await;
        self.record(
            DatabaseOperation::Insert,
            Some(statement.table_name),
            started,
            &result,
        );
        result
    }

    async fn exec_upsert(
        &self,
        statement: &UpsertStatement<'_>,
    ) -> Result<Vec<Row>, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.exec_upsert(statement).await;
        self.record(
            DatabaseOperation::Upsert,
            Some(statement.table_name),
            started,
            &result,
        );
        result
    }

    async fn exec_upsert_first(
        &self,
        statement: &UpsertStatement<'_>,
    ) -> Result<Row, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.exec_upsert_first(statement).await;
        self.record(
            DatabaseOperation::Upsert,
            Some(statement.table_name),
            started,
            &result,
        );
        result
    }

    async fn exec_upsert_multi(
        &self,
        statement: &UpsertMultiStatement<'_>,
    ) -> Result<Vec<Row>, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.exec_upsert_multi(statement).await;
        self.record(
            DatabaseOperation::Upsert,
            Some(statement.table_name),
            started,
            &result,
        );
        result
    }

    async fn exec_delete(
        &self,
        statement: &DeleteStatement<'_>,
    ) -> Result<Vec<Row>, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.exec_delete(statement).await;
        self.record(
            DatabaseOperation::Delete,
            Some(statement.table_name),
            started,
            &result,
        );
        result
    }

    async fn exec_delete_first(
        &self,
        statement: &DeleteStatement<'_>,
    ) -> Result<Option<Row>, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.exec_delete_first(statement).await;
        self.record(
            DatabaseOperation::Delete,
            Some(statement.table_name),
            started,
            &result,
        );
        result
    }

    async fn begin_transaction(&self) -> Result<Box<dyn DatabaseTransaction>, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.begin_transaction().await;
        self.record(DatabaseOperation::Begin, None, started, &result);
        result.map(|inner| {
            Box::new(ObservedTransaction {
                inner,
                metrics: self.metrics.clone(),
                timings: self.timings.clone(),
            }) as Box<dyn DatabaseTransaction>
        })
    }

    async fn exec_create_table(
        &self,
        statement: &schema::CreateTableStatement<'_>,
    ) -> Result<(), DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.exec_create_table(statement).await;
        self.record(
            DatabaseOperation::CreateTable,
            Some(statement.table_name),
            started,
            &result,
        );
        result
    }
    async fn exec_drop_table(
        &self,
        statement: &schema::DropTableStatement<'_>,
    ) -> Result<(), DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.exec_drop_table(statement).await;
        self.record(
            DatabaseOperation::DropTable,
            Some(statement.table_name),
            started,
            &result,
        );
        result
    }
    async fn exec_create_index(
        &self,
        statement: &schema::CreateIndexStatement<'_>,
    ) -> Result<(), DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.exec_create_index(statement).await;
        self.record(
            DatabaseOperation::CreateIndex,
            Some(statement.table_name),
            started,
            &result,
        );
        result
    }
    async fn exec_drop_index(
        &self,
        statement: &schema::DropIndexStatement<'_>,
    ) -> Result<(), DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.exec_drop_index(statement).await;
        self.record(
            DatabaseOperation::DropIndex,
            Some(statement.table_name),
            started,
            &result,
        );
        result
    }
    async fn exec_alter_table(
        &self,
        statement: &schema::AlterTableStatement<'_>,
    ) -> Result<(), DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.exec_alter_table(statement).await;
        self.record(
            DatabaseOperation::AlterTable,
            Some(statement.table_name),
            started,
            &result,
        );
        result
    }
    async fn table_exists(&self, table_name: &str) -> Result<bool, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.table_exists(table_name).await;
        self.record(
            DatabaseOperation::TableExists,
            Some(table_name),
            started,
            &result,
        );
        result
    }
    async fn list_tables(&self) -> Result<Vec<String>, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.list_tables().await;
        self.record(DatabaseOperation::ListTables, None, started, &result);
        result
    }
    async fn get_table_info(
        &self,
        table_name: &str,
    ) -> Result<Option<schema::TableInfo>, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.get_table_info(table_name).await;
        self.record(
            DatabaseOperation::TableInfo,
            Some(table_name),
            started,
            &result,
        );
        result
    }
    async fn get_table_columns(
        &self,
        table_name: &str,
    ) -> Result<Vec<schema::ColumnInfo>, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.get_table_columns(table_name).await;
        self.record(
            DatabaseOperation::TableColumns,
            Some(table_name),
            started,
            &result,
        );
        result
    }
    async fn column_exists(
        &self,
        table_name: &str,
        column_name: &str,
    ) -> Result<bool, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.column_exists(table_name, column_name).await;
        self.record(
            DatabaseOperation::ColumnExists,
            Some(table_name),
            started,
            &result,
        );
        result
    }
    fn trigger_close(&self) -> Result<(), DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.trigger_close();
        self.record(DatabaseOperation::Close, None, started, &result);
        result
    }
    async fn close(&self) -> Result<(), DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.close().await;
        self.record(DatabaseOperation::Close, None, started, &result);
        result
    }
    async fn clear_connection_cache(&self) {
        let started = self.metrics.started_at();
        self.inner.clear_connection_cache().await;
        self.metrics.record(
            DatabaseOperation::ClearConnectionCache,
            None,
            "none",
            true,
            elapsed_ms(started),
        );
    }
}

#[async_trait]
impl Database for ObservedTransaction {
    async fn sqlite_change_observation(
        &self,
    ) -> Result<switchy_database::SqliteChangeObservation, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.sqlite_change_observation().await;
        self.record(DatabaseOperation::RawQuery, None, started, &result);
        result
    }

    async fn check_connection(&self) -> Result<(), DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.check_connection().await;
        self.record(DatabaseOperation::RawQuery, None, started, &result);
        result
    }

    async fn sqlite_integrity_check(&self) -> Result<Vec<Row>, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.sqlite_integrity_check().await;
        self.record(DatabaseOperation::RawQuery, None, started, &result);
        result
    }

    async fn sqlite_foreign_key_check(&self) -> Result<Vec<Row>, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.sqlite_foreign_key_check().await;
        self.record(DatabaseOperation::RawQuery, None, started, &result);
        result
    }

    async fn sqlite_checkpoint_truncate(&self) -> Result<Vec<Row>, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.sqlite_checkpoint_truncate().await;
        self.record(DatabaseOperation::RawQuery, None, started, &result);
        result
    }

    async fn sqlite_temp_store_memory(&self) -> Result<(), DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.sqlite_temp_store_memory().await;
        self.record(DatabaseOperation::RawExec, None, started, &result);
        result
    }

    async fn exec_update_count(
        &self,
        statement: &UpdateStatement<'_>,
    ) -> Result<u64, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.exec_update_count(statement).await;
        self.record(
            DatabaseOperation::Update,
            Some(statement.table_name),
            started,
            &result,
        );
        result
    }

    async fn exec_delete_count(
        &self,
        statement: &DeleteStatement<'_>,
    ) -> Result<u64, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.exec_delete_count(statement).await;
        self.record(
            DatabaseOperation::Delete,
            Some(statement.table_name),
            started,
            &result,
        );
        result
    }

    async fn begin_transaction_with_mode(
        &self,
        mode: TransactionMode,
    ) -> Result<Box<dyn DatabaseTransaction>, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.begin_transaction_with_mode(mode).await;
        self.record_begin(started, &result);
        result.map(|inner| {
            Box::new(Self {
                inner,
                metrics: self.metrics.clone(),
                timings: self.timings.clone(),
            }) as Box<dyn DatabaseTransaction>
        })
    }

    async fn query(&self, query: &SelectQuery<'_>) -> Result<Vec<Row>, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.query(query).await;
        record_rows(&self.timings, result.as_ref().ok());
        record_select_timing(&self.timings, query, started);
        self.record(
            DatabaseOperation::Select,
            Some(query.table_name),
            started,
            &result,
        );
        result
    }

    async fn query_first(&self, query: &SelectQuery<'_>) -> Result<Option<Row>, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.query_first(query).await;
        record_rows(&self.timings, result.as_ref().ok());
        record_select_timing(&self.timings, query, started);
        self.record(
            DatabaseOperation::Select,
            Some(query.table_name),
            started,
            &result,
        );
        result
    }

    async fn exec_update(
        &self,
        statement: &UpdateStatement<'_>,
    ) -> Result<Vec<Row>, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.exec_update(statement).await;
        self.record(
            DatabaseOperation::Update,
            Some(statement.table_name),
            started,
            &result,
        );
        result
    }

    async fn exec_update_first(
        &self,
        statement: &UpdateStatement<'_>,
    ) -> Result<Option<Row>, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.exec_update_first(statement).await;
        self.record(
            DatabaseOperation::Update,
            Some(statement.table_name),
            started,
            &result,
        );
        result
    }

    async fn exec_insert(&self, statement: &InsertStatement<'_>) -> Result<Row, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.exec_insert(statement).await;
        self.record(
            DatabaseOperation::Insert,
            Some(statement.table_name),
            started,
            &result,
        );
        result
    }

    async fn exec_upsert(
        &self,
        statement: &UpsertStatement<'_>,
    ) -> Result<Vec<Row>, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.exec_upsert(statement).await;
        self.record(
            DatabaseOperation::Upsert,
            Some(statement.table_name),
            started,
            &result,
        );
        result
    }

    async fn exec_upsert_first(
        &self,
        statement: &UpsertStatement<'_>,
    ) -> Result<Row, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.exec_upsert_first(statement).await;
        self.record(
            DatabaseOperation::Upsert,
            Some(statement.table_name),
            started,
            &result,
        );
        result
    }

    async fn exec_upsert_multi(
        &self,
        statement: &UpsertMultiStatement<'_>,
    ) -> Result<Vec<Row>, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.exec_upsert_multi(statement).await;
        self.record(
            DatabaseOperation::Upsert,
            Some(statement.table_name),
            started,
            &result,
        );
        result
    }

    async fn exec_delete(
        &self,
        statement: &DeleteStatement<'_>,
    ) -> Result<Vec<Row>, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.exec_delete(statement).await;
        self.record(
            DatabaseOperation::Delete,
            Some(statement.table_name),
            started,
            &result,
        );
        result
    }

    async fn exec_delete_first(
        &self,
        statement: &DeleteStatement<'_>,
    ) -> Result<Option<Row>, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.exec_delete_first(statement).await;
        self.record(
            DatabaseOperation::Delete,
            Some(statement.table_name),
            started,
            &result,
        );
        result
    }

    async fn begin_transaction(&self) -> Result<Box<dyn DatabaseTransaction>, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.begin_transaction().await;
        self.record_begin(started, &result);
        result.map(|inner| {
            Box::new(Self {
                inner,
                metrics: self.metrics.clone(),
                timings: self.timings.clone(),
            }) as Box<dyn DatabaseTransaction>
        })
    }

    async fn exec_create_table(
        &self,
        statement: &schema::CreateTableStatement<'_>,
    ) -> Result<(), DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.exec_create_table(statement).await;
        self.record(
            DatabaseOperation::CreateTable,
            Some(statement.table_name),
            started,
            &result,
        );
        result
    }
    async fn exec_drop_table(
        &self,
        statement: &schema::DropTableStatement<'_>,
    ) -> Result<(), DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.exec_drop_table(statement).await;
        self.record(
            DatabaseOperation::DropTable,
            Some(statement.table_name),
            started,
            &result,
        );
        result
    }
    async fn exec_create_index(
        &self,
        statement: &schema::CreateIndexStatement<'_>,
    ) -> Result<(), DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.exec_create_index(statement).await;
        self.record(
            DatabaseOperation::CreateIndex,
            Some(statement.table_name),
            started,
            &result,
        );
        result
    }
    async fn exec_drop_index(
        &self,
        statement: &schema::DropIndexStatement<'_>,
    ) -> Result<(), DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.exec_drop_index(statement).await;
        self.record(
            DatabaseOperation::DropIndex,
            Some(statement.table_name),
            started,
            &result,
        );
        result
    }
    async fn exec_alter_table(
        &self,
        statement: &schema::AlterTableStatement<'_>,
    ) -> Result<(), DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.exec_alter_table(statement).await;
        self.record(
            DatabaseOperation::AlterTable,
            Some(statement.table_name),
            started,
            &result,
        );
        result
    }
    async fn table_exists(&self, table_name: &str) -> Result<bool, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.table_exists(table_name).await;
        self.record(
            DatabaseOperation::TableExists,
            Some(table_name),
            started,
            &result,
        );
        result
    }
    async fn list_tables(&self) -> Result<Vec<String>, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.list_tables().await;
        self.record(DatabaseOperation::ListTables, None, started, &result);
        result
    }
    async fn get_table_info(
        &self,
        table_name: &str,
    ) -> Result<Option<schema::TableInfo>, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.get_table_info(table_name).await;
        self.record(
            DatabaseOperation::TableInfo,
            Some(table_name),
            started,
            &result,
        );
        result
    }
    async fn get_table_columns(
        &self,
        table_name: &str,
    ) -> Result<Vec<schema::ColumnInfo>, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.get_table_columns(table_name).await;
        self.record(
            DatabaseOperation::TableColumns,
            Some(table_name),
            started,
            &result,
        );
        result
    }
    async fn column_exists(
        &self,
        table_name: &str,
        column_name: &str,
    ) -> Result<bool, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.column_exists(table_name, column_name).await;
        self.record(
            DatabaseOperation::ColumnExists,
            Some(table_name),
            started,
            &result,
        );
        result
    }
    fn trigger_close(&self) -> Result<(), DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.trigger_close();
        self.record(DatabaseOperation::Close, None, started, &result);
        result
    }
    async fn close(&self) -> Result<(), DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.close().await;
        self.record(DatabaseOperation::Close, None, started, &result);
        result
    }
    async fn clear_connection_cache(&self) {
        let started = self.metrics.started_at();
        self.inner.clear_connection_cache().await;
        self.metrics.record(
            DatabaseOperation::ClearConnectionCache,
            None,
            "active",
            true,
            elapsed_ms(started),
        );
    }
}

#[async_trait]
impl DatabaseTransaction for ObservedTransaction {
    async fn commit(self: Box<Self>) -> Result<(), DatabaseError> {
        let Self {
            inner,
            metrics,
            timings,
        } = *self;
        let started = metrics.started_at();
        let result = inner.commit().await;
        record_timing(&timings, DatabaseOperation::Commit, None, started);
        metrics.record(
            DatabaseOperation::Commit,
            None,
            "active",
            result.is_ok(),
            elapsed_ms(started),
        );
        result
    }

    async fn rollback(self: Box<Self>) -> Result<(), DatabaseError> {
        let Self {
            inner,
            metrics,
            timings,
        } = *self;
        let started = metrics.started_at();
        let result = inner.rollback().await;
        record_timing(&timings, DatabaseOperation::Rollback, None, started);
        metrics.record(
            DatabaseOperation::Rollback,
            None,
            "active",
            result.is_ok(),
            elapsed_ms(started),
        );
        result
    }

    async fn savepoint(&self, name: &str) -> Result<Box<dyn Savepoint>, DatabaseError> {
        let started = self.metrics.started_at();
        let result = self.inner.savepoint(name).await;
        self.record(DatabaseOperation::Savepoint, None, started, &result);
        result.map(|inner| {
            Box::new(ObservedSavepoint {
                inner,
                metrics: self.metrics.clone(),
            }) as Box<dyn Savepoint>
        })
    }

    async fn find_cascade_targets(
        &self,
        table_name: &str,
    ) -> Result<schema::DropPlan, DatabaseError> {
        self.inner.find_cascade_targets(table_name).await
    }

    async fn has_any_dependents(&self, table_name: &str) -> Result<bool, DatabaseError> {
        self.inner.has_any_dependents(table_name).await
    }

    async fn get_direct_dependents(
        &self,
        table_name: &str,
    ) -> Result<std::collections::BTreeSet<String>, DatabaseError> {
        self.inner.get_direct_dependents(table_name).await
    }
}

#[async_trait]
impl Savepoint for ObservedSavepoint {
    async fn release(self: Box<Self>) -> Result<(), DatabaseError> {
        let Self { inner, metrics } = *self;
        let started = metrics.started_at();
        let result = inner.release().await;
        metrics.record(
            DatabaseOperation::SavepointRelease,
            None,
            "active",
            result.is_ok(),
            elapsed_ms(started),
        );
        result
    }

    async fn rollback_to(self: Box<Self>) -> Result<(), DatabaseError> {
        let Self { inner, metrics } = *self;
        let started = metrics.started_at();
        let result = inner.rollback_to().await;
        metrics.record(
            DatabaseOperation::SavepointRollback,
            None,
            "active",
            result.is_ok(),
            elapsed_ms(started),
        );
        result
    }

    fn name(&self) -> &str {
        self.inner.name()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_metrics::MetricsRegistry;
    use switchy::database::query::{delete, insert, select, update, upsert};
    use switchy::database::rusqlite::RusqliteDatabase;
    use switchy::database::schema::{
        Column, DataType, alter_table, create_index, create_table, drop_index, drop_table,
    };

    fn observed_with_registry(metrics: MetricsRegistry) -> ObservedDatabase {
        ObservedDatabase::new(Box::new(direct_database()), metrics, "test", "sqlite")
    }

    fn observed(metrics: &MetricsRegistry) -> ObservedDatabase {
        observed_with_registry(metrics.clone())
    }

    #[tokio::test]
    async fn change_observations_are_forwarded_without_mutation() {
        let metrics = MetricsRegistry::in_memory();
        let database = observed(&metrics);
        let before = database
            .sqlite_change_observation()
            .await
            .expect("observation");
        assert_eq!(
            before,
            database.sqlite_change_observation().await.expect("stable")
        );
        database.close().await.expect("close");
        assert!(matches!(
            database.sqlite_change_observation().await,
            Err(DatabaseError::ConnectionClosed)
        ));
    }

    #[tokio::test]
    async fn typed_maintenance_preserves_results_and_closed_errors() {
        let metrics = MetricsRegistry::in_memory();
        let database = observed(&metrics);
        database.check_connection().await.expect("healthy");
        database
            .sqlite_temp_store_memory()
            .await
            .expect("temporary storage");
        let integrity = database.sqlite_integrity_check().await.expect("integrity");
        assert_eq!(integrity.len(), 1);
        assert_eq!(
            database
                .sqlite_foreign_key_check()
                .await
                .expect("foreign keys"),
            [] as [switchy_database::Row; 0]
        );
        assert_eq!(
            database
                .sqlite_checkpoint_truncate()
                .await
                .expect("checkpoint")
                .len(),
            1
        );
        assert_eq!(
            metrics
                .report()
                .snapshot
                .counters
                .get("database.operation.total"),
            Some(&5)
        );
        database.close().await.expect("close");
        assert!(
            database
                .check_connection()
                .await
                .expect_err("closed")
                .is_connection_error()
        );
    }

    async fn run_benchmark_workload(database: &dyn Database, samples: u32) {
        database
            .exec_create_table(
                &create_table("benchmark_items")
                    .column(Column {
                        name: "id".to_owned(),
                        nullable: false,
                        auto_increment: false,
                        data_type: DataType::Int,
                        default: None,
                    })
                    .primary_key("id"),
            )
            .await
            .expect("benchmark table");
        for value in 0..samples {
            database
                .exec_insert(&insert("benchmark_items").value("id", i64::from(value)))
                .await
                .expect("benchmark insert");
            database
                .query(&select("benchmark_items").columns(&["id"]).limit(1))
                .await
                .expect("benchmark select");
            database
                .exec_delete(&delete("benchmark_items"))
                .await
                .expect("benchmark delete");
        }
    }

    fn direct_database() -> RusqliteDatabase {
        use switchy::database_connection::{SqliteAccess, SqliteOpenOptions, open_sqlite_rusqlite};
        open_sqlite_rusqlite(
            std::path::Path::new(":memory:"),
            &SqliteOpenOptions {
                access: SqliteAccess::ReadWriteCreate,
                allow_uri: false,
                busy_timeout: std::time::Duration::from_secs(5),
                foreign_keys: false,
                connections: std::num::NonZeroUsize::new(1).expect("one connection"),
            },
        )
        .expect("in-memory sqlite")
    }

    async fn benchmark_elapsed(database: &dyn Database, samples: u32) -> u128 {
        let started = Instant::now();
        run_benchmark_workload(database, samples).await;
        started.elapsed().as_nanos()
    }

    fn median(values: &mut [u128]) -> u128 {
        values.sort_unstable();
        values[values.len() / 2]
    }

    #[tokio::test]
    async fn physical_timings_cover_real_operations_and_commit_without_values() {
        let metrics = MetricsRegistry::in_memory();
        let database = observed(&metrics);
        run_benchmark_workload(&database, 3).await;
        let transaction = database.begin_transaction().await.expect("begin");
        transaction
            .query(&select("benchmark_items").columns(&["id"]).limit(1))
            .await
            .expect("transaction query");
        transaction.commit().await.expect("commit");
        let snapshot = metrics.snapshot();
        for (name, count) in [
            ("database.physical.insert.other.duration_ms", 3),
            ("database.physical.select.other.duration_ms", 4),
            ("database.physical.delete.other.duration_ms", 3),
            ("database.physical.begin.none.duration_ms", 1),
            ("database.physical.commit.none.duration_ms", 1),
        ] {
            assert_eq!(
                snapshot
                    .histograms
                    .get(name)
                    .expect("timed operation")
                    .count,
                count
            );
        }
        assert!(
            snapshot
                .histograms
                .keys()
                .all(|key| !key.contains("benchmark_items"))
        );
    }

    #[test]
    fn select_shapes_distinguish_sorted_latest_from_bounded_inventory() {
        use switchy::database::query::SortDirection;
        let metrics = MetricsRegistry::in_memory();
        let latest = select("turn_evidence")
            .columns(&["event_seq"])
            .sort("event_seq", SortDirection::Desc)
            .limit(1);
        record_select_timing(&metrics, &latest, Some(Instant::now()));
        let inventory = select("turn_evidence")
            .columns(&["event_seq"])
            .sort("turn_id", SortDirection::Asc)
            .limit(33);
        record_select_timing(&metrics, &inventory, Some(Instant::now()));
        let snapshot = metrics.snapshot();
        for name in [
            "database.physical.select_shape.turn_evidence.sorted_one.duration_ms",
            "database.physical.select_shape.turn_evidence.sorted_bounded.duration_ms",
        ] {
            assert_eq!(snapshot.histograms[name].count, 1);
        }
    }

    #[test]
    fn physical_timing_buckets_are_bounded_and_disabled_is_noop() {
        let metrics = MetricsRegistry::in_memory();
        for index in 0..100 {
            record_timing(
                &metrics,
                DatabaseOperation::Select,
                Some(&format!("private_table_{index}")),
                Some(Instant::now()),
            );
        }
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.histograms.len(), 1);
        assert_eq!(
            snapshot.histograms["database.physical.select.other.duration_ms"].count,
            100
        );
        let disabled = MetricsRegistry::disabled();
        record_timing(&disabled, DatabaseOperation::Select, Some("events"), None);
        assert!(disabled.snapshot().histograms.is_empty());
    }

    #[tokio::test]
    #[ignore = "manual release benchmark"]
    async fn benchmark_instrumentation_overhead() {
        const SAMPLES: u32 = 2_000;
        const ROUNDS: usize = 9;
        let mut direct_rounds = Vec::with_capacity(ROUNDS);
        let mut disabled_rounds = Vec::with_capacity(ROUNDS);
        let mut enabled_rounds = Vec::with_capacity(ROUNDS);

        for round in 0..ROUNDS {
            let direct = direct_database();
            let disabled = observed_with_registry(MetricsRegistry::disabled());
            let enabled = observed_with_registry(MetricsRegistry::in_memory());
            match round % 3 {
                0 => {
                    direct_rounds.push(benchmark_elapsed(&direct, SAMPLES).await);
                    disabled_rounds.push(benchmark_elapsed(&disabled, SAMPLES).await);
                    enabled_rounds.push(benchmark_elapsed(&enabled, SAMPLES).await);
                }
                1 => {
                    enabled_rounds.push(benchmark_elapsed(&enabled, SAMPLES).await);
                    direct_rounds.push(benchmark_elapsed(&direct, SAMPLES).await);
                    disabled_rounds.push(benchmark_elapsed(&disabled, SAMPLES).await);
                }
                _ => {
                    disabled_rounds.push(benchmark_elapsed(&disabled, SAMPLES).await);
                    enabled_rounds.push(benchmark_elapsed(&enabled, SAMPLES).await);
                    direct_rounds.push(benchmark_elapsed(&direct, SAMPLES).await);
                }
            }
        }
        let direct_ns = median(&mut direct_rounds);
        let disabled_ns = median(&mut disabled_rounds);
        let enabled_ns = median(&mut enabled_rounds);

        let overhead_percent =
            |observed: u128| observed.saturating_sub(direct_ns).saturating_mul(10_000) / direct_ns;
        eprintln!(
            "database observability benchmark ({ROUNDS} median rounds x {SAMPLES} insert/select/delete cycles): direct={} ns/cycle, disabled={} ns/cycle ({}.{:02}%), enabled={} ns/cycle ({}.{:02}%)",
            direct_ns / u128::from(SAMPLES),
            disabled_ns / u128::from(SAMPLES),
            overhead_percent(disabled_ns) / 100,
            overhead_percent(disabled_ns) % 100,
            enabled_ns / u128::from(SAMPLES),
            overhead_percent(enabled_ns) / 100,
            overhead_percent(enabled_ns) % 100,
        );
    }

    #[tokio::test]
    async fn transaction_modes_and_affected_counts_are_forwarded() {
        let metrics = MetricsRegistry::in_memory();
        let database = observed(&metrics);
        database
            .exec_create_table(&create_table("items").column(Column {
                name: "id".to_owned(),
                nullable: false,
                auto_increment: false,
                data_type: DataType::Int,
                default: None,
            }))
            .await
            .expect("create");
        database
            .exec_insert(&insert("items").value("id", 1))
            .await
            .expect("insert");
        assert_eq!(
            database
                .exec_update_count(&update("items").value("id", 2))
                .await
                .expect("update"),
            1
        );
        for mode in [
            TransactionMode::Deferred,
            TransactionMode::Immediate,
            TransactionMode::Exclusive,
        ] {
            let transaction = database
                .begin_transaction_with_mode(mode)
                .await
                .expect("mode");
            assert_eq!(
                transaction
                    .exec_update_count(&update("items").value("id", 3))
                    .await
                    .expect("transaction update"),
                1
            );
            assert_eq!(
                transaction
                    .exec_delete_count(&delete("items"))
                    .await
                    .expect("transaction delete"),
                1
            );
            transaction.rollback().await.expect("rollback");
        }
        assert_eq!(
            database
                .exec_delete_count(&delete("items"))
                .await
                .expect("delete"),
            1
        );
        assert_eq!(
            database
                .exec_delete_count(&delete("items"))
                .await
                .expect("empty delete"),
            0
        );
        database
            .exec_update_count(&update("missing_table").value("id", "count-operation-secret"))
            .await
            .expect_err("forward error");
        assert_eq!(
            metrics.snapshot().counters.get("database.operation.total"),
            Some(&18)
        );
        let serialized = serde_json::to_string(&metrics.snapshot()).expect("metrics snapshot");
        assert!(!serialized.contains("count-operation-secret"));
    }

    #[tokio::test]
    async fn close_is_forwarded_and_observed() {
        let metrics = MetricsRegistry::in_memory();
        let database = observed(&metrics);
        database.close().await.expect("close forwards");
        assert_eq!(
            metrics.snapshot().counters.get("database.operation.total"),
            Some(&1)
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn typed_raw_schema_and_transaction_operations_are_observed() {
        let metrics = MetricsRegistry::default();
        let database = observed(&metrics);
        database
            .exec_create_table(
                &create_table("items")
                    .column(Column {
                        name: "id".to_owned(),
                        nullable: false,
                        auto_increment: false,
                        data_type: DataType::Int,
                        default: None,
                    })
                    .column(Column {
                        name: "name".to_owned(),
                        nullable: false,
                        auto_increment: false,
                        data_type: DataType::Text,
                        default: None,
                    })
                    .primary_key("id"),
            )
            .await
            .expect("create table");
        database
            .exec_insert(&insert("items").value("id", 1).value("name", "first"))
            .await
            .expect("insert");
        database
            .exec_update(&update("items").value("name", "updated"))
            .await
            .expect("update");
        database
            .exec_upsert(
                &upsert("items")
                    .value("id", 1)
                    .value("name", "upserted")
                    .unique(&["id"]),
            )
            .await
            .expect("upsert");
        database
            .exec_insert(&insert("items").value("id", 3).value("name", "deleted"))
            .await
            .expect("insert deleted row");
        database
            .exec_delete(&delete("items").limit(1))
            .await
            .expect("delete");
        database
            .exec_create_index(&create_index("items_name_idx").table("items").column("name"))
            .await
            .expect("create index");
        assert!(database.table_exists("items").await.expect("table exists"));
        assert!(
            database
                .column_exists("items", "name")
                .await
                .expect("column exists")
        );
        assert_ne!(
            database.list_tables().await.expect("list tables"),
            [] as [std::string::String; 0]
        );
        assert!(
            database
                .get_table_info("items")
                .await
                .expect("table info")
                .is_some()
        );
        assert_ne!(
            database
                .get_table_columns("items")
                .await
                .expect("table columns"),
            [] as [switchy_database::schema::ColumnInfo; 0]
        );
        assert_eq!(
            database
                .query(&select("items"))
                .await
                .expect("select")
                .len(),
            1
        );
        let transaction = database.begin_transaction().await.expect("begin");
        transaction
            .query(&select("missing_table"))
            .await
            .expect_err("missing transaction table should fail");
        transaction
            .exec_insert(&insert("items").value("id", 2).value("name", "second"))
            .await
            .expect("transaction insert");
        let savepoint = transaction.savepoint("safe_name").await.expect("savepoint");
        savepoint.release().await.expect("release savepoint");
        transaction.commit().await.expect("commit");
        let transaction = database.begin_transaction().await.expect("begin rollback");
        let savepoint = transaction
            .savepoint("rollback_name")
            .await
            .expect("rollback savepoint");
        savepoint
            .rollback_to()
            .await
            .expect("rollback to savepoint");
        transaction.rollback().await.expect("rollback transaction");
        database
            .exec_drop_index(&drop_index("items_name_idx", "items"))
            .await
            .expect("drop index");
        database
            .exec_alter_table(&alter_table("items").add_column(
                "extra".to_owned(),
                DataType::Text,
                true,
                None,
            ))
            .await
            .expect("alter table");
        database
            .exec_create_table(&create_table("discarded").column(Column {
                name: "id".to_owned(),
                nullable: false,
                auto_increment: false,
                data_type: DataType::Int,
                default: None,
            }))
            .await
            .expect("create discarded table");
        database
            .exec_drop_table(&drop_table("discarded"))
            .await
            .expect("drop table");

        let report = metrics.report();
        assert!(
            report
                .snapshot
                .counters
                .get("database.operation.total")
                .is_some_and(|count| *count >= 24)
        );
        let descriptors = &report.descriptors;
        let aggregate = descriptors
            .get("database.operation.total")
            .expect("aggregate descriptor");
        assert_eq!(
            aggregate.label_keys,
            vec![
                "database_backend".to_owned(),
                "database_role".to_owned(),
                "operation".to_owned(),
                "outcome".to_owned(),
                "table".to_owned(),
                "transaction".to_owned(),
            ]
        );
        let serialized = serde_json::to_string(&report).expect("serialize report");
        assert!(!serialized.contains("secret-user-value"));
        assert!(!serialized.contains("raw-exec-secret"));
        assert!(!serialized.contains("parameterized-exec-secret"));
        assert!(!serialized.contains("exec-parameter-secret"));
        assert!(!serialized.contains("parameterized-query-secret"));
        assert!(!serialized.contains("parameter-value-secret"));
        assert!(!serialized.contains("second"));
        assert!(!serialized.contains("SELECT *"));
        let timeline_events = report
            .events
            .iter()
            .filter(|event| event.name == "database.operation.timeline")
            .collect::<Vec<_>>();
        assert_ne!(timeline_events, [] as [&bcode_metrics::MetricEvent; 0]);
        for event in &timeline_events {
            assert_eq!(
                event.labels.get("database_role").map(String::as_str),
                Some("test")
            );
            assert_eq!(
                event.labels.get("database_backend").map(String::as_str),
                Some("sqlite")
            );
            assert_eq!(
                event.labels.get("outcome").map(String::as_str),
                Some("error")
            );
            assert!(event.labels.contains_key("operation"));
            assert!(event.labels.contains_key("transaction"));
        }
        let transaction_select = timeline_events
            .iter()
            .find(|event| {
                event.labels.get("operation").map(String::as_str) == Some("select")
                    && event.labels.get("transaction").map(String::as_str) == Some("active")
            })
            .expect("transaction select timeline event");
        assert_eq!(
            transaction_select.labels.get("table").map(String::as_str),
            Some("missing_table")
        );
    }

    #[test]
    fn only_a_database_in_use_is_a_lock_error() {
        for words in [
            "Locking error: Failed locking file '/tmp/session.db-wal'",
            "failed locking file",
            "database is locked",
            "database busy",
        ] {
            assert!(super::is_database_lock_error(words), "{words}");
        }
        assert!(!super::is_database_lock_error("permission denied"));
    }

    #[tokio::test]
    async fn finding_out_about_a_transaction_is_not_a_failed_begin() {
        let metrics = MetricsRegistry::in_memory();
        let database = observed(&metrics);
        let transaction = database.begin_transaction().await.expect("begin");
        let before = metrics.report().snapshot;
        assert!(matches!(
            transaction.begin_transaction().await,
            Err(DatabaseError::AlreadyInTransaction)
        ));
        assert!(matches!(
            transaction
                .begin_transaction_with_mode(TransactionMode::Deferred)
                .await,
            Err(DatabaseError::AlreadyInTransaction)
        ));
        let after = metrics.report().snapshot;
        assert_eq!(after.counters, before.counters);
        assert_eq!(
            after.histograms["database.physical.begin.none.duration_ms"].count,
            1
        );
        transaction.rollback().await.expect("rollback");
    }
}

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Telemetry storage primitives for brouter.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use brouter_provider_models::ModelId;
use brouter_telemetry_models::{RoutingEvent, RoutingEventKind, SessionSummary, UsageEvent};
use serde_json::Value;
use switchy_database::query::{FilterableQuery, SortDirection};
use switchy_database::schema::{Column, DataType, alter_table, create_table};
use switchy_database::{Database, DatabaseError, DatabaseValue, Row};
use thiserror::Error;

/// Telemetry storage error.
#[derive(Debug, Error)]
pub enum TelemetryError {
    #[error("failed to initialize SQLite telemetry database: {0}")]
    InitSqlite(#[from] switchy_database_connection::InitSqliteRusqliteError),
    #[error("telemetry database error: {0}")]
    Database(#[from] DatabaseError),
}

/// Telemetry store used by the local service.
///
/// Clones share the same underlying storage.
#[derive(Debug, Clone)]
pub struct TelemetryStore {
    backend: TelemetryBackend,
}

impl Default for TelemetryStore {
    fn default() -> Self {
        Self::memory()
    }
}

impl TelemetryStore {
    /// Creates an in-memory telemetry store.
    #[must_use]
    pub fn memory() -> Self {
        Self {
            backend: TelemetryBackend::Memory(Arc::new(Mutex::new(TelemetryMemory::default()))),
        }
    }

    /// Creates a `SQLite` telemetry store using `switchy_database`.
    ///
    /// An existing database at `path` is reused. Missing parent directories and
    /// tables are created, and newer columns are added to an older `usage_events`
    /// table.
    ///
    /// # Errors
    ///
    /// Returns an error when the `SQLite` database cannot be opened or the
    /// telemetry schema cannot be initialized or upgraded.
    pub async fn sqlite(path: &Path) -> Result<Self, TelemetryError> {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let database = switchy_database_connection::init_sqlite_rusqlite(Some(path))?;
        create_telemetry_tables(&*database).await?;
        add_missing_usage_columns(&*database).await?;
        Ok(Self {
            backend: TelemetryBackend::Database(Arc::new(database)),
        })
    }

    /// Records a usage event.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing telemetry database cannot persist the
    /// event.
    pub async fn record(&self, event: &UsageEvent) -> Result<(), TelemetryError> {
        match &self.backend {
            TelemetryBackend::Memory(memory) => {
                memory
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .usage_events
                    .push(event.clone());
            }
            TelemetryBackend::Database(database) => {
                database
                    .insert("usage_events")
                    .values(
                        USAGE_EVENT_COLUMNS
                            .iter()
                            .copied()
                            .zip([
                                DatabaseValue::Int64(
                                    i64::try_from(event.timestamp_ms).unwrap_or(i64::MAX),
                                ),
                                optional_string_value(event.session_id.as_deref()),
                                DatabaseValue::String(event.selected_model.to_string()),
                                optional_string_value(event.provider.as_deref()),
                                optional_string_value(event.upstream_model.as_deref()),
                                optional_string_value(event.service_tier.as_deref()),
                                optional_string_value(event.reasoning_effort.as_deref()),
                                json_vec_value(&event.resource_pools),
                                optional_string_value(
                                    event
                                        .judge_model
                                        .as_ref()
                                        .map(ToString::to_string)
                                        .as_deref(),
                                ),
                                optional_bool_value(event.judge_overridden),
                                optional_string_value(event.judge_error.as_deref()),
                                optional_string_value(event.judge_rationale.as_deref()),
                                json_vec_value(&event.routing_reasons),
                                optional_bool_value(event.fallback_used),
                                DatabaseValue::Real64(event.estimated_cost),
                                optional_u64_value(event.latency_ms),
                                optional_u16_value(event.status_code),
                                optional_string_value(event.provider_error.as_deref()),
                                optional_u64_value(event.prompt_tokens),
                                optional_u64_value(event.completion_tokens),
                                optional_u64_value(event.total_tokens),
                                optional_u64_value(event.context_tokens),
                                optional_u64_value(event.context_window),
                                optional_string_value(event.context_source.as_deref()),
                                DatabaseValue::Bool(event.success),
                            ])
                            .collect(),
                    )
                    .execute(&***database)
                    .await?;
            }
        }
        Ok(())
    }

    /// Records a structured routing event.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing telemetry database cannot persist the
    /// event. This includes a `SQLite` store that already holds the same
    /// `event_id`; the in-memory store accepts duplicates.
    pub async fn record_routing_event(&self, event: &RoutingEvent) -> Result<(), TelemetryError> {
        match &self.backend {
            TelemetryBackend::Memory(memory) => {
                memory
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .routing_events
                    .push(event.clone());
            }
            TelemetryBackend::Database(database) => {
                database
                    .insert("routing_events")
                    .values(
                        ROUTING_EVENT_COLUMNS
                            .iter()
                            .copied()
                            .zip([
                                DatabaseValue::Int64(
                                    i64::try_from(event.timestamp_ms).unwrap_or(i64::MAX),
                                ),
                                DatabaseValue::String(event.event_id.clone()),
                                optional_string_value(event.session_id.as_deref()),
                                DatabaseValue::String(event.request_id.clone()),
                                DatabaseValue::String(event.kind.as_str().to_string()),
                                optional_string_value(event.client.as_deref()),
                                DatabaseValue::String(event.payload.to_string()),
                            ])
                            .collect(),
                    )
                    .execute(&***database)
                    .await?;
            }
        }
        Ok(())
    }

    /// Returns all recorded usage events.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing telemetry database cannot be queried.
    pub async fn events(&self) -> Result<Vec<UsageEvent>, TelemetryError> {
        match &self.backend {
            TelemetryBackend::Memory(memory) => Ok(memory
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .usage_events
                .clone()),
            TelemetryBackend::Database(database) => Ok(database
                .select("usage_events")
                .sort("id", SortDirection::Asc)
                .execute(&***database)
                .await?
                .iter()
                .map(row_to_usage_event)
                .collect()),
        }
    }

    /// Returns all structured routing events.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing telemetry database cannot be queried.
    pub async fn routing_events(&self) -> Result<Vec<RoutingEvent>, TelemetryError> {
        match &self.backend {
            TelemetryBackend::Memory(memory) => Ok(memory
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .routing_events
                .clone()),
            TelemetryBackend::Database(database) => Ok(database
                .select("routing_events")
                .sort("id", SortDirection::Asc)
                .execute(&***database)
                .await?
                .iter()
                .map(row_to_routing_event)
                .collect()),
        }
    }

    /// Returns routing events for a session.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing telemetry database cannot be queried.
    pub async fn routing_events_for_session(
        &self,
        session_id: &str,
    ) -> Result<Vec<RoutingEvent>, TelemetryError> {
        match &self.backend {
            TelemetryBackend::Memory(memory) => Ok(memory
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .routing_events
                .iter()
                .filter(|event| event.session_id.as_deref() == Some(session_id))
                .cloned()
                .collect()),
            TelemetryBackend::Database(database) => Ok(database
                .select("routing_events")
                .where_eq("session_id", session_id)
                .sort("id", SortDirection::Asc)
                .execute(&***database)
                .await?
                .iter()
                .map(row_to_routing_event)
                .collect()),
        }
    }

    /// Returns summaries of sessions that have routing events.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing telemetry database cannot be queried.
    pub async fn sessions(&self) -> Result<Vec<SessionSummary>, TelemetryError> {
        Ok(session_summaries(&self.routing_events().await?))
    }

    /// Returns true when any event has been recorded for the session.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing telemetry database cannot be queried.
    pub async fn has_session(&self, session_id: &str) -> Result<bool, TelemetryError> {
        match &self.backend {
            TelemetryBackend::Memory(memory) => {
                let memory = memory
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                Ok(memory
                    .usage_events
                    .iter()
                    .any(|event| event.session_id.as_deref() == Some(session_id))
                    || memory
                        .routing_events
                        .iter()
                        .any(|event| event.session_id.as_deref() == Some(session_id)))
            }
            TelemetryBackend::Database(database) => {
                let rows = database
                    .select("usage_events")
                    .columns(&["id"])
                    .where_eq("session_id", session_id)
                    .limit(1)
                    .execute(&***database)
                    .await?;
                if !rows.is_empty() {
                    return Ok(true);
                }
                let rows = database
                    .select("routing_events")
                    .columns(&["id"])
                    .where_eq("session_id", session_id)
                    .limit(1)
                    .execute(&***database)
                    .await?;
                Ok(!rows.is_empty())
            }
        }
    }

    /// Returns the backing store kind for status/diagnostics.
    #[must_use]
    pub const fn backend_kind(&self) -> &'static str {
        match &self.backend {
            TelemetryBackend::Memory(_) => "memory",
            TelemetryBackend::Database(_) => "sqlite",
        }
    }
}

#[derive(Debug, Clone, Default)]
struct TelemetryMemory {
    usage_events: Vec<UsageEvent>,
    routing_events: Vec<RoutingEvent>,
}

#[derive(Debug, Clone)]
enum TelemetryBackend {
    Memory(Arc<Mutex<TelemetryMemory>>),
    Database(Arc<Box<dyn Database>>),
}

/// Returns the current Unix timestamp in milliseconds.
#[must_use]
pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        })
}

fn session_summaries(events: &[RoutingEvent]) -> Vec<SessionSummary> {
    #[derive(Default)]
    struct Accumulator {
        first_timestamp_ms: u64,
        last_timestamp_ms: u64,
        event_count: u64,
        requests: BTreeSet<String>,
    }

    let mut by_session = BTreeMap::<String, Accumulator>::new();
    for event in events {
        let Some(session_id) = &event.session_id else {
            continue;
        };
        let entry = by_session.entry(session_id.clone()).or_default();
        if entry.event_count == 0 || event.timestamp_ms < entry.first_timestamp_ms {
            entry.first_timestamp_ms = event.timestamp_ms;
        }
        entry.last_timestamp_ms = entry.last_timestamp_ms.max(event.timestamp_ms);
        entry.event_count = entry.event_count.saturating_add(1);
        entry.requests.insert(event.request_id.clone());
    }
    by_session
        .into_iter()
        .map(|(session_id, entry)| SessionSummary {
            session_id,
            first_timestamp_ms: entry.first_timestamp_ms,
            last_timestamp_ms: entry.last_timestamp_ms,
            event_count: entry.event_count,
            request_count: u64::try_from(entry.requests.len()).unwrap_or(u64::MAX),
        })
        .collect()
}

async fn create_telemetry_tables(database: &dyn Database) -> Result<(), DatabaseError> {
    let mut usage = create_table("usage_events").if_not_exists(true);
    for (name, data_type, nullable) in [
        ("id", DataType::BigInt, false),
        ("timestamp_ms", DataType::BigInt, false),
        ("session_id", DataType::Text, true),
        ("selected_model", DataType::Text, false),
        ("provider", DataType::Text, true),
        ("upstream_model", DataType::Text, true),
        ("service_tier", DataType::Text, true),
        ("reasoning_effort", DataType::Text, true),
        ("resource_pools", DataType::Text, true),
        ("judge_model", DataType::Text, true),
        ("judge_overridden", DataType::Int, true),
        ("judge_error", DataType::Text, true),
        ("judge_rationale", DataType::Text, true),
        ("routing_reasons", DataType::Text, true),
        ("fallback_used", DataType::Int, true),
        ("estimated_cost", DataType::Real, false),
        ("latency_ms", DataType::BigInt, true),
        ("status_code", DataType::Int, true),
        ("provider_error", DataType::Text, true),
        ("prompt_tokens", DataType::BigInt, true),
        ("completion_tokens", DataType::BigInt, true),
        ("total_tokens", DataType::BigInt, true),
        ("context_tokens", DataType::BigInt, true),
        ("context_window", DataType::BigInt, true),
        ("context_source", DataType::Text, true),
        ("success", DataType::Int, false),
    ] {
        usage = usage.column(Column {
            name: name.to_owned(),
            nullable,
            auto_increment: name == "id",
            data_type,
            default: None,
        });
    }
    usage.primary_key("id").execute(database).await?;
    let mut routing = create_table("routing_events").if_not_exists(true);
    for (name, data_type, nullable) in [
        ("id", DataType::BigInt, false),
        ("timestamp_ms", DataType::BigInt, false),
        ("event_id", DataType::Text, false),
        ("session_id", DataType::Text, true),
        ("request_id", DataType::Text, false),
        ("kind", DataType::Text, false),
        ("client", DataType::Text, true),
        ("payload_json", DataType::Text, false),
    ] {
        routing = routing.column(Column {
            name: name.to_owned(),
            nullable,
            auto_increment: name == "id",
            data_type,
            default: None,
        });
    }
    routing
        .primary_key("id")
        .unique_columns(["event_id"])
        .execute(database)
        .await?;
    Ok(())
}

/// Adds the columns that an older `usage_events` table lacks.
async fn add_missing_usage_columns(database: &dyn Database) -> Result<(), DatabaseError> {
    for (name, data_type) in ADD_USAGE_EVENT_COLUMNS {
        if database.column_exists("usage_events", name).await? {
            continue;
        }
        let added = alter_table("usage_events")
            .add_column((*name).to_owned(), data_type.clone(), true, None)
            .execute(database)
            .await;
        // Another process may have added it in the meantime.
        if let Err(error) = added
            && !database.column_exists("usage_events", name).await?
        {
            return Err(error);
        }
    }
    Ok(())
}

const ADD_USAGE_EVENT_COLUMNS: &[(&str, DataType)] = &[
    ("provider", DataType::Text),
    ("upstream_model", DataType::Text),
    ("service_tier", DataType::Text),
    ("reasoning_effort", DataType::Text),
    ("resource_pools", DataType::Text),
    ("judge_model", DataType::Text),
    ("judge_overridden", DataType::Int),
    ("judge_error", DataType::Text),
    ("judge_rationale", DataType::Text),
    ("routing_reasons", DataType::Text),
    ("fallback_used", DataType::Int),
    ("total_tokens", DataType::Int),
    ("context_tokens", DataType::Int),
    ("context_window", DataType::Int),
    ("context_source", DataType::Text),
];

const USAGE_EVENT_COLUMNS: &[&str] = &[
    "timestamp_ms",
    "session_id",
    "selected_model",
    "provider",
    "upstream_model",
    "service_tier",
    "reasoning_effort",
    "resource_pools",
    "judge_model",
    "judge_overridden",
    "judge_error",
    "judge_rationale",
    "routing_reasons",
    "fallback_used",
    "estimated_cost",
    "latency_ms",
    "status_code",
    "provider_error",
    "prompt_tokens",
    "completion_tokens",
    "total_tokens",
    "context_tokens",
    "context_window",
    "context_source",
    "success",
];

const ROUTING_EVENT_COLUMNS: &[&str] = &[
    "timestamp_ms",
    "event_id",
    "session_id",
    "request_id",
    "kind",
    "client",
    "payload_json",
];

fn optional_string_value(value: Option<&str>) -> DatabaseValue {
    DatabaseValue::StringOpt(value.map(ToOwned::to_owned))
}

fn optional_u64_value(value: Option<u64>) -> DatabaseValue {
    DatabaseValue::Int64Opt(value.map(|value| i64::try_from(value).unwrap_or(i64::MAX)))
}

fn optional_u16_value(value: Option<u16>) -> DatabaseValue {
    DatabaseValue::Int64Opt(value.map(i64::from))
}

fn optional_bool_value(value: Option<bool>) -> DatabaseValue {
    DatabaseValue::Int64Opt(value.map(i64::from))
}

fn json_vec_value(values: &[String]) -> DatabaseValue {
    if values.is_empty() {
        DatabaseValue::StringOpt(None)
    } else {
        DatabaseValue::String(serde_json::to_string(values).unwrap_or_else(|_| "[]".to_string()))
    }
}

fn row_to_usage_event(row: &Row) -> UsageEvent {
    UsageEvent {
        timestamp_ms: get_u64(row, "timestamp_ms"),
        session_id: optional_string_column(row, "session_id"),
        selected_model: ModelId::new(get_string(row, "selected_model")),
        provider: optional_string_column(row, "provider"),
        upstream_model: optional_string_column(row, "upstream_model"),
        service_tier: optional_string_column(row, "service_tier"),
        reasoning_effort: optional_string_column(row, "reasoning_effort"),
        resource_pools: vec_column(row, "resource_pools"),
        judge_model: optional_string_column(row, "judge_model").map(ModelId::new),
        judge_overridden: optional_bool_column(row, "judge_overridden"),
        judge_error: optional_string_column(row, "judge_error"),
        judge_rationale: optional_string_column(row, "judge_rationale"),
        routing_reasons: vec_column(row, "routing_reasons"),
        fallback_used: optional_bool_column(row, "fallback_used"),
        estimated_cost: row
            .get("estimated_cost")
            .and_then(|value| value.as_f64())
            .unwrap_or(0.0),
        latency_ms: optional_u64_column(row, "latency_ms"),
        status_code: row
            .get("status_code")
            .and_then(|value| value.as_i64())
            .and_then(|value| u16::try_from(value).ok()),
        provider_error: optional_string_column(row, "provider_error"),
        prompt_tokens: optional_u64_column(row, "prompt_tokens"),
        completion_tokens: optional_u64_column(row, "completion_tokens"),
        total_tokens: optional_u64_column(row, "total_tokens"),
        context_tokens: optional_u64_column(row, "context_tokens"),
        context_window: optional_u64_column(row, "context_window"),
        context_source: optional_string_column(row, "context_source"),
        success: row
            .get("success")
            .is_some_and(|value| value.as_bool().unwrap_or_else(|| value.as_i64() == Some(1))),
    }
}

fn row_to_routing_event(row: &Row) -> RoutingEvent {
    RoutingEvent {
        timestamp_ms: get_u64(row, "timestamp_ms"),
        event_id: get_string(row, "event_id"),
        session_id: optional_string_column(row, "session_id"),
        request_id: get_string(row, "request_id"),
        kind: RoutingEventKind::from_name(&get_string(row, "kind")),
        client: optional_string_column(row, "client"),
        payload: row
            .get("payload_json")
            .and_then(|value| {
                value
                    .as_str()
                    .and_then(|value| serde_json::from_str(value).ok())
            })
            .unwrap_or(Value::Null),
    }
}

fn optional_string_column(row: &Row, column: &str) -> Option<String> {
    row.get(column)
        .and_then(|value| value.as_str().map(ToOwned::to_owned))
}

fn optional_bool_column(row: &Row, column: &str) -> Option<bool> {
    row.get(column).and_then(|value| {
        value
            .as_bool()
            .or_else(|| value.as_i64().map(|value| value != 0))
    })
}

fn vec_column(row: &Row, column: &str) -> Vec<String> {
    row.get(column)
        .and_then(|value| {
            value
                .as_str()
                .and_then(|value| serde_json::from_str(value).ok())
        })
        .unwrap_or_default()
}

fn optional_u64_column(row: &Row, column: &str) -> Option<u64> {
    row.get(column)
        .and_then(|value| value.as_i64())
        .and_then(|value| u64::try_from(value).ok())
}

fn get_string(row: &Row, column: &str) -> String {
    row.get(column)
        .and_then(|value| value.as_str().map(ToOwned::to_owned))
        .unwrap_or_default()
}

fn get_u64(row: &Row, column: &str) -> u64 {
    row.get(column)
        .and_then(|value| value.as_i64())
        .and_then(|value| u64::try_from(value).ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn sqlite_store_adds_nullable_historical_columns_without_losing_rows() {
        use switchy_database::schema::{Column, create_table};

        let path =
            std::env::temp_dir().join(format!("brouter-telemetry-upgrade-{}.db", now_millis()));
        let database = switchy_database_connection::init_sqlite_rusqlite(Some(&path)).unwrap();
        create_table("usage_events")
            .column(Column {
                name: "id".to_owned(),
                nullable: false,
                auto_increment: false,
                data_type: DataType::Int,
                default: None,
            })
            .primary_key("id")
            .execute(&*database)
            .await
            .unwrap();
        database
            .insert("usage_events")
            .value("id", 7_i64)
            .execute(&*database)
            .await
            .unwrap();
        drop(database);

        for _ in 0..2 {
            let store = TelemetryStore::sqlite(&path).await.unwrap();
            let TelemetryBackend::Database(database) = &store.backend else {
                panic!("expected database backend");
            };
            let mut columns = vec!["id"];
            columns.extend(ADD_USAGE_EVENT_COLUMNS.iter().map(|(name, _)| *name));
            let rows = database
                .select("usage_events")
                .columns(&columns)
                .execute(&***database)
                .await
                .unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].get("id"), Some(DatabaseValue::Int64(7)));
            for (name, _) in ADD_USAGE_EVENT_COLUMNS {
                assert_eq!(
                    rows[0].get(name),
                    Some(DatabaseValue::Null),
                    "{name}: {rows:?}"
                );
            }
        }
        std::fs::remove_file(path).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_upgrade_of_an_older_table_is_an_error() {
        use std::os::unix::fs::PermissionsExt as _;

        let path =
            std::env::temp_dir().join(format!("brouter-telemetry-read-only-{}.db", now_millis()));
        let database = switchy_database_connection::init_sqlite_rusqlite(Some(&path)).unwrap();
        create_table("usage_events")
            .column(Column {
                name: "id".to_owned(),
                nullable: false,
                auto_increment: false,
                data_type: DataType::Int,
                default: None,
            })
            .primary_key("id")
            .execute(&*database)
            .await
            .unwrap();
        create_telemetry_tables(&*database).await.unwrap();
        drop(database);
        let set_mode = |mode| {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        };

        set_mode(0o400);
        // Root may write anyway.
        if std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .is_err()
        {
            let error = TelemetryStore::sqlite(&path).await.unwrap_err();
            assert!(matches!(error, TelemetryError::Database(_)), "{error}");
        }
        set_mode(0o600);
        TelemetryStore::sqlite(&path).await.unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn an_event_kind_of_a_newer_version_is_unknown() {
        let path = std::env::temp_dir().join(format!("brouter-telemetry-kind-{}.db", now_millis()));
        let store = TelemetryStore::sqlite(&path).await.unwrap();
        let TelemetryBackend::Database(database) = &store.backend else {
            panic!("expected database backend");
        };
        for kind in ["route_decision", "introspection_refresh", "teleportation"] {
            database
                .insert("routing_events")
                .value("timestamp_ms", 1_i64)
                .value("event_id", kind)
                .value("request_id", "r")
                .value("kind", kind)
                .value("payload_json", "{}")
                .execute(&***database)
                .await
                .unwrap();
        }
        let kinds = store
            .routing_events()
            .await
            .unwrap()
            .iter()
            .map(|event| event.kind)
            .collect::<Vec<_>>();
        assert_eq!(
            kinds,
            [
                RoutingEventKind::RouteDecision,
                RoutingEventKind::IntrospectionRefresh,
                RoutingEventKind::Unknown
            ]
        );
        std::fs::remove_file(path).unwrap();
        for kind in kinds {
            assert_eq!(serde_json::to_value(kind).unwrap(), kind.as_str());
        }
        let parsed = serde_json::from_value::<RoutingEventKind>(json!("teleportation")).unwrap();
        assert_eq!(parsed, RoutingEventKind::Unknown);
    }

    #[tokio::test]
    async fn sqlite_store_persists_usage_and_routing_events() {
        let path = std::env::temp_dir().join(format!("brouter-telemetry-{}.db", now_millis()));
        let store = TelemetryStore::sqlite(&path)
            .await
            .expect("sqlite store should initialize");
        let usage_event = UsageEvent {
            timestamp_ms: now_millis(),
            session_id: Some("session-a".to_string()),
            selected_model: ModelId::new("model-a"),
            provider: Some("provider-a".to_string()),
            upstream_model: Some("upstream-a".to_string()),
            service_tier: Some("priority".to_string()),
            reasoning_effort: Some("high".to_string()),
            resource_pools: vec!["priority_pool".to_string()],
            judge_model: Some(ModelId::new("judge-a")),
            judge_overridden: Some(true),
            judge_error: None,
            judge_rationale: Some("best fit".to_string()),
            routing_reasons: vec!["reason-a".to_string()],
            fallback_used: Some(false),
            estimated_cost: 0.25,
            latency_ms: Some(42),
            status_code: Some(200),
            provider_error: None,
            prompt_tokens: Some(3),
            completion_tokens: Some(2),
            total_tokens: Some(5),
            context_tokens: Some(5),
            context_window: Some(131_072),
            context_source: Some("provider_usage".to_string()),
            success: true,
        };
        let routing_event = RoutingEvent {
            timestamp_ms: now_millis(),
            event_id: "event-a".to_string(),
            session_id: Some("session-a".to_string()),
            request_id: "request-a".to_string(),
            kind: RoutingEventKind::RouteDecision,
            client: Some("test".to_string()),
            payload: json!({ "selected_model": "model-a" }),
        };

        store
            .record(&usage_event)
            .await
            .expect("usage event should be recorded");
        store
            .record_routing_event(&routing_event)
            .await
            .expect("routing event should be recorded");

        assert!(
            store
                .has_session("session-a")
                .await
                .expect("session lookup should work")
        );
        assert!(
            !store
                .has_session("missing' OR 1=1 --")
                .await
                .expect("literal session lookup")
        );
        assert!(store.record_routing_event(&routing_event).await.is_err());
        let usage_events = store.events().await.expect("events should load");
        assert_eq!(usage_events, vec![usage_event]);
        let routing_events = store
            .routing_events_for_session("session-a")
            .await
            .expect("routing events should load");
        assert_eq!(routing_events, vec![routing_event]);
        let other_events = store
            .routing_events_for_session("session-b")
            .await
            .expect("routing events should load");
        assert_eq!(other_events, Vec::new());
        let sessions = store.sessions().await.expect("sessions should load");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, "session-a");
        assert_eq!(sessions[0].request_count, 1);

        let _ = std::fs::remove_file(path);
    }
}

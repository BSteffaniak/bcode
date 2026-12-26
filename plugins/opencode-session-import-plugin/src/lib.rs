#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! `OpenCode` `SQLite` session import provider plugin.

mod history;

use bcode_config::SessionImportPathMode;
use bcode_plugin_sdk::path::display_from_current_dir;
use bcode_session_import::{
    DiscoverImportableSessionsRequest, DiscoverImportableSessionsResponse, ImportFailure,
    ImportSourceInfo, ImportableSession, ImportableSessionStatus, ImportableSessionSummary,
    ListImportSourcesResponse, LoadImportableSessionRequest, SESSION_REQUIRED_CODE,
    SessionImportService,
};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use futures::executor::block_on;
use history::{MessageV1, MessageV2, PartV1, Revert};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use switchy_database::query::{
    FilterableQuery as _, SelectQuery, Sort, SortDirection, count, join_columns, qualified_column,
    where_eq_expression,
};
use switchy_database::{Database, DatabaseValue, Row};
use switchy_database_connection::{SqliteAccess, SqliteOpenOptions, open_sqlite_rusqlite};

const MANIFEST: &str = include_str!("../bcode-plugin.toml");
const SOURCE_ID: &str = "opencode";
const SOURCE_DISPLAY_NAME: &str = "OpenCode";
const TITLE_MAX_CHARS: usize = 120;
/// Most sessions the answer to a file without a named session lists.
const LISTED_SESSIONS: usize = 20;

/// `OpenCode` session import provider plugin.
#[derive(Default)]
pub struct OpenCodeSessionImportPlugin;

impl Plugin for OpenCodeSessionImportPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn bcode_session_import::contract::v1::SessionImport>();
    }
}

impl bcode_session_import::contract::v1::SessionImport for OpenCodeSessionImportPlugin {
    async fn list_sources(&self, _cx: &Call) -> author::Result<ListImportSourcesResponse> {
        Ok(SessionImportService::list_sources(&OpenCodeSource).await)
    }

    async fn discover_sessions(
        &self,
        _cx: &Call,
        request: DiscoverImportableSessionsRequest,
    ) -> author::Result<Result<DiscoverImportableSessionsResponse, ImportFailure>> {
        Ok(SessionImportService::discover_sessions(&OpenCodeSource, request).await)
    }

    async fn load_session(
        &self,
        _cx: &Call,
        request: LoadImportableSessionRequest,
    ) -> author::Result<Result<ImportableSession, ImportFailure>> {
        Ok(SessionImportService::load_session(&OpenCodeSource, request).await)
    }
}

/// The `OpenCode` source behind the generated session-import provider.
struct OpenCodeSource;

impl SessionImportService for OpenCodeSource {
    fn list_sources(&self) -> Reply<'_, ListImportSourcesResponse> {
        Box::pin(std::future::ready(ListImportSourcesResponse {
            sources: vec![ImportSourceInfo {
                source_id: SOURCE_ID.to_string(),
                display_name: SOURCE_DISPLAY_NAME.to_string(),
                description: Some("OpenCode SQLite session history".to_string()),
            }],
        }))
    }

    fn discover_sessions(
        &self,
        request: DiscoverImportableSessionsRequest,
    ) -> Reply<'_, Result<DiscoverImportableSessionsResponse, ImportFailure>> {
        let sessions = if opencode_import_enabled() {
            discover_opencode_sessions(
                request.working_directory.as_deref().map(Path::new),
                request.include_diagnostics,
            )
        } else {
            Vec::new()
        };
        Box::pin(std::future::ready(Ok(DiscoverImportableSessionsResponse {
            sessions,
        })))
    }

    fn load_session(
        &self,
        request: LoadImportableSessionRequest,
    ) -> Reply<'_, Result<ImportableSession, ImportFailure>> {
        Box::pin(std::future::ready(load_session(&request)))
    }
}

type Reply<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

fn load_session(
    request: &LoadImportableSessionRequest,
) -> Result<ImportableSession, ImportFailure> {
    if request.source_id != SOURCE_ID {
        return Err(ImportFailure::new(
            "unsupported_source",
            "unsupported import source",
        ));
    }
    let load_failed =
        |error: ImportDatabaseError| ImportFailure::new("load_failed", error.to_string());
    let session_id = if request.external_session_id.is_empty() {
        only_session(Path::new(&request.locator)).map_err(load_failed)??
    } else {
        request.external_session_id.clone()
    };
    load_opencode_session(&request.locator, &session_id).map_err(load_failed)
}

/// The session of a database that holds exactly one, or a failure that lists its sessions.
fn only_session(path: &Path) -> Result<Result<String, ImportFailure>, ImportDatabaseError> {
    let connection = open_read_only(path)?;
    let sessions = list_sessions(connection.as_ref(), path, true)?;
    if let [session] = sessions.as_slice() {
        return Ok(Ok(session.external_session_id.clone()));
    }
    if sessions.is_empty() {
        return Err("this OpenCode database holds no sessions".into());
    }
    let mut message = format!(
        "this OpenCode database holds {} sessions; name one of them (`--session <SESSION_ID>` on the command line). Newest first:",
        sessions.len()
    );
    for session in sessions.iter().take(LISTED_SESSIONS) {
        let _ = write!(
            message,
            "\n  {}  {}  ({})",
            session.external_session_id,
            session.title.as_deref().unwrap_or("<untitled>"),
            session.working_directory.as_deref().unwrap_or("-")
        );
    }
    if sessions.len() > LISTED_SESSIONS {
        let _ = write!(message, "\n  and {} more", sessions.len() - LISTED_SESSIONS);
    }
    Ok(Err(ImportFailure::new(SESSION_REQUIRED_CODE, message)))
}

fn discover_opencode_sessions(
    working_directory: Option<&Path>,
    include_diagnostics: bool,
) -> Vec<ImportableSessionSummary> {
    let mut sessions = Vec::new();
    let paths = opencode_database_paths();
    if paths.is_empty() && include_diagnostics {
        sessions.push(diagnostic_summary(
            "opencode:no-paths",
            "No OpenCode database paths are configured or present",
        ));
    }
    for path in paths {
        if !path.exists() {
            if include_diagnostics {
                sessions.push(diagnostic_summary(
                    format!("opencode:{}", path.display()),
                    format!(
                        "OpenCode database not found: {}",
                        display_from_current_dir(&path)
                    ),
                ));
            }
            continue;
        }
        match discover_database_sessions(&path, working_directory) {
            Ok(mut discovered) => sessions.append(&mut discovered),
            Err(error) => {
                if include_diagnostics {
                    sessions.push(unavailable_summary(
                        format!("opencode:{}", path.display()),
                        format!(
                            "Could not scan OpenCode database {}: {error}",
                            display_from_current_dir(&path)
                        ),
                    ));
                }
            }
        }
    }
    sessions.sort_by(|left, right| {
        right
            .updated_at_ms
            .cmp(&left.updated_at_ms)
            .then_with(|| right.created_at_ms.cmp(&left.created_at_ms))
            .then_with(|| left.external_session_id.cmp(&right.external_session_id))
    });
    sessions
}

fn discover_database_sessions(
    path: &Path,
    working_directory: Option<&Path>,
) -> Result<Vec<ImportableSessionSummary>, ImportDatabaseError> {
    let connection = open_read_only(path)?;
    let mut sessions = list_sessions(connection.as_ref(), path, false)?;
    if let Some(working_directory) = working_directory {
        sessions.retain(|summary| {
            summary.working_directory.as_deref().map(Path::new) == Some(working_directory)
        });
    }
    Ok(sessions)
}

/// How a database stores its conversations; see [`history`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layout {
    V1,
    V2,
}

impl Layout {
    const fn session_table(self) -> &'static str {
        match self {
            Self::V1 => "session",
            Self::V2 => "session_v2",
        }
    }

    const fn message_table(self) -> &'static str {
        match self {
            Self::V1 => "message",
            Self::V2 => "session_message",
        }
    }
}

/// The layouts that hold current conversations, in the order they take precedence.
///
/// Version 2 of `OpenCode` copies version 1 sessions into its own tables and leaves the old rows
/// behind. They matter only until that copy is complete.
fn layouts(connection: &dyn Database) -> Result<Vec<Layout>, ImportDatabaseError> {
    block_on(async {
        if !connection.table_exists("session_v2").await? {
            return Ok(vec![Layout::V1]);
        }
        if !connection.table_exists("session").await? || migration_completed(connection).await? {
            return Ok(vec![Layout::V2]);
        }
        Ok(vec![Layout::V2, Layout::V1])
    })
}

async fn migration_completed(connection: &dyn Database) -> Result<bool, ImportDatabaseError> {
    if !connection.table_exists("kv").await? {
        return Ok(false);
    }
    let row = switchy_database::query::select("kv")
        .project(qualified_column("kv", "value"))
        .filter(Box::new(where_eq_expression(
            qualified_column("kv", "key"),
            DatabaseValue::String("migration.v1-v2".to_owned()),
        )))
        .execute_first(connection)
        .await?;
    let Some(row) = row else {
        return Ok(false);
    };
    let state = serde_json::from_str::<Value>(&required_string(&row, "value")?)?;
    Ok(state.get("phase").and_then(Value::as_str) == Some("completed"))
}

/// List the sessions of a database, the most recently updated first.
fn list_sessions(
    connection: &dyn Database,
    path: &Path,
    include_archived: bool,
) -> Result<Vec<ImportableSessionSummary>, ImportDatabaseError> {
    let mut known = BTreeSet::new();
    let mut sessions = Vec::new();
    for layout in layouts(connection)? {
        for row in block_on(summary_query(layout).execute(connection))? {
            // An archived session still hides the version 1 row it was copied from.
            if known.insert(required_string(&row, "id")?)
                && (include_archived || optional_i64(&row, "time_archived")?.is_none())
            {
                sessions.push(summary_from_row(path, &row)?);
            }
        }
    }
    sessions.sort_by_key(|session| std::cmp::Reverse(session.updated_at_ms));
    Ok(sessions)
}

fn summary_from_row(
    path: &Path,
    row: &Row,
) -> Result<ImportableSessionSummary, ImportDatabaseError> {
    Ok(ImportableSessionSummary {
        source_id: SOURCE_ID.to_string(),
        source_display_name: SOURCE_DISPLAY_NAME.to_string(),
        external_session_id: required_string(row, "id")?,
        locator: path.to_string_lossy().into_owned(),
        title: optional_string(row, "title")?
            .as_deref()
            .and_then(clean_title),
        working_directory: Some(required_string(row, "directory")?),
        created_at_ms: i64_to_u64(required_i64(row, "time_created")?),
        updated_at_ms: i64_to_u64(required_i64(row, "time_updated")?),
        message_count: i64_to_u64(required_i64(row, "message_count")?),
        status: ImportableSessionStatus::Available,
        warnings: Vec::new(),
    })
}

fn load_opencode_session(
    locator: &str,
    external_session_id: &str,
) -> Result<ImportableSession, ImportDatabaseError> {
    let path = PathBuf::from(locator);
    let connection = open_read_only(&path)?;
    for layout in layouts(connection.as_ref())? {
        let Some(row) = block_on(
            summary_query(layout)
                .filter(equals(layout.session_table(), "id", external_session_id))
                .execute_first(connection.as_ref()),
        )?
        else {
            continue;
        };
        let revert = revert(connection.as_ref(), layout, external_session_id)?;
        let (events, warnings) = match layout {
            Layout::V1 => history::convert_v1(
                messages_v1(connection.as_ref(), external_session_id)?,
                revert.as_ref(),
            ),
            Layout::V2 => history::convert_v2(
                &messages_v2(connection.as_ref(), external_session_id)?,
                revert.as_ref(),
            ),
        };
        return Ok(ImportableSession {
            summary: summary_from_row(&path, &row)?,
            events,
            warnings,
        });
    }
    Err(format!("the OpenCode database holds no session {external_session_id}").into())
}

/// Read back to where the user undid a session. `OpenCode` deletes the undone messages only when
/// the session continues.
fn revert(
    connection: &dyn Database,
    layout: Layout,
    session_id: &str,
) -> Result<Option<Revert>, ImportDatabaseError> {
    let table = layout.session_table();
    if !block_on(connection.column_exists(table, "revert"))? {
        return Ok(None);
    }
    let row = block_on(
        switchy_database::query::select(table)
            .columns(&["revert"])
            .filter(equals(table, "id", session_id))
            .execute_first(connection),
    )?;
    let Some(stored) = row
        .map(|row| optional_string(&row, "revert"))
        .transpose()?
        .flatten()
    else {
        return Ok(None);
    };
    let stored = serde_json::from_str::<Value>(&stored)?;
    let field = |name| stored.get(name).and_then(Value::as_str).map(str::to_owned);
    Ok(field("messageID").map(|message_id| Revert {
        message_id,
        part_id: field("partID"),
    }))
}

/// Read version 1 messages with their parts in `OpenCode`'s order: messages by time, parts by id.
fn messages_v1(
    connection: &dyn Database,
    session_id: &str,
) -> Result<Vec<MessageV1>, ImportDatabaseError> {
    let rows = block_on(
        switchy_database::query::select("message")
            .project_as(qualified_column("message", "id"), "message_id")
            .project_as(qualified_column("message", "time_created"), "message_time")
            .project_as(qualified_column("message", "data"), "message_data")
            .project_as(qualified_column("part", "id"), "part_id")
            .project_as(qualified_column("part", "time_created"), "part_time")
            .project_as(qualified_column("part", "data"), "part_data")
            .left_joins(vec![join_columns(
                "part",
                qualified_column("part", "message_id"),
                qualified_column("message", "id"),
                true,
            )])
            .filter(equals("message", "session_id", session_id))
            .sorts(vec![
                ascending("message", "time_created"),
                ascending("message", "id"),
                ascending("part", "id"),
            ])
            .execute(connection),
    )?;
    let mut messages: Vec<MessageV1> = Vec::new();
    for row in &rows {
        let id = required_string(row, "message_id")?;
        let time_ms = i64_to_u64(required_i64(row, "message_time")?);
        if messages.last().is_none_or(|message| message.id != id) {
            messages.push(MessageV1 {
                id,
                time_ms,
                data: serde_json::from_str(&required_string(row, "message_data")?).ok(),
                parts: Vec::new(),
            });
        }
        if let (Some(message), Some(id), Some(data)) = (
            messages.last_mut(),
            optional_string(row, "part_id")?,
            optional_string(row, "part_data")?,
        ) {
            message.parts.push(PartV1 {
                id,
                time_ms: optional_i64(row, "part_time")?
                    .and_then(i64_to_u64)
                    .or(time_ms),
                data: serde_json::from_str(&data).ok(),
            });
        }
    }
    Ok(messages)
}

/// Read version 2 messages in sequence, with the parts builds since late 2026 store apart.
fn messages_v2(
    connection: &dyn Database,
    session_id: &str,
) -> Result<Vec<MessageV2>, ImportDatabaseError> {
    let rows = block_on(
        switchy_database::query::select("session_message")
            .columns(&["id", "type", "time_created", "data"])
            .filter(equals("session_message", "session_id", session_id))
            .sorts(vec![ascending("session_message", "seq")])
            .execute(connection),
    )?;
    let mut parts = BTreeMap::<String, Vec<Option<Value>>>::new();
    if block_on(connection.table_exists("session_part"))? {
        for row in block_on(
            switchy_database::query::select("session_part")
                .columns(&["message_id", "data"])
                .filter(equals("session_part", "session_id", session_id))
                .sorts(vec![
                    ascending("session_part", "message_id"),
                    ascending("session_part", "ordinal"),
                ])
                .execute(connection),
        )? {
            parts
                .entry(required_string(&row, "message_id")?)
                .or_default()
                .push(serde_json::from_str(&required_string(&row, "data")?).ok());
        }
    }
    rows.iter()
        .map(|row| {
            let id = required_string(row, "id")?;
            Ok(MessageV2 {
                parts: parts.remove(&id).unwrap_or_default(),
                id,
                kind: required_string(row, "type")?,
                time_ms: i64_to_u64(required_i64(row, "time_created")?),
                data: serde_json::from_str(&required_string(row, "data")?).ok(),
            })
        })
        .collect()
}

fn equals(
    table: &'static str,
    column: &'static str,
    value: &str,
) -> Box<dyn switchy_database::query::BooleanExpression> {
    Box::new(where_eq_expression(
        qualified_column(table, column),
        DatabaseValue::String(value.to_owned()),
    ))
}

fn ascending(table: &'static str, column: &'static str) -> Sort {
    Sort {
        expression: qualified_column(table, column).into(),
        direction: SortDirection::Asc,
    }
}

fn summary_query(layout: Layout) -> SelectQuery<'static> {
    let (session, message) = (layout.session_table(), layout.message_table());
    switchy_database::query::select(session)
        .project(qualified_column(session, "id"))
        .project(qualified_column(session, "title"))
        .project(qualified_column(session, "directory"))
        .project(qualified_column(session, "time_created"))
        .project(qualified_column(session, "time_updated"))
        .project(qualified_column(session, "time_archived"))
        .project_as(count(qualified_column(message, "id")), "message_count")
        .left_joins(vec![join_columns(
            message,
            qualified_column(message, "session_id"),
            qualified_column(session, "id"),
            true,
        )])
        .group_by(qualified_column(session, "id"))
}

// Database values are decoded strictly: unsupported external representations remain errors.
type ImportDatabaseError = Box<dyn std::error::Error + Send + Sync>;

fn optional_string(row: &Row, column: &str) -> Result<Option<String>, ImportDatabaseError> {
    match row.get(column) {
        Some(DatabaseValue::String(value)) => Ok(Some(value)),
        Some(DatabaseValue::Null) => Ok(None),
        _ => Err(format!("invalid OpenCode column {column}: expected text").into()),
    }
}

fn required_string(row: &Row, column: &str) -> Result<String, ImportDatabaseError> {
    optional_string(row, column)?.ok_or_else(|| format!("null OpenCode column {column}").into())
}

fn optional_i64(row: &Row, column: &str) -> Result<Option<i64>, ImportDatabaseError> {
    match row.get(column) {
        Some(DatabaseValue::Int64(value)) => Ok(Some(value)),
        Some(DatabaseValue::Null) => Ok(None),
        _ => Err(format!("invalid OpenCode column {column}: expected integer").into()),
    }
}

fn required_i64(row: &Row, column: &str) -> Result<i64, ImportDatabaseError> {
    optional_i64(row, column)?.ok_or_else(|| format!("null OpenCode column {column}").into())
}

fn opencode_import_enabled() -> bool {
    bcode_config::load_config().map_or(true, |config| {
        config.session_import.enabled && config.session_import.opencode.enabled
    })
}

fn opencode_database_paths() -> Vec<PathBuf> {
    let config = bcode_config::load_config().unwrap_or_default();
    let opencode = config.session_import.opencode;
    let mut paths = Vec::new();
    if matches!(
        opencode.path_mode,
        SessionImportPathMode::DefaultsOnly | SessionImportPathMode::DefaultsAndCustom
    ) && let Some(home) = std::env::var_os("HOME")
    {
        let share = PathBuf::from(home).join(".local/share/opencode");
        paths.push(share.join("opencode.db"));
        paths.push(share.join("opencode-stable.db"));
    }
    if matches!(
        opencode.path_mode,
        SessionImportPathMode::CustomOnly | SessionImportPathMode::DefaultsAndCustom
    ) {
        paths.extend(opencode.paths);
    }
    dedupe_paths(paths)
}

fn dedupe_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut deduped = Vec::new();
    for path in paths {
        if !deduped.iter().any(|existing| existing == &path) {
            deduped.push(path);
        }
    }
    deduped
}

fn open_read_only(path: &Path) -> Result<Box<dyn Database>, ImportDatabaseError> {
    Ok(Box::new(open_sqlite_rusqlite(
        path,
        &SqliteOpenOptions {
            access: SqliteAccess::ReadOnly,
            allow_uri: true,
            busy_timeout: std::time::Duration::from_secs(5),
            foreign_keys: false,
            connections: std::num::NonZeroUsize::MIN,
        },
    )?))
}

fn clean_title(title: &str) -> Option<String> {
    // Titles are printed in terminals, so they must not carry control sequences.
    let title = title.replace(char::is_control, " ");
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut title = trimmed.chars().take(TITLE_MAX_CHARS).collect::<String>();
    if trimmed.chars().count() > TITLE_MAX_CHARS {
        title.push('…');
    }
    Some(title)
}

fn diagnostic_summary(
    external_session_id: impl Into<String>,
    message: impl Into<String>,
) -> ImportableSessionSummary {
    let external_session_id = external_session_id.into();
    ImportableSessionSummary {
        source_id: SOURCE_ID.to_string(),
        source_display_name: SOURCE_DISPLAY_NAME.to_string(),
        external_session_id: external_session_id.clone(),
        locator: external_session_id,
        title: Some(message.into()),
        working_directory: None,
        created_at_ms: None,
        updated_at_ms: None,
        message_count: None,
        status: ImportableSessionStatus::Diagnostic,
        warnings: Vec::new(),
    }
}

fn unavailable_summary(
    external_session_id: impl Into<String>,
    message: impl Into<String>,
) -> ImportableSessionSummary {
    let mut summary = diagnostic_summary(external_session_id, message);
    summary.status = ImportableSessionStatus::Unavailable;
    summary
}

fn i64_to_u64(value: i64) -> Option<u64> {
    u64::try_from(value).ok()
}

#[cfg(test)]
mod tests;

bcode_plugin_sdk::declared_plugin!(
    OpenCodeSessionImportPlugin,
    manifest = MANIFEST,
    provides = [(
        bcode_session_import::contract::SERVICE_DESCRIPTOR,
        bcode_session_import::bpdl::SERVICE_PACKAGES
    )],
);

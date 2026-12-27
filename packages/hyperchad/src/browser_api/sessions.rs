//! The session list of the browser: bounded catalog pages, and new sessions.
//!
//! The rows are display data. A session is opened, and refused, by its own routes.
use super::{BACKEND_TIMEOUT, error, error_with_message, json_content, parse_body};
use bcode_client::ClientError;
use bcode_session_models::{
    SessionCatalogCursor, SessionCatalogStatus, SessionDiscoveryScope, SessionId, SessionSummary,
};
use bcode_session_view::catalog::{
    SessionListState, catalog_query_from_filter, resolve_session_directory, session_label,
    session_list_state, session_location_label,
};
use hyperchad::{renderer::Content, router::RouteRequest};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Catalog candidates per page; the activity of a page is one glance batch.
const PAGE: usize = 50;
const _: () = assert!(PAGE <= bcode_session_models::MAX_SESSION_GLANCE_BATCH);
const MAX_FILTER_BYTES: usize = 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListRequest {
    /// Words of the title or the directory, and `origin:<app id>`, as in the terminal.
    #[serde(default)]
    filter: String,
    /// `next_cursor` of the page before, unchanged.
    #[serde(default)]
    cursor: Option<SessionCatalogCursor>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateRequest {
    /// As typed; a relative path starts where `bcode web` was started.
    directory: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum RowState {
    Waiting,
    Running,
    /// Its state cannot be read, so it will probably not open.
    Unavailable,
}

#[derive(Serialize)]
struct Row {
    id: SessionId,
    title: String,
    directory: String,
    updated_at_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    state: Option<RowState>,
    /// Where the session is stored, when that is worth saying.
    #[serde(skip_serializing_if = "Option::is_none")]
    location: Option<String>,
}

#[derive(Serialize)]
struct ListResponse {
    schema_version: u16,
    sessions: Vec<Row>,
    /// A page can be empty and still have a next one.
    next_cursor: Option<SessionCatalogCursor>,
    /// Some sessions could not be read and are missing.
    incomplete: bool,
    /// What a new session starts in unless the reader names another directory.
    launch_directory: String,
}

#[derive(Serialize)]
struct CreateResponse {
    schema_version: u16,
    session_id: SessionId,
}

fn row(session: &SessionSummary, state: Option<RowState>) -> Row {
    Row {
        id: session.id,
        title: session_label(session),
        directory: bcode_plugin_sdk::path::display_without_base(&session.working_directory)
            .to_string(),
        updated_at_ms: session.updated_at_ms,
        state,
        location: session_location_label(session),
    }
}

impl crate::HyperChadAppState {
    /// What the sessions of a page do now. The list is useful without it, so a daemon that cannot
    /// tell leaves the marks out.
    async fn session_list_states(
        &self,
        sessions: &[SessionSummary],
    ) -> BTreeMap<SessionId, RowState> {
        // Two state locations can hold the same session, and a glance names each one once.
        let ids: std::collections::BTreeSet<_> =
            sessions.iter().map(|session| session.id).collect();
        if ids.is_empty() {
            return BTreeMap::new();
        }
        let glances = self.client.session_glance(ids.into_iter().collect());
        let Ok(Ok(batch)) = tokio::time::timeout(BACKEND_TIMEOUT, glances).await else {
            return BTreeMap::new();
        };
        batch
            .entries
            .into_iter()
            .filter_map(|entry| {
                let state = match entry.glance {
                    Ok(glance) => match session_list_state(&glance.activity)? {
                        SessionListState::Waiting => RowState::Waiting,
                        SessionListState::Running => RowState::Running,
                    },
                    Err(_) => RowState::Unavailable,
                };
                Some((entry.session_id, state))
            })
            .collect()
    }

    pub(super) async fn browser_sessions(&self, request: RouteRequest) -> Content {
        if !self.authorizes(&request) {
            return error("unauthorized");
        }
        let query: ListRequest = match parse_body(&request) {
            Ok(value) => value,
            Err(code) => return error(code),
        };
        if query.filter.len() > MAX_FILTER_BYTES {
            return error("invalid_request");
        }
        let page = self.client.list_sessions_page_with_scope(
            SessionDiscoveryScope::AllWorkingDirectories,
            catalog_query_from_filter(&query.filter),
            query.cursor,
            PAGE,
        );
        let page = match tokio::time::timeout(BACKEND_TIMEOUT, page).await {
            Ok(Ok(page)) => page,
            Ok(Err(reason)) => {
                return error_with_message(
                    "sessions_unavailable",
                    &crate::client_error_message(&reason),
                );
            }
            Err(_) => return error("sessions_unavailable"),
        };
        let states = self.session_list_states(&page.sessions).await;
        json_content(&ListResponse {
            schema_version: 1,
            sessions: page
                .sessions
                .iter()
                .map(|session| row(session, states.get(&session.id).copied()))
                .collect(),
            next_cursor: page.next_cursor,
            incomplete: page.catalog_status != SessionCatalogStatus::Loaded,
            launch_directory: self.launch_working_directory.to_string_lossy().into_owned(),
        })
    }

    /// Start a session. An answer that is lost can leave an empty session, which the list shows;
    /// nothing runs in it.
    pub(super) async fn browser_create_session(&self, request: RouteRequest) -> Content {
        if !self.authorizes(&request) {
            return error("unauthorized");
        }
        let query: CreateRequest = match parse_body(&request) {
            Ok(value) => value,
            Err(code) => return error(code),
        };
        let directory =
            match resolve_session_directory(&self.launch_working_directory, &query.directory) {
                Ok(directory) => directory,
                Err(message) => return error_with_message("invalid_directory", &message),
            };
        let created = self
            .client
            .create_session_in_working_directory(None, directory);
        match tokio::time::timeout(BACKEND_TIMEOUT, created).await {
            Ok(Ok(session)) => json_content(&CreateResponse {
                schema_version: 1,
                session_id: session.id,
            }),
            Ok(Err(reason @ ClientError::Server { .. })) => {
                error_with_message("session_not_created", &crate::client_error_message(&reason))
            }
            Ok(Err(_)) | Err(_) => error_with_message(
                "creation_outcome_unknown",
                "No answer from the local Bcode service. The list shows whether the session was started.",
            ),
        }
    }
}

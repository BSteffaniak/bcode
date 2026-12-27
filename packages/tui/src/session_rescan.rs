//! A new search for sessions of other agents, and what it found.

use std::collections::BTreeMap;
use std::time::Duration;

use bcode_client::{BcodeClient, ClientError, SessionList};
use bcode_session_models::{SessionCatalogStatus, SessionSummary};

const POLL_INTERVAL: Duration = Duration::from_millis(200);
/// How long a search may take before its result so far is shown.
const SEARCH_LIMIT: Duration = Duration::from_secs(30);

/// Search every import source again and wait until all of them answered or the limit passed.
///
/// # Errors
/// Returns an error when the daemon cannot be reached or refuses the request.
pub async fn rescan(client: &BcodeClient) -> Result<SessionList, ClientError> {
    let mut list = client.refresh_session_catalog(None).await?;
    let deadline = tokio::time::Instant::now() + SEARCH_LIMIT;
    while searching(&list) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(POLL_INTERVAL).await;
        list = client.list_sessions_with_status().await?;
    }
    Ok(list)
}

const fn is_searching(status: &SessionCatalogStatus) -> bool {
    matches!(
        status,
        SessionCatalogStatus::NotStarted | SessionCatalogStatus::Loading
    )
}

fn searching(list: &SessionList) -> bool {
    is_searching(&list.catalog_status)
        || list
            .catalog_sources
            .iter()
            .any(|source| is_searching(&source.status))
}

/// The sessions of other agents that are not imported yet.
pub fn importable(list: &SessionList) -> impl Iterator<Item = &SessionSummary> {
    list.sessions.iter().filter(|session| {
        session
            .import
            .as_ref()
            .is_some_and(|import| import.imported_at_ms == 0)
    })
}

/// What the search found, with the reason for each source that could not be searched.
#[must_use]
pub fn summary(list: &SessionList) -> String {
    let mut counts = BTreeMap::<&str, usize>::new();
    for session in importable(list) {
        if let Some(import) = &session.import {
            *counts.entry(&import.source_display_name).or_default() += 1;
        }
    }
    let total: usize = counts.values().sum();
    let mut lines = vec![match total {
        0 => "No sessions to import were found for this directory.".to_owned(),
        _ => format!(
            "{total} {} can be imported ({}).",
            if total == 1 { "session" } else { "sessions" },
            counts
                .iter()
                .map(|(source, count)| format!("{source}: {count}"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }];
    for source in &list.catalog_sources {
        let reason = match &source.status {
            SessionCatalogStatus::Failed(reason) => format!("could not be searched: {reason}"),
            SessionCatalogStatus::Degraded(reason) => format!("was searched in part: {reason}"),
            SessionCatalogStatus::NotStarted | SessionCatalogStatus::Loading => {
                "has not answered yet.".to_owned()
            }
            SessionCatalogStatus::Loaded => continue,
        };
        lines.push(bcode_settings::redact_credentials(&format!(
            "{} {reason}",
            source.display_name
        )));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_session_models::SessionCatalogSourceStatus;

    fn list(statuses: &[(&str, SessionCatalogStatus)]) -> SessionList {
        SessionList {
            sessions: Vec::new(),
            catalog_status: SessionCatalogStatus::Loaded,
            catalog_sources: statuses
                .iter()
                .map(|(name, status)| SessionCatalogSourceStatus {
                    source_id: (*name).to_owned(),
                    display_name: (*name).to_owned(),
                    status: status.clone(),
                    updated_at_ms: 0,
                })
                .collect(),
            catalog_revision: 1,
        }
    }

    #[test]
    fn a_source_that_failed_is_named_with_its_reason_and_without_its_credential() {
        let list = list(&[
            ("Codex", SessionCatalogStatus::Loaded),
            (
                "OpenCode",
                SessionCatalogStatus::Failed("denied for token=abc123".to_owned()),
            ),
        ]);
        assert!(!searching(&list));
        assert_eq!(
            summary(&list),
            "No sessions to import were found for this directory.\n\
             OpenCode could not be searched: denied for [hidden]"
        );
    }

    #[test]
    fn a_source_that_still_loads_keeps_the_search_running() {
        assert!(searching(&list(&[(
            "Codex",
            SessionCatalogStatus::Loading
        )])));
    }
}

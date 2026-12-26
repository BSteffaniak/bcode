//! `bcode page`: agent-authored HTML pages of a session.
//!
//! `bcode page export <page-id> --session <id>` writes the newest rendering of a page found in
//! the session's recent history (a page tool artifact or a promoted `page` fence) as one
//! self-contained `.html` file: assets inlined, policy enforced by a Content Security Policy.
//! History is read through the daemon's bounded history API, newest first.

use std::path::PathBuf;

use bcode_page_models::{PAGE_ARTIFACT_SCHEMA, PageId, PagePolicy, PageRef};
use bcode_session_models::{
    SessionEvent, SessionEventKind, SessionHistoryDirection, SessionHistoryQuery, SessionId,
};
use clap::Subcommand;

use crate::CliError;

/// Most history pages `page export` reads.
pub const MAX_HISTORY_PAGES: usize = 20;
/// Events per history page.
pub const HISTORY_PAGE_EVENTS: usize = 200;

#[derive(Debug, Subcommand)]
pub enum PageCommand {
    /// Write a page as a self-contained `.html` file.
    ///
    /// Only the newest 4,000 session events are searched.
    Export {
        /// Page id (from a page tool result or a `page id=...` fence).
        page_id: String,
        /// Session that owns the page.
        #[arg(long)]
        session: SessionId,
        /// Output file, overwritten if it exists; defaults to `<page-id>.html` in the current
        /// directory.
        #[arg(long, short)]
        output: Option<PathBuf>,
    },
}

/// The newest rendering of `page_id` in `events` (newest last).
#[must_use]
pub fn find_page(events: &[SessionEvent], page_id: &PageId) -> Option<PageRef> {
    events.iter().rev().find_map(|event| match &event.kind {
        SessionEventKind::ToolInvocationResultRecorded { record } => match &record.result {
            Some(bcode_session_models::ToolInvocationResult::Artifact { artifact })
                if artifact.schema == PAGE_ARTIFACT_SCHEMA =>
            {
                serde_json::from_value::<PageRef>(artifact.metadata.clone())
                    .ok()
                    .filter(|page| page.page_id == *page_id)
            }
            _ => None,
        },
        // A fence's version with its fetched resources replaces the fence as written.
        SessionEventKind::PageResourcesResolved {
            page_id: id,
            page: Some(page),
            ..
        } if id == page_id.as_str() => Some((**page).clone()),
        SessionEventKind::AssistantMessage { text }
        | SessionEventKind::AssistantResponseSegment { text, .. }
        | SessionEventKind::PositionedAssistantResponseSegment { text, .. } => {
            bcode_page::fence::page_fences(text)
                .iter()
                .rev()
                .find(|fence| fence.page_id == *page_id)
                .map(|fence| bcode_page::fence_page_ref(fence, &PagePolicy::default()))
        }
        _ => None,
    })
}

pub async fn handle_page_command(command: PageCommand) -> Result<(), CliError> {
    match command {
        PageCommand::Export {
            page_id,
            session,
            output,
        } => {
            let page_id = PageId::new(page_id)
                .map_err(|error| CliError::InvalidArguments(error.to_string()))?;
            let client = crate::session_read_client(session).await?;
            let mut cursor = None;
            let mut found = None;
            for _ in 0..MAX_HISTORY_PAGES {
                let page = client
                    .session_history_page(
                        session,
                        SessionHistoryQuery {
                            cursor,
                            limit: HISTORY_PAGE_EVENTS,
                            direction: SessionHistoryDirection::Backward,
                        },
                    )
                    .await?;
                let mut events = page.events;
                events.sort_by_key(|event| event.sequence);
                found = find_page(&events, &page_id);
                if found.is_some() || !page.has_more || page.next_cursor.is_none() {
                    break;
                }
                cursor = page.next_cursor;
            }
            let page = found.ok_or_else(|| {
                CliError::InvalidArguments(format!(
                    "page `{page_id}` was not found in the session's recent history"
                ))
            })?;
            let page = if page.libraries.is_empty() {
                page
            } else {
                // The export carries the page's libraries inline, read through the daemon.
                let reader = bcode_page_engine::libraries::ClientLibraryReader::new(
                    client.clone(),
                    tokio::runtime::Handle::current(),
                );
                tokio::task::spawn_blocking(move || {
                    let libraries = bcode_page_engine::libraries::PageLibraries::new(
                        bcode_page_engine::live::MAX_LIBRARY_BYTES,
                    );
                    libraries.set_reader(Some(std::sync::Arc::new(reader)));
                    let loaded = libraries.load(Some(session), &page)?;
                    let bytes = loaded
                        .into_iter()
                        .map(|(path, (content_type, bytes))| (path, (content_type, bytes.to_vec())))
                        .collect();
                    Ok::<_, String>(bcode_page::inline_libraries(&page, &bytes))
                })
                .await
                .map_err(|error| CliError::InvalidArguments(error.to_string()))?
                .map_err(|error| {
                    CliError::InvalidArguments(format!(
                        "cannot load the libraries of page `{page_id}`: {error}"
                    ))
                })?
            };
            let html = page.html.as_deref().ok_or_else(|| {
                CliError::InvalidArguments(format!(
                    "page `{page_id}` is too large to carry inline; open it with page_open"
                ))
            })?;
            let export =
                bcode_page::export_html(html, &std::collections::BTreeMap::new(), &page.policy);
            let output = output.unwrap_or_else(|| PathBuf::from(format!("{page_id}.html")));
            std::fs::write(&output, export)?;
            println!("{}", output.display());
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(sequence: u64, kind: SessionEventKind) -> SessionEvent {
        SessionEvent {
            schema_version: 1,
            sequence,
            timestamp_ms: 0,
            session_id: SessionId::new(),
            provenance: None,
            kind,
        }
    }

    #[test]
    fn the_newest_rendering_of_a_page_wins() {
        let events = vec![
            event(
                1,
                SessionEventKind::AssistantMessage {
                    text: "```page id=report\n<p>old</p>\n```\n".to_owned(),
                },
            ),
            event(
                2,
                SessionEventKind::AssistantMessage {
                    text: "```page id=report\n<p>new</p>\n```\n".to_owned(),
                },
            ),
        ];
        let page = find_page(&events, &PageId::new("report").unwrap()).unwrap();
        assert!(page.html.unwrap().contains("new"));
        assert!(find_page(&events, &PageId::new("other").unwrap()).is_none());
    }

    #[test]
    fn a_fence_exports_its_version_with_fetched_resources() {
        let fence = "```page id=chart\n<script src=\"https://cdn.example/c.js\"></script>\n```\n";
        let mut fetched = bcode_page::fence_page_ref(
            &bcode_page::fence::page_fences(fence)[0],
            &PagePolicy::default(),
        );
        fetched.html =
            Some("<script src=\"data:text/javascript;base64,Yw==\"></script>".to_owned());
        let events = vec![
            event(
                1,
                SessionEventKind::AssistantMessage {
                    text: fence.to_owned(),
                },
            ),
            event(
                2,
                SessionEventKind::PageResourcesResolved {
                    page_id: "chart".to_owned(),
                    source_digest: fetched.html_digest.clone(),
                    message_sequence: 1,
                    page: Some(Box::new(fetched.clone())),
                    pending: Vec::new(),
                    not_fetched: Vec::new(),
                },
            ),
        ];
        assert_eq!(
            find_page(&events, &PageId::new("chart").unwrap()),
            Some(fetched)
        );
    }
}

//! Agent-authored pages as the review's guide (see `docs/agent-authored-guides.md`).
//!
//! * **Attaching.** Pages the review assistant's session writes (finished `page_create` /
//!   `page_update` calls, handed over by the assistant panel) are attached to the review's pages
//!   guide on the host's blocking tasks; the guide is then read again and shown.
//! * **Completing.** When the session's turn ends, the pages guide version it was writing is
//!   completed.

use super::ReviewSurface;
use super::guide::Prefer;
use crate::context::UiContext;
use crate::loader::Message;
use bcode_code_review::assistant::guide_pages::{AttachOutcome, AttachPage};
use bcode_code_review::assistant::{ReviewRef, ReviewTools};
use bcode_page_models::PageRef;
use bmux_tui_components::status_bar::StatusSeverity;
use std::sync::Arc;

/// What attaching pages did, for [`Message::PagesAttached`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PagesAttached {
    /// The pages guide pages were attached to, when any were.
    pub guide_id: Option<String>,
    /// Pages attached.
    pub attached: usize,
    /// Why pages could not be attached.
    pub errors: Vec<String>,
}

impl ReviewSurface {
    /// Attach pages the assistant's session wrote to the review's pages guide.
    pub fn attach_pages(&mut self, pages: Vec<(String, Arc<PageRef>)>, host: &UiContext) {
        if pages.is_empty() || self.review.is_none() {
            return;
        }
        let repo = self.note_scope().repo_path;
        let services = self.services.clone();
        let inbox = self.inbox.clone();
        host.spawn(Box::pin(async move {
            let data = services.data();
            let store = services.store().clone();
            let result = services
                .blocking(move || {
                    let mut done = PagesAttached {
                        guide_id: None,
                        attached: 0,
                        errors: Vec::new(),
                    };
                    let mut tools = ReviewTools::new(&data, &store);
                    for (session, page) in pages {
                        let outcome = tools
                            .open(&repo, &ReviewRef::Session(session.clone()))
                            .and_then(|review| {
                                tools.attach_page(
                                    &review,
                                    &AttachPage {
                                        session_id: session,
                                        page: (*page).clone(),
                                        model: None,
                                        effort: None,
                                    },
                                )
                            });
                        match outcome {
                            Ok(AttachOutcome::Attached { guide_id, .. }) => {
                                done.guide_id = Some(guide_id);
                                done.attached += 1;
                            }
                            Ok(AttachOutcome::AlreadyAttached { guide_id }) => {
                                done.guide_id.get_or_insert(guide_id);
                            }
                            Err(error) => done.errors.push(error.to_string()),
                        }
                    }
                    Ok(done)
                })
                .await
                .unwrap_or_else(|error| PagesAttached {
                    guide_id: None,
                    attached: 0,
                    errors: vec![error.message],
                });
            inbox.push(Message::PagesAttached(result));
        }));
    }

    /// Pages were attached: show the pages guide.
    pub(super) fn pages_attached(&mut self, done: PagesAttached) {
        if let Some(error) = done.errors.first() {
            self.set_status(
                format!("could not attach a page to the guide: {error}"),
                StatusSeverity::Warning,
            );
        }
        let Some(guide_id) = done.guide_id else {
            return;
        };
        if done.attached > 0 {
            self.guide.prefer = Some(Prefer::Guide(guide_id));
            self.guide.view = None;
            self.reload_guide();
        }
    }

    /// The assistant's turn in `session` ended: complete the pages guide version it wrote.
    pub(super) fn complete_pages(&mut self, session: &str, host: &UiContext) {
        if self.review.is_none() {
            return;
        }
        let repo = self.note_scope().repo_path;
        let services = self.services.clone();
        let inbox = self.inbox.clone();
        let session = session.to_owned();
        host.spawn(Box::pin(async move {
            let data = services.data();
            let store = services.store().clone();
            let completed = services
                .blocking(move || {
                    let mut tools = ReviewTools::new(&data, &store);
                    let review = tools
                        .open(&repo, &ReviewRef::Session(session.clone()))
                        .map_err(|error| failure(&error.to_string()))?;
                    tools
                        .complete_pages(&review, &session)
                        .map_err(|error| failure(&error.to_string()))
                })
                .await
                .ok()
                .flatten();
            if completed.is_some() {
                inbox.push(Message::PagesCompleted);
            }
        }));
    }
}

fn failure(message: &str) -> bcode_code_review::provider::ProviderCallError {
    bcode_code_review::provider::ProviderCallError::new(
        bcode_code_review_models::REVIEW_SOURCE_ERROR_FAILED,
        message,
    )
}

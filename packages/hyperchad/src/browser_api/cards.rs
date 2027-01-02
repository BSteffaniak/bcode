//! What plugins show of tools, for a browser that has no plugin code.
//!
//! The browser sends the payload of a transcript item, and the host's plugin frontends answer
//! with rows, sections and perhaps a page ([`BrowserCards`]). All of the request is untrusted: it
//! names a schema and never a file, and only the plugins that this process loaded see it.
//! Answers carry text and styles, which the browser paints, and pages, which it shows in
//! sandboxed frames alone.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use bcode_plugin_models::tui_card::contract::{CardAnswer, CardRequest};
use bcode_session_models::SessionId;
use hyperchad::renderer::Content;
use hyperchad::router::RouteRequest;
use serde::{Deserialize, Serialize};

use super::{BACKEND_TIMEOUT, error, json_content_within, parse_body_within};

/// Largest card request. A page that was written inline is part of one.
pub const MAX_CARD_REQUEST_BYTES: usize = 1024 * 1024;
/// Largest answer: the rows of a card and its page.
const MAX_CARD_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// Most cards that render or wait for it. More requests wait for their turn.
const MAX_CARDS: usize = 8;
/// Longest identity or schema.
const MAX_NAME_BYTES: usize = 1024;

/// The answer to one card request.
pub type CardFuture = Pin<Box<dyn Future<Output = Result<CardAnswer, &'static str>> + Send>>;

/// Renders cards with the plugin frontends of the host. It gets what tells one reader's cards
/// from those of others, and the request.
#[derive(Clone)]
pub struct BrowserCards {
    show: Arc<dyn Fn(String, CardRequest) -> CardFuture + Send + Sync>,
    turns: Arc<tokio::sync::Semaphore>,
}

impl BrowserCards {
    /// Cards that `show` renders. It may be given up at any time.
    #[must_use]
    pub fn new(show: impl Fn(String, CardRequest) -> CardFuture + Send + Sync + 'static) -> Self {
        Self {
            show: Arc::new(show),
            turns: Arc::new(tokio::sync::Semaphore::new(MAX_CARDS)),
        }
    }
}

impl std::fmt::Debug for BrowserCards {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserCards").finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CardBody {
    session_id: SessionId,
    request: CardRequest,
}

#[derive(Serialize)]
struct CardResponse {
    schema_version: u16,
    answer: CardAnswer,
}

/// Whether the names of a request are of a length that one may keep.
fn names_fit(request: &CardRequest) -> bool {
    [
        Some(&request.card),
        Some(&request.invocation_id),
        Some(&request.schema),
        request.producer_plugin_id.as_ref(),
    ]
    .into_iter()
    .flatten()
    .all(|name| !name.is_empty() && name.len() <= MAX_NAME_BYTES)
}

impl crate::HyperChadAppState {
    /// Answer a card request with what the plugin that owns the payload shows of it.
    pub(super) async fn browser_card(&self, request: RouteRequest) -> Content {
        if !self.authorizes(&request) {
            return error("unauthorized");
        }
        let body: CardBody = match parse_body_within(&request, MAX_CARD_REQUEST_BYTES) {
            Ok(body) => body,
            Err(code) => return error(code),
        };
        if !names_fit(&body.request) {
            return error("invalid_request");
        }
        let answer = match &self.browser_cards {
            None => CardAnswer {
                supported: false,
                card: None,
            },
            Some(cards) => {
                let rendered = tokio::time::timeout(BACKEND_TIMEOUT, async {
                    // Never closed.
                    let _turn = cards.turns.acquire().await;
                    (cards.show)(body.session_id.to_string(), body.request).await
                })
                .await;
                match rendered {
                    Ok(Ok(answer)) => answer,
                    Ok(Err(_)) => return error("invalid_request"),
                    Err(_) => return error("card_unavailable"),
                }
            }
        };
        json_content_within(
            &CardResponse {
                schema_version: 1,
                answer,
            },
            MAX_CARD_RESPONSE_BYTES,
        )
    }
}

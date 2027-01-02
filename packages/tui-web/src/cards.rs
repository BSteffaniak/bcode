//! Plugin cards of the browser transcript.
//!
//! The browser has no plugin code. For each resident item that a plugin owns ([`item_visual`]) it
//! asks the web process for a card: what the plugin's own frontend shows of the payload, as rows,
//! source correspondence, sections and perhaps a page. JavaScript carries the requests and the
//! answers and reads neither.
//!
//! * **When.** An item wants a card for one key of its routing inputs ([`crate::visuals`]). A new
//!   key makes it want another. At most one request of an item is under way,
//!   [`MAX_REQUESTS_PER_PLUGIN`] of a producer and [`MAX_REQUESTS`] in all, the newest items
//!   first.
//! * **Meanwhile.** An item keeps its last card until there is a newer one, and the host's own
//!   presentation before the first. An answer to a payload that was replaced meanwhile is shown
//!   if it has the right width, so that fast output is seen to move.
//! * **Failures.** A request that fails is made again after a pause, at most [`MAX_ATTEMPTS`]
//!   times. A schema that no frontend has an adapter for is not asked about again until the
//!   policy changes.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use bcode_plugin_models::tui_card::{self, contract};
use bcode_plugin_models::tui_visual::TuiVisualPresentation;
use bcode_session_view_models::{StreamingLiveMode, TranscriptViewItem, TranscriptViewItemId};
use bcode_tui_components::plugin_visual::canonical::CanonicalPluginVisual;
use bcode_tui_components::plugin_visual::output::{PortableVisualOutput, VisualRows};
use bcode_tui_transcript::engine::TranscriptEngine;
use bcode_tui_transcript::layout::context::AcceptedPluginVisual;
use bcode_tui_transcript::layout::producers::visual::{VisualRenderMode, VisualSection};
use bcode_tui_transcript::units::UnitKey;
use bcode_tui_transcript::units::structure::ResolvedUnitPresentation;
use bmux_tui::prelude::{Line, Span};
use bmux_tui::style::Style;
use serde::{Deserialize, Serialize};

use crate::visuals::{body_width, item_visual};

/// Most requests under way.
pub const MAX_REQUESTS: usize = 4;
/// Most requests under way for payloads of one plugin, so that a slow one leaves room for others.
pub const MAX_REQUESTS_PER_PLUGIN: usize = 2;
/// Most times that one payload is asked about.
const MAX_ATTEMPTS: u32 = 3;
/// Pause after a failed request, in milliseconds, for each attempt.
const RETRY_MS: u64 = 1000;
/// After this long a request without an answer counts as failed, in milliseconds.
const LEASE_MS: u64 = 30_000;
/// Largest request the web process takes (`MAX_CARD_REQUEST_BYTES` there).
pub const MAX_CARD_REQUEST_BYTES: usize = 1024 * 1024;
/// Most named sections of a card.
const MAX_SECTIONS: usize = 32;

/// Who owns a payload, and its schema.
type Schema = (Option<String>, String, u32);

/// The cards that items want, and the requests for them.
#[derive(Default)]
pub struct Cards {
    wants: BTreeMap<TranscriptViewItemId, Want>,
    requests: BTreeMap<u64, Request>,
    last_claim: u64,
    /// Schemas that no frontend has an adapter for.
    unsupported: BTreeSet<Schema>,
}

struct Want {
    key: u64,
    width: u16,
    /// Requests for this key so far.
    attempts: u32,
    /// No request before this time.
    retry_at: u64,
    /// Nothing more to ask for this key.
    settled: bool,
}

struct Request {
    item: TranscriptViewItemId,
    key: u64,
    width: u16,
    schema: Schema,
    fallback_title: String,
    expires: u64,
}

/// What became of an item's card.
pub enum Settled {
    /// A card to show.
    Shown(TranscriptViewItemId, Box<AcceptedPluginVisual>),
    /// No plugin shows the item.
    Declined(TranscriptViewItemId),
    /// Nothing that matters now.
    Unchanged,
}

#[derive(Serialize)]
struct Body<'a> {
    session_id: bcode_session_models::SessionId,
    request: &'a contract::CardRequest,
}

/// The web process's answer: a `card-answer`, or an error code.
#[derive(Deserialize)]
struct Response {
    schema_version: u16,
    #[serde(default)]
    answer: Option<contract::CardAnswer>,
    #[serde(default)]
    error: Option<String>,
}

fn schema_of(visual: &CanonicalPluginVisual) -> Schema {
    (
        visual.producer_plugin_id.clone(),
        visual.schema.clone(),
        visual.schema_version,
    )
}

impl Cards {
    /// Ask about everything anew: another policy is in effect.
    pub fn reset(&mut self) {
        self.wants.clear();
        self.unsupported.clear();
    }

    /// `item` wants a card of `visual` for `key`, `width` columns wide. Returns whether a plugin
    /// may show it.
    pub fn want(
        &mut self,
        item: &TranscriptViewItemId,
        visual: &CanonicalPluginVisual,
        key: u64,
        width: u16,
    ) -> bool {
        if width == 0 || self.unsupported.contains(&schema_of(visual)) {
            self.wants.remove(item);
            return false;
        }
        let before = self.wants.get(item);
        if before.is_some_and(|want| want.key == key) {
            return true;
        }
        let retry_at = before.map_or(0, |want| want.retry_at);
        self.wants.insert(
            item.clone(),
            Want {
                key,
                width,
                attempts: 0,
                retry_at,
                settled: false,
            },
        );
        true
    }

    /// `item` wants no card.
    pub fn forget(&mut self, item: &TranscriptViewItemId) {
        self.wants.remove(item);
    }

    /// Forget the items that `keep` does not accept.
    pub fn retain(&mut self, keep: impl Fn(&TranscriptViewItemId) -> bool) {
        self.wants.retain(|item, _| keep(item));
    }

    /// The next request, as its claim and body, at `now` in monotonic milliseconds.
    pub fn next(
        &mut self,
        session_id: bcode_session_models::SessionId,
        engine: &TranscriptEngine,
        previews: StreamingLiveMode,
        now: u64,
    ) -> Option<(u64, String)> {
        self.requests.retain(|_, request| now < request.expires);
        if self.requests.len() >= MAX_REQUESTS {
            return None;
        }
        let items = &engine.session_view().snapshot().transcript.items;
        for item in items.iter().rev() {
            let Some(want) = self.wants.get_mut(&item.id) else {
                continue;
            };
            if want.settled
                || want.attempts >= MAX_ATTEMPTS
                || now < want.retry_at
                || self
                    .requests
                    .values()
                    .any(|request| request.item == item.id)
            {
                continue;
            }
            let Some(source) = item_visual(item, previews) else {
                continue;
            };
            let schema = schema_of(&source.visual);
            let same_plugin = self
                .requests
                .values()
                .filter(|request| request.schema.0 == schema.0)
                .count();
            if same_plugin >= MAX_REQUESTS_PER_PLUGIN {
                continue;
            }
            want.attempts += 1;
            let request = card_request(engine, item, source.visual, previews);
            let body = serde_json::to_string(&Body {
                session_id,
                request: &request,
            });
            let Some(body) = body
                .ok()
                .filter(|body| body.len() <= MAX_CARD_REQUEST_BYTES)
            else {
                want.settled = true;
                continue;
            };
            self.last_claim += 1;
            self.requests.insert(
                self.last_claim,
                Request {
                    item: item.id.clone(),
                    key: want.key,
                    width: want.width,
                    schema,
                    fallback_title: source.fallback_title,
                    expires: now.saturating_add(LEASE_MS),
                },
            );
            return Some((self.last_claim, body));
        }
        None
    }

    /// The request `claim` brought no answer. Returns after how many milliseconds to look for the
    /// next request, if this one is to be made again.
    pub fn fail(&mut self, claim: u64, now: u64) -> Option<u64> {
        let request = self.requests.remove(&claim)?;
        self.failed(&request, now)
    }

    fn failed(&mut self, request: &Request, now: u64) -> Option<u64> {
        let want = self.wants.get_mut(&request.item)?;
        let pause = RETRY_MS * u64::from(want.attempts.max(1));
        want.retry_at = now.saturating_add(pause);
        (want.attempts < MAX_ATTEMPTS).then_some(pause)
    }

    /// Take the answer to `claim`.
    ///
    /// # Errors
    /// Fails for a claim that is not under way and for an answer that is none. The request then
    /// counts as failed.
    pub fn accept(&mut self, claim: u64, answer: &str, now: u64) -> Result<Settled, &'static str> {
        let request = self.requests.remove(&claim).ok_or("stale card claim")?;
        let response = serde_json::from_str::<Response>(answer)
            .ok()
            .filter(|response| response.schema_version == 1);
        let answer = match response {
            Some(Response {
                answer: Some(answer),
                ..
            }) => answer,
            // Out of bounds, which it would be again.
            Some(Response {
                error: Some(error), ..
            }) if matches!(
                error.as_str(),
                "request_too_large" | "invalid_request" | "response_too_large"
            ) =>
            {
                contract::CardAnswer {
                    supported: true,
                    card: None,
                }
            }
            _ => {
                let _ = self.failed(&request, now);
                return Err("card unavailable");
            }
        };
        let Some(want) = self.wants.get_mut(&request.item) else {
            return Ok(Settled::Unchanged);
        };
        let current = want.key == request.key;
        want.settled |= current;
        if !answer.supported {
            self.unsupported.insert(request.schema);
            self.wants.remove(&request.item);
            return Ok(Settled::Declined(request.item));
        }
        if !current && want.width != request.width {
            return Ok(Settled::Unchanged);
        }
        Ok(
            match answer
                .card
                .and_then(|card| accepted_card(card, &request.fallback_title))
            {
                Some(card) => Settled::Shown(request.item, Box::new(card)),
                None if current => Settled::Declined(request.item),
                None => Settled::Unchanged,
            },
        )
    }
}

fn card_request(
    engine: &TranscriptEngine,
    item: &TranscriptViewItem,
    visual: CanonicalPluginVisual,
    previews: StreamingLiveMode,
) -> contract::CardRequest {
    let presentation = match engine
        .structure()
        .unit_presentation(&UnitKey::Item(item.id.clone()))
    {
        ResolvedUnitPresentation::Item(item) => {
            serde_json::to_value(TuiVisualPresentation::from_resolved(&item.presentation)).ok()
        }
        _ => None,
    };
    let draft = match &item.kind {
        bcode_session_view_models::TranscriptViewItemKind::ToolRequestDraft { .. } => true,
        bcode_session_view_models::TranscriptViewItemKind::ToolInvocation { tool } => {
            tool.request_draft.is_some() && tool.presentation.is_none() && tool.result.is_none()
        }
        _ => false,
    };
    contract::CardRequest {
        card: item.id.get().to_owned(),
        invocation_id: visual
            .invocation_id
            .unwrap_or_else(|| item.id.get().to_owned()),
        schema: visual.schema,
        schema_version: visual.schema_version,
        producer_plugin_id: visual.producer_plugin_id,
        payload: visual.payload,
        width: body_width(engine, item),
        presentation,
        streaming_live: (draft && item.streaming).then_some(match previews {
            StreamingLiveMode::Render => contract::StreamingLive::Render,
            StreamingLiveMode::Source => contract::StreamingLive::Source,
            StreamingLiveMode::Hidden => contract::StreamingLive::Hidden,
        }),
    }
}

/// `card` as the transcript shows it, or `None` if it does not hold together. The browser trusts
/// no frontend to have checked it. The revision is set by the caller.
fn accepted_card(card: contract::Card, fallback_title: &str) -> Option<AcceptedPluginVisual> {
    let contract::Card {
        plugin_id,
        adapter_id,
        visual,
    } = card;
    let styles: Vec<Style> = serde_json::from_value(visual.styles).ok()?;
    let mut rows = from_rows(visual.rows, &styles)?;
    let mut anchors = tui_card::from_anchors(visual.anchors)?;
    let mut selection = tui_card::from_selection(visual.selection)?;
    tui_card::bound_rows(&mut rows, &mut anchors, &mut selection)?;
    let sections = visual
        .sections
        .into_iter()
        .take(MAX_SECTIONS)
        .map(|section| {
            let mut rows = from_rows(section.rows, &styles)?;
            rows.truncate(tui_card::MAX_VISUAL_ROWS);
            Some(VisualSection {
                name: section.name,
                label: section.label,
                rows: Arc::from(rows),
            })
        })
        .collect::<Option<Vec<_>>>()?;
    let page = visual
        .page
        .and_then(|page| {
            serde_json::from_value::<bcode_session_view_models::pages::PageRef>(page).ok()
        })
        .filter(|page| {
            page.html
                .as_ref()
                .is_none_or(|html| html.len() <= bcode_page::MAX_INLINE_RENDER_BYTES)
        });
    let output = PortableVisualOutput {
        rows: VisualRows {
            rows,
            anchors,
            selection: selection.into_iter().collect(),
        },
        ..PortableVisualOutput::default()
    }
    .with_source_copy_actions();
    Some(AcceptedPluginVisual {
        mode: match visual.mode {
            contract::VisualMode::Inline => VisualRenderMode::Inline,
            contract::VisualMode::TranscriptBlock => VisualRenderMode::TranscriptBlock,
            contract::VisualMode::FullBlock => VisualRenderMode::FullBlock,
        },
        title: visual.title,
        timeout_ms: visual.timeout_ms,
        target: visual.target,
        summary: visual.summary,
        sections: Arc::from(sections),
        page: page.map(Arc::new),
        ..crate::visuals::accepted_visual(&plugin_id, &adapter_id, output, fallback_title)
    })
}

fn from_rows(rows: Vec<Vec<contract::VisualSpan>>, styles: &[Style]) -> Option<Vec<Line>> {
    rows.into_iter()
        .map(|row| {
            let spans = row
                .into_iter()
                .map(|span| {
                    let style = styles.get(usize::try_from(span.style).ok()?)?;
                    Some(Span::styled(span.text, *style))
                })
                .collect::<Option<Vec<_>>>()?;
            Some(Line::from_spans(spans))
        })
        .collect()
}

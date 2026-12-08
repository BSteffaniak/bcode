//! Pages of the browser transcript: DOM frames over the canvas.
//!
//! The browser has no terminal page engine. A page block (an inline `page` fence or a page a
//! plugin visual embeds) instead reserves rows in the transcript, and the host places a
//! sandboxed `<iframe>` over exactly those rows, so the page renders with the browser's full
//! fidelity in its place in the conversation.
//!
//! * **Geometry.** [`PageFrames::overlays`] lists the page slots of the last prepared frame
//!   that intersect the transcript viewport, in canvas cells, clipped to the viewport (with the
//!   rows clipped above), from the same frame geometry that was painted.
//! * **Height.** A block reserves the placeholder rows until its frame reports its document
//!   height ([`PageFrames::accept_rows`]); the height is accepted for the slot's exact source
//!   (page content and width), bounded by [`MAX_PAGE_ROWS`], and the unit is re-measured and
//!   re-anchored like any other visual. The block paints nothing under the frame.
//! * **Document.** [`frame_document`] is the page's self-contained HTML with a Content
//!   Security Policy matching its policy, plus a small reporter script (admitted by its hash)
//!   that tells the host its height, and, when the page may run scripts, the `bcode` bridge
//!   (`bcode.send`) posting to the host. The frame is sandboxed without same-origin access.

use std::collections::BTreeMap;
use std::sync::Arc;

use bcode_session_view_models::pages::PageRef;
use bcode_tui_transcript::engine::TranscriptEngine;
use bcode_tui_transcript::frame::FrameSnapshot;
use bcode_tui_transcript::layout::producers::markdown::{
    AcceptedMarkdownVisual, MarkdownVisual, MarkdownVisualState, VisualSlotRequest,
};
use bcode_tui_transcript::layout::producers::page::PageRendering;
use bmux_tui::geometry::Rect;

/// Most rows a page frame may reserve.
pub const MAX_PAGE_ROWS: u32 = 400;
/// Most pages remembered for their frames.
const MAX_PAGES: usize = 32;

/// Reports the document height to the host (admitted by its hash).
pub const REPORTER: &str = "(function(){var last=-1;function post(){var h=Math.ceil(\
document.documentElement.getBoundingClientRect().height);if(h!==last){last=h;\
parent.postMessage({bcodePage:'height',height:h},'*');}}\
if(typeof ResizeObserver==='function'){new ResizeObserver(post).observe(document.documentElement);}\
addEventListener('load',post);post();})();";

/// The `bcode` bridge of a page frame: `bcode.send(value)` posts to the host when the user's
/// input caused it (admitted by its hash, only for pages that may run scripts).
pub const BRIDGE: &str = "window.bcode={send:function(value){\
if(navigator.userActivation&&!navigator.userActivation.isActive){\
console.warn('bcode.send needs the user\\'s input');return;}\
parent.postMessage({bcodePage:'send',payload:JSON.stringify(value===undefined?null:value)},'*');}};";

/// One page frame to place over the canvas.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PageOverlay {
    /// Stable identity of the block (its contribution id).
    pub key: String,
    /// Identity of the rendering the frame shows (page content and width).
    pub source: String,
    /// Canvas column of the frame's left edge.
    pub x: u16,
    /// Canvas row of the frame's visible top.
    pub y: u16,
    /// Visible width in cells.
    pub width: u16,
    /// Visible height in cells.
    pub height: u16,
    /// Rows of the frame clipped above the viewport.
    pub clipped_top: u32,
    /// Rows the block reserves.
    pub rows: u32,
    /// Page title.
    pub title: String,
}

/// Accepted frame heights and the pages they show.
#[derive(Debug, Default)]
pub struct PageFrames {
    accepted: MarkdownVisualState,
    revision: u64,
    pages: BTreeMap<String, (String, Arc<PageRef>)>,
}

impl PageFrames {
    /// Accepted heights, for the render configuration.
    #[must_use]
    pub const fn accepted(&self) -> &MarkdownVisualState {
        &self.accepted
    }

    /// Page slots of `frame`, laid out as `engine` retains them, visible in `viewport`
    /// (canvas cells).
    pub fn overlays(
        &mut self,
        engine: &TranscriptEngine,
        frame: &FrameSnapshot,
        viewport: Rect,
    ) -> Vec<PageOverlay> {
        let Some(view) = frame.viewport.as_ref() else {
            return Vec::new();
        };
        let height = i64::from(viewport.height);
        let layouts = engine.layouts();
        let mut found = Vec::new();
        for unit in &view.units {
            let Some(layout) = layouts
                .current(&unit.key)
                .filter(|layout| Some(&layout.key) == unit.layout.as_ref())
            else {
                continue;
            };
            for slot in &layout.geometry.visual_slots {
                let VisualSlotRequest::Page { page, .. } = &slot.request else {
                    continue;
                };
                let top = unit
                    .top
                    .saturating_add(i64::try_from(slot.rect.y).unwrap_or(i64::MAX));
                let rows = i64::try_from(slot.rect.height).unwrap_or(i64::MAX);
                let bottom = top.saturating_add(rows);
                if bottom <= 0 || top >= height || slot.rect.width == 0 {
                    continue;
                }
                let visible_top = top.max(0);
                let visible_bottom = bottom.min(height);
                let source = slot.request.source_key();
                if self.pages.len() >= MAX_PAGES && !self.pages.contains_key(&slot.contribution_id)
                {
                    self.pages.pop_first();
                }
                self.pages.insert(
                    slot.contribution_id.clone(),
                    (source.clone(), Arc::clone(page)),
                );
                found.push(PageOverlay {
                    key: slot.contribution_id.clone(),
                    source,
                    x: viewport
                        .x
                        .saturating_add(u16::try_from(slot.rect.x).unwrap_or(u16::MAX)),
                    y: viewport
                        .y
                        .saturating_add(u16::try_from(visible_top).unwrap_or(u16::MAX)),
                    width: u16::try_from(slot.rect.width)
                        .unwrap_or(u16::MAX)
                        .min(viewport.width),
                    height: u16::try_from(visible_bottom - visible_top).unwrap_or(0),
                    clipped_top: u32::try_from(visible_top - top).unwrap_or(0),
                    rows: u32::try_from(rows).unwrap_or(u32::MAX),
                    title: page.display_title().to_owned(),
                });
            }
        }
        found
    }

    /// The page a frame shows, when its source is current.
    #[must_use]
    pub fn page(&self, key: &str, source: &str) -> Option<Arc<PageRef>> {
        self.pages
            .get(key)
            .filter(|(current, _)| current == source)
            .map(|(_, page)| Arc::clone(page))
    }

    /// The frame of block `key` showing `source` measured `rows` rows: reserve them. Returns
    /// whether the accepted heights changed.
    pub fn accept_rows(&mut self, key: &str, source: &str, rows: u32) -> bool {
        if self.page(key, source).is_none() {
            return false;
        }
        let rows = rows.clamp(1, MAX_PAGE_ROWS);
        if let Some(accepted) = self.accepted.accepted(key)
            && accepted.source_key == source
            && matches!(&accepted.visual, MarkdownVisual::Page(rendering) if rendering.snapshot.rows == rows)
        {
            return false;
        }
        self.revision += 1;
        let snapshot = bmux_html_models::LayoutSnapshot {
            rows,
            ..bmux_html_models::LayoutSnapshot::default()
        };
        self.accepted.accept(
            key.to_owned(),
            AcceptedMarkdownVisual {
                source_key: source.to_owned(),
                revision: self.revision,
                visual: MarkdownVisual::Page(PageRendering::of(Arc::new(snapshot))),
            },
        );
        true
    }
}

/// The document a frame loads for `page`: its HTML with a Content Security Policy matching its
/// policy, the height reporter and, for pages that may run scripts, the `bcode` bridge.
#[must_use]
pub fn frame_document(page: &PageRef) -> Option<String> {
    let html = page.html.as_deref()?;
    let scripts = page.policy.js == bcode_page_models::ScriptPolicy::On;
    let mut hashes = vec![bcode_page::script_hash(REPORTER)];
    if scripts {
        hashes.push(bcode_page::script_hash(BRIDGE));
    }
    let csp = bcode_page::content_security_policy(&page.policy, &hashes).replace('"', "");
    let mut head = format!(
        "<meta charset=\"utf-8\"><meta http-equiv=\"Content-Security-Policy\" content=\"{csp}\">"
    );
    if scripts {
        head.push_str("<script>");
        head.push_str(BRIDGE);
        head.push_str("</script>");
    }
    let mut document = bcode_page::html::inline_assets(html, &BTreeMap::new(), Some(&head));
    document.push_str("<script>");
    document.push_str(REPORTER);
    document.push_str("</script>");
    Some(document)
}

/// The user message a frame's `bcode.send(payload)` delivers (`payload` is JSON).
#[must_use]
pub fn send_message(page: &PageRef, payload: &str) -> String {
    let body = match serde_json::from_str::<serde_json::Value>(payload) {
        Ok(serde_json::Value::String(text)) => text,
        Ok(serde_json::Value::Null) | Err(_) => payload.to_owned(),
        Ok(value) => serde_json::to_string_pretty(&value).unwrap_or_else(|_| payload.to_owned()),
    };
    let mut body = body.trim().to_owned();
    if body.len() > MAX_MESSAGE_BYTES {
        let mut end = MAX_MESSAGE_BYTES;
        while !body.is_char_boundary(end) {
            end -= 1;
        }
        body.truncate(end);
        body.push_str("\n… (truncated)");
    }
    format!("[page {} sent]\n{body}", page.page_id)
}

/// Most bytes of one message a frame sends.
pub const MAX_MESSAGE_BYTES: usize = 16 * 1024;

#[cfg(test)]
mod tests {
    use super::*;

    fn page(js: bool) -> PageRef {
        let mut page = bcode_page::fence_page_ref(
            &bcode_page::fence::page_fences("```page id=ask\n<p>hello</p>\n```\n")[0],
            &bcode_page_models::PagePolicy::default(),
        );
        page.policy.js = if js {
            bcode_page_models::ScriptPolicy::On
        } else {
            bcode_page_models::ScriptPolicy::Off
        };
        page
    }

    #[test]
    fn frame_documents_admit_only_their_own_helpers_under_the_page_policy() {
        let off = frame_document(&page(false)).expect("document");
        assert!(off.contains("<p>hello</p>"));
        assert!(off.contains(&bcode_page::script_hash(REPORTER)));
        assert!(!off.contains("window.bcode"), "no bridge without scripts");
        assert!(off.contains("script-src 'sha256-") && !off.contains("script-src 'self'"));
        let on = frame_document(&page(true)).expect("document");
        assert!(on.contains("window.bcode"));
        assert!(on.contains(&bcode_page::script_hash(BRIDGE)));
    }

    #[test]
    fn sent_values_become_labelled_bounded_messages() {
        let page = page(true);
        assert_eq!(
            send_message(&page, "\"ship it\""),
            "[page ask sent]\nship it"
        );
        assert_eq!(
            send_message(&page, "{\"a\":1}"),
            "[page ask sent]\n{\n  \"a\": 1\n}"
        );
        let big = send_message(&page, &serde_json::to_string(&"x".repeat(40_000)).unwrap());
        assert!(big.len() < MAX_MESSAGE_BYTES + 64 && big.ends_with("(truncated)"));
    }
}

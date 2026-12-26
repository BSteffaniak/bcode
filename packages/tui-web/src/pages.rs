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
//! * **Streaming.** A page still being written ([`VisualSlotRequest::StreamingPage`]) gets one
//!   frame for its whole stream: [`streaming_frame_document`] loads once with a fixed bootstrap
//!   script (admitted by its hash, like the reporter) that swaps in each update the host posts
//!   ([`PageFrames::stream_html`], throttled by the browser host). Its Content Security Policy
//!   allows no other script and no network host, so nothing in the streamed markup runs (inline
//!   handlers included). When the page completes, the complete page's frame names the streamed
//!   one as its predecessor; the host keeps the streamed frame until the new one reports its
//!   height.
//! * **Libraries.** A page's libraries (fetched scripts and stylesheets it references by
//!   digest) are read through the session artifact route in bounded ranges
//!   ([`PageLibraries::request`], [`PageLibraries::accept`]), verified against their digest
//!   and kept within [`MAX_LIBRARY_CACHE_BYTES`]; the frame document inlines them, and is
//!   built only once all of them are loaded.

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

/// Largest library a frame loads (what the page store keeps of one asset).
pub const MAX_LIBRARY_BYTES: u64 = 16 * 1024 * 1024;
/// Bytes of one library range request.
pub const LIBRARY_RANGE_BYTES: u32 = 64 * 1024;
/// Most verified library bytes kept for frames.
pub const MAX_LIBRARY_CACHE_BYTES: usize = 64 * 1024 * 1024;

/// One artifact range of a library, as the artifact route answers.
#[derive(serde::Deserialize)]
struct LibraryRange {
    reference_key: String,
    offset: u64,
    total_bytes: u64,
    bytes: Vec<u8>,
}

/// Libraries of page frames: verified bytes by digest, and the one being read.
#[derive(Debug, Default)]
pub struct PageLibraries {
    ready: BTreeMap<String, (Arc<[u8]>, u64)>,
    bytes: usize,
    clock: u64,
    partial: Option<(String, Vec<u8>)>,
}

impl PageLibraries {
    /// The next range request for `page`'s libraries (artifact id, reference key, offset),
    /// or `None` when all of them are loaded or the page names no library artifact.
    #[must_use]
    pub fn request(&self, page: &PageRef) -> Option<(String, String, u64)> {
        let artifact = page.library_artifact.as_ref()?;
        let library = page
            .libraries
            .iter()
            .find(|library| !self.ready.contains_key(&library.asset.digest.0))?;
        let offset = self
            .partial
            .as_ref()
            .filter(|(digest, _)| *digest == library.asset.digest.0)
            .map_or(0, |(_, bytes)| bytes.len() as u64);
        Some((
            artifact.clone(),
            bcode_page_models::library_reference_key(&library.asset.digest),
            offset,
        ))
    }

    /// Accept one range (the artifact route's JSON) of one of `page`'s libraries.
    ///
    /// # Errors
    /// Rejects malformed ranges, ranges of a library the page does not reference or at an
    /// unexpected offset, libraries over `max_bytes` or whose size differs from the one the
    /// page declares, empty ranges before the end, and bytes that do not match the library's
    /// digest.
    pub fn accept(
        &mut self,
        page: &PageRef,
        json: &str,
        max_bytes: u64,
    ) -> Result<(), &'static str> {
        let range: LibraryRange =
            serde_json::from_str(json).map_err(|_| "invalid library range")?;
        let library = page
            .libraries
            .iter()
            .find(|library| {
                bcode_page_models::library_reference_key(&library.asset.digest)
                    == range.reference_key
            })
            .ok_or("unexpected library range")?;
        let digest = library.asset.digest.0.clone();
        if range.total_bytes > max_bytes || range.total_bytes != library.asset.byte_len {
            self.partial = None;
            return Err("library too large");
        }
        let partial = match self.partial.take() {
            Some((current, bytes)) if current == digest => bytes,
            _ => Vec::new(),
        };
        if range.offset != partial.len() as u64 {
            return Err("unexpected library offset");
        }
        let mut bytes = partial;
        bytes.extend_from_slice(&range.bytes);
        if (bytes.len() as u64) < range.total_bytes {
            if range.bytes.is_empty() {
                return Err("library ended early");
            }
            self.partial = Some((digest, bytes));
            return Ok(());
        }
        if bcode_page::sha256_hex(&bytes) != digest {
            return Err("library does not match its digest");
        }
        self.insert(digest, bytes.into());
        Ok(())
    }

    fn insert(&mut self, digest: String, bytes: Arc<[u8]>) {
        self.clock += 1;
        while self.bytes + bytes.len() > MAX_LIBRARY_CACHE_BYTES {
            let Some(oldest) = self
                .ready
                .iter()
                .min_by_key(|(_, (_, used))| *used)
                .map(|(digest, _)| digest.clone())
            else {
                break;
            };
            if let Some((evicted, _)) = self.ready.remove(&oldest) {
                self.bytes -= evicted.len();
            }
        }
        self.bytes += bytes.len();
        self.ready.insert(digest, (bytes, self.clock));
    }

    /// `page`'s libraries by path (media type and bytes), when all of them are loaded.
    #[must_use]
    pub fn loaded(&self, page: &PageRef) -> Option<BTreeMap<String, (String, Vec<u8>)>> {
        page.libraries
            .iter()
            .map(|library| {
                self.ready.get(&library.asset.digest.0).map(|(bytes, _)| {
                    (
                        library.path.clone(),
                        (library.asset.content_type.clone(), bytes.to_vec()),
                    )
                })
            })
            .collect()
    }
}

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

/// Receives the updates of a streaming page frame: the host posts the page written so far
/// (sanitized), which replaces the frame's content (admitted by its hash).
pub const STREAM_BOOTSTRAP: &str = "(function(){var root=document.getElementById('bcode-stream');\
addEventListener('message',function(event){if(event.source!==parent)return;var data=event.data;\
if(!data||data.bcodePage!=='stream'||typeof data.html!=='string')return;root.innerHTML=data.html;});})();";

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
    /// Whether the page is still being written: its frame takes updates instead of reloading.
    pub streaming: bool,
    /// The streaming frame this one replaces, shown until this frame reports its height.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub predecessor: Option<String>,
}

/// Accepted frame heights and the pages they show.
#[derive(Debug, Default)]
pub struct PageFrames {
    accepted: MarkdownVisualState,
    revision: u64,
    /// The page each block shows, with its source and whether it is still being written.
    pages: BTreeMap<String, (String, Arc<PageRef>, bool)>,
}

impl PageFrames {
    /// Accepted heights, for the render configuration.
    #[must_use]
    pub const fn accepted(&self) -> &MarkdownVisualState {
        &self.accepted
    }

    /// Page slots of `frame`, laid out as `engine` retains them, visible in `viewport`
    /// (canvas cells). The listed pages are remembered for [`Self::page`] and the methods that
    /// look a frame up through it.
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
                let (page, streaming) = match &slot.request {
                    VisualSlotRequest::Page { page, .. } => (page, false),
                    VisualSlotRequest::StreamingPage { page, .. } => (page, true),
                    _ => continue,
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
                    (source.clone(), Arc::clone(page), streaming),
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
                    streaming,
                    predecessor: slot.predecessor.clone(),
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
            .filter(|(current, _, _)| current == source)
            .map(|(_, page, _)| Arc::clone(page))
    }

    /// Whether block `key` showing `source` is a page still being written.
    #[must_use]
    pub fn is_streaming(&self, key: &str, source: &str) -> bool {
        self.pages
            .get(key)
            .is_some_and(|(current, _, streaming)| current == source && *streaming)
    }

    /// The page written so far that a streaming frame showing an earlier update of block `key`
    /// receives, when `source` is the block's current update.
    #[must_use]
    pub fn stream_html(&self, key: &str, source: &str) -> Option<String> {
        self.page(key, source)?.html.clone()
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
///
/// `None` when the page has no HTML or its libraries are not all loaded.
#[must_use]
pub fn frame_document(page: &PageRef, libraries: &PageLibraries) -> Option<String> {
    let inlined;
    let page = if page.libraries.is_empty() {
        page
    } else {
        inlined = bcode_page::inline_libraries(page, &libraries.loaded(page)?);
        &inlined
    };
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

/// The document of a streaming page frame.
///
/// It holds the page written so far in a container the bootstrap script replaces with every
/// update, under a policy that admits only the bootstrap
/// and the height reporter (no page script, no inline handler, no network host; the page
/// origin, `'self'`, stays admitted).
#[must_use]
pub fn streaming_frame_document(page: &PageRef) -> String {
    let policy = bcode_page_models::PagePolicy {
        js: bcode_page_models::ScriptPolicy::Off,
        network: bcode_page_models::NetworkPolicy::Deny,
        ..page.policy.clone()
    };
    let hashes = [
        bcode_page::script_hash(STREAM_BOOTSTRAP),
        bcode_page::script_hash(REPORTER),
    ];
    let csp = bcode_page::content_security_policy(&policy, &hashes).replace('"', "");
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\">\
         <meta http-equiv=\"Content-Security-Policy\" content=\"{csp}\"></head>\
         <body><div id=\"bcode-stream\">{}</div><script>{STREAM_BOOTSTRAP}</script>\
         <script>{REPORTER}</script></body></html>",
        page.html.as_deref().unwrap_or_default()
    )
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

/// Most bytes of the body of one message a frame sends; a longer body is truncated, and the
/// header and truncation mark come on top.
pub const MAX_MESSAGE_BYTES: usize = 16 * 1024;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_frames_admit_only_the_host_scripts_and_no_network() {
        let mut page = bcode_page::fence_page_ref(
            &bcode_page::fence::page_fences(
                "```page id=live\n<p>so far</p><img src=x onerror=\"parent.postMessage(1,'*')\"><script>alert(1)</script>\n```\n",
            )[0],
            &bcode_page_models::PagePolicy::default(),
        );
        page.policy.js = bcode_page_models::ScriptPolicy::On;
        let document = streaming_frame_document(&page);
        let csp = document
            .split("content=\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .expect("a policy");
        let script_src = csp
            .split(';')
            .map(str::trim)
            .find(|directive| directive.starts_with("script-src"))
            .expect("script-src");
        assert!(!script_src.contains("unsafe"), "{script_src}");
        assert!(script_src.contains(&bcode_page::script_hash(STREAM_BOOTSTRAP)));
        assert!(script_src.contains(&bcode_page::script_hash(REPORTER)));
        let connect = csp
            .split(';')
            .map(str::trim)
            .find(|directive| directive.starts_with("connect-src"))
            .expect("connect-src");
        assert!(!connect.contains("http"), "{connect}");
        assert!(
            document.contains("<div id=\"bcode-stream\"><p>so far</p>"),
            "{document}"
        );
        assert!(document.contains(STREAM_BOOTSTRAP) && document.contains(REPORTER));
    }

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
        let off = frame_document(&page(false), &PageLibraries::default()).expect("document");
        assert!(off.contains("<p>hello</p>"));
        assert!(off.contains(&bcode_page::script_hash(REPORTER)));
        assert!(!off.contains("window.bcode"), "no bridge without scripts");
        assert!(off.contains("script-src 'sha256-") && !off.contains("script-src 'self'"));
        let on = frame_document(&page(true), &PageLibraries::default()).expect("document");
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

    #[test]
    fn frames_load_libraries_in_verified_ranges_before_their_document() {
        let library = b"window.lib = 42;".repeat(10_000);
        let digest = bcode_page_models::AssetDigest(bcode_page::sha256_hex(&library));
        let mut page = page(true);
        page.html = Some(r#"<script src="ext/aaaaaaaaaaaa-lib.js"></script><p>x</p>"#.to_owned());
        page.libraries = vec![bcode_page_models::PageLibrary {
            path: "ext/aaaaaaaaaaaa-lib.js".to_owned(),
            asset: bcode_page_models::AssetRef {
                digest: digest.clone(),
                content_type: "text/javascript".to_owned(),
                byte_len: library.len() as u64,
            },
        }];
        page.library_artifact = Some("call-page-1".to_owned());
        let mut libraries = PageLibraries::default();
        assert!(
            frame_document(&page, &libraries).is_none(),
            "no document before its libraries"
        );
        let key = bcode_page_models::library_reference_key(&digest);
        let range = |offset: usize, bytes: &[u8]| {
            serde_json::json!({"reference_key": key, "offset": offset,
                "total_bytes": library.len(), "bytes": bytes})
            .to_string()
        };
        let mut offset = 0;
        while let Some((artifact, reference, at)) = libraries.request(&page) {
            assert_eq!(
                (artifact.as_str(), reference.as_str()),
                ("call-page-1", key.as_str())
            );
            assert_eq!(at, offset as u64);
            let end = (offset + LIBRARY_RANGE_BYTES as usize).min(library.len());
            libraries
                .accept(
                    &page,
                    &range(offset, &library[offset..end]),
                    MAX_LIBRARY_BYTES,
                )
                .unwrap();
            offset = end;
        }
        let document = frame_document(&page, &libraries).expect("loaded");
        assert!(document.contains("data:text/javascript;base64,"));
        // Out-of-order, oversized or tampered ranges are refused.
        let mut fresh = PageLibraries::default();
        assert!(
            fresh
                .accept(&page, &range(5, &library[5..10]), MAX_LIBRARY_BYTES)
                .is_err()
        );
        assert!(fresh.accept(&page, &range(0, &library), 10).is_err());
        let mut tampered = library.clone();
        tampered[0] = b'X';
        assert!(
            fresh
                .accept(&page, &range(0, &tampered), MAX_LIBRARY_BYTES)
                .is_err()
        );
        assert!(fresh.loaded(&page).is_none());
    }
}

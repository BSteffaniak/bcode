//! Agent-authored HTML pages in the transcript: layout workers, page focus, links, the page
//! panel and open requests.
//!
//! * **Layout.** Page blocks ([`bcode_tui_transcript::layout::producers::page`]) expose one
//!   visual slot each. The `page` lane of [`super::visuals`] runs [`PageLayoutWorker::layout`]
//!   on a blocking task: it loads the page into a `bmux_html` document (cached per page
//!   rendering, bounded), lays it out at the slot's width with the theme's light/dark color
//!   scheme, and rasterizes its image islands when the terminal shows images. Engine panics
//!   are caught by the engine and reported as error snapshots; the host panic hook keeps
//!   their messages out of the terminal.
//! * **Focus.** A click on a page block, or `tui.control.focus_next` on a transcript-focused
//!   unit that holds a page, focuses the page. While focused, `tui.control.focus_next` /
//!   `focus_previous` move through its links, `tui.control.submit` follows the focused link,
//!   `o` opens the page in a browser, `p` opens the panel and `tui.control.cancel` returns.
//!   Transcript scroll keys keep scrolling; any other key releases the page.
//! * **Links.** HTTP(S) links open through the host's safe activation boundary;
//!   `bcode://open?file=<path>` opens a file under the working directory the same way;
//!   everything else is inert.
//! * **Panel.** `p` paints the page over the transcript viewport from its accepted snapshot,
//!   scrollable with the `visual` scope's up/down/page/home/end keys.
//! * **Open.** `o` queues a [`PageOpenRequest`] the host shell executes outside input
//!   handling: the page plugin serves it on its own localhost origin (`[page] browser =
//!   "server"`), or a self-contained export is written to a temporary file and opened.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use bcode_session_view_models::pages::PageRef;
use bcode_tui_transcript::layout::geometry::ItemAction;
use bcode_tui_transcript::layout::producers::markdown::{MarkdownVisual, VisualSlotRequest};
use bcode_tui_transcript::layout::producers::page::{PageAction, PageRendering, parse_action};
use bcode_tui_transcript::units::UnitKey;
use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_tui::geometry::{Point, Rect};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::prelude::{Line, Span};
use bmux_tui::style::{Modifier, Style};

use super::TranscriptV2Host;
use super::input::TranscriptInputOutcome;
use crate::keymap::BmuxKeyMap;

/// Most loaded page documents kept for re-layout at other widths.
pub const MAX_CACHED_DOCUMENTS: usize = 8;
/// Most image islands rasterized for one layout.
pub const MAX_ISLANDS_PER_LAYOUT: usize = 32;

/// Cancellation of one page layout request.
#[derive(Debug, Clone, Default)]
pub struct PageCancellation(Arc<AtomicBool>);

impl PageCancellation {
    /// Cancel the request.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    /// Whether the request was cancelled.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

struct WorkerInner {
    engine: bmux_html::HtmlEngine,
    documents: std::sync::Mutex<Vec<(String, Arc<bmux_html::Document>)>>,
}

/// Lays pages out with the `bmux_html` engine outside drawing.
#[derive(Clone)]
pub struct PageLayoutWorker {
    inner: Arc<WorkerInner>,
}

impl std::fmt::Debug for PageLayoutWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PageLayoutWorker").finish_non_exhaustive()
    }
}

/// Keep engine worker panics (caught and reported as error snapshots) out of the terminal.
fn install_panic_hook() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let html_worker = std::thread::current()
                .name()
                .is_some_and(|name| name.starts_with("bmux-html-"));
            if html_worker {
                tracing::warn!("HTML page engine panicked: {info}");
            } else {
                previous(info);
            }
        }));
    });
}

impl PageLayoutWorker {
    /// The built-in page engine, when this build includes page rendering.
    #[must_use]
    #[cfg_attr(
        any(feature = "html-pages", test),
        expect(
            clippy::unnecessary_wraps,
            reason = "builds without the html-pages feature have no engine"
        )
    )]
    #[cfg_attr(
        not(any(feature = "html-pages", test)),
        expect(
            clippy::missing_const_for_fn,
            reason = "builds with the html-pages feature construct an engine"
        )
    )]
    pub fn new() -> Option<Self> {
        #[cfg(feature = "html-pages")]
        {
            Some(Self::with_engine(bmux_html::HtmlEngine::blitz()))
        }
        #[cfg(all(test, not(feature = "html-pages")))]
        {
            Some(Self::with_engine(bmux_html::HtmlEngine::simulator()))
        }
        #[cfg(not(any(feature = "html-pages", test)))]
        {
            None
        }
    }

    /// Whether this build includes page rendering.
    #[must_use]
    pub const fn available() -> bool {
        cfg!(any(feature = "html-pages", test))
    }

    /// A worker over `engine` (tests use the simulator backend).
    #[must_use]
    pub fn with_engine(engine: bmux_html::HtmlEngine) -> Self {
        install_panic_hook();
        Self {
            inner: Arc::new(WorkerInner {
                engine,
                documents: std::sync::Mutex::new(Vec::new()),
            }),
        }
    }

    fn documents(&self) -> std::sync::MutexGuard<'_, Vec<(String, Arc<bmux_html::Document>)>> {
        self.inner
            .documents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn cached(&self, key: &str) -> Option<Arc<bmux_html::Document>> {
        let mut documents = self.documents();
        let index = documents.iter().position(|(cached, _)| cached == key)?;
        let entry = documents.remove(index);
        if entry.1.crashed() {
            return None;
        }
        let document = Arc::clone(&entry.1);
        documents.push(entry);
        drop(documents);
        Some(document)
    }

    fn document(&self, page: &PageRef) -> Result<Arc<bmux_html::Document>, String> {
        let key = page.render_key();
        if let Some(document) = self.cached(&key) {
            return Ok(document);
        }
        let html = page
            .html
            .as_deref()
            .ok_or_else(|| "the page carries no renderable HTML".to_owned())?;
        let document = Arc::new(
            self.inner
                .engine
                .load(html, None, engine_policy(page))
                .map_err(|error| error.to_string())?,
        );
        let mut documents = self.documents();
        documents.push((key, Arc::clone(&document)));
        while documents.len() > MAX_CACHED_DOCUMENTS {
            documents.remove(0);
        }
        drop(documents);
        Ok(document)
    }

    /// Lay `page` out `width` cells wide and rasterize its islands when `graphics`.
    ///
    /// # Errors
    ///
    /// Returns an error when the request was cancelled or the page cannot be loaded.
    /// Layout failures and engine crashes return an error snapshot instead.
    pub fn layout(
        &self,
        page: &PageRef,
        width: u16,
        dark: bool,
        graphics: bool,
        cancellation: &PageCancellation,
    ) -> Result<PageRendering, String> {
        use bmux_html::models::{CellPixels, ColorScheme, IslandSource, PixelSize, Viewport};
        if cancellation.is_cancelled() {
            return Err("cancelled".to_owned());
        }
        let document = self.document(page)?;
        let scheme = if dark {
            ColorScheme::Dark
        } else {
            ColorScheme::Light
        };
        let snapshot = document.layout(
            Viewport::new(width, 48)
                .with_color_scheme(scheme)
                .with_cell_px(CellPixels::DEFAULT),
        );
        let mut rasters = std::collections::BTreeMap::new();
        if graphics {
            for island in snapshot
                .islands
                .iter()
                .filter(|island| island.source == IslandSource::Lazy && !island.rect.is_empty())
                .take(MAX_ISLANDS_PER_LAYOUT)
            {
                if cancellation.is_cancelled() {
                    return Err("cancelled".to_owned());
                }
                let size = PixelSize::new(
                    island.rect.width * u32::from(CellPixels::DEFAULT.width),
                    island.rect.height * u32::from(CellPixels::DEFAULT.height),
                );
                if let Ok(raster) = document.rasterize(island.id, size) {
                    rasters.insert(island.id, raster);
                }
            }
        }
        Ok(PageRendering {
            snapshot,
            rasters: Arc::new(rasters),
        })
    }
}

/// The engine policy of a page: scripts never run in the terminal yet; network access as the
/// page allows (the host installs no network resolver, so remote assets stay unloaded).
fn engine_policy(page: &PageRef) -> bmux_html::models::PagePolicy {
    use bcode_page_models::NetworkPolicy;
    bmux_html::models::PagePolicy {
        script: bmux_html::models::ScriptPolicy::Off,
        network: match &page.policy.network {
            NetworkPolicy::Deny => bmux_html::models::NetworkPolicy::Deny,
            NetworkPolicy::Allow { hosts } => bmux_html::models::NetworkPolicy::Allow {
                hosts: hosts.clone(),
            },
        },
        limits: bmux_html::models::ResourceLimits::default(),
    }
}

/// A page focused in the transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FocusedPage {
    unit: UnitKey,
    contribution_id: String,
    /// Focused link (index into the accepted snapshot's links).
    link: Option<u32>,
}

/// The open page panel.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PagePanel {
    unit: UnitKey,
    contribution_id: String,
    scroll_row: u32,
    link: Option<u32>,
    /// Terminal area of the last painted panel.
    area: Option<Rect>,
}

/// Open a page outside the transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageOpenRequest {
    /// The page rendering.
    pub page: Arc<PageRef>,
}

/// Host page state.
#[derive(Debug, Default)]
pub struct PageHost {
    focused: Option<FocusedPage>,
    panel: Option<PagePanel>,
    open_requests: Vec<PageOpenRequest>,
    notice: Option<String>,
    /// Destinations handed to the opener (tests record instead of opening).
    #[cfg(test)]
    pub opened: Vec<String>,
}

/// What a link `href` of a page does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageLinkTarget {
    /// An HTTP(S) URL.
    Web(String),
    /// A file under the working directory (`bcode://open?file=<path>[&line=<n>]`).
    File(String),
    /// Nothing (fragments, page-relative and unsupported links).
    Inert,
}

/// Classify a page link.
#[must_use]
pub fn page_link_target(href: &str) -> PageLinkTarget {
    let lower = href.trim().to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return PageLinkTarget::Web(href.trim().to_owned());
    }
    if let Some(query) = lower
        .starts_with("bcode://open?")
        .then(|| &href.trim()["bcode://open?".len()..])
    {
        for pair in query.split('&') {
            if let Some(file) = pair.strip_prefix("file=") {
                let file = file.replace("%2F", "/").replace("%20", " ");
                if !file.is_empty() {
                    return PageLinkTarget::File(file);
                }
            }
        }
    }
    PageLinkTarget::Inert
}

fn plain(stroke: KeyStroke, c: char) -> bool {
    stroke.key == KeyCode::Char(c) && stroke.modifiers.is_empty()
}

impl TranscriptV2Host {
    /// The page and accepted rendering of a contribution of `unit`.
    fn page_parts(
        &self,
        unit: &UnitKey,
        contribution_id: &str,
    ) -> Option<(Arc<PageRef>, Option<PageRendering>)> {
        let layout = self.engine.layouts().current(unit)?;
        let page = layout.geometry.visual_slots.iter().find_map(|slot| {
            match (&slot.request, slot.contribution_id == contribution_id) {
                (VisualSlotRequest::Page { page, .. }, true) => Some(Arc::clone(page)),
                _ => None,
            }
        })?;
        let rendering = match self
            .visuals
            .accepted()
            .accepted(contribution_id)
            .map(|accepted| &accepted.visual)
        {
            Some(MarkdownVisual::Page(rendering)) => Some(rendering.clone()),
            _ => None,
        };
        Some((page, rendering))
    }

    /// The first page contribution of `unit`, if it holds one.
    fn unit_page(&self, unit: &UnitKey) -> Option<String> {
        self.engine
            .layouts()
            .current(unit)?
            .geometry
            .visual_slots
            .iter()
            .find(|slot| matches!(slot.request, VisualSlotRequest::Page { .. }))
            .map(|slot| slot.contribution_id.clone())
    }

    /// Drop page focus (a click outside any page). Returns whether a page was focused.
    pub(super) fn pages_focus_clear(&mut self) -> bool {
        self.pages.focused.take().is_some()
    }

    /// Whether a page is focused (keys go to it).
    #[must_use]
    pub const fn page_focused(&self) -> bool {
        self.pages.focused.is_some() || self.pages.panel.is_some()
    }

    /// The status notice of the last page action, once.
    pub const fn take_page_notice(&mut self) -> Option<String> {
        self.pages.notice.take()
    }

    /// Page open requests queued since the last call.
    pub fn take_page_open_requests(&mut self) -> Vec<PageOpenRequest> {
        std::mem::take(&mut self.pages.open_requests)
    }

    fn page_notice(&mut self, notice: impl Into<String>) {
        self.pages.notice = Some(notice.into());
        self.full_damage = true;
    }

    /// Handle a click on a page region (block or link). Returns whether anything changed.
    pub(super) fn page_hit(&mut self, unit: &UnitKey, key: &str) -> bool {
        let Some(action) = parse_action(key) else {
            return false;
        };
        let (contribution_id, link) = match action {
            PageAction::Block { contribution_id } => (contribution_id, None),
            PageAction::Link {
                contribution_id,
                link,
            } => (contribution_id, Some(link)),
        };
        self.pages.focused = Some(FocusedPage {
            unit: unit.clone(),
            contribution_id: contribution_id.to_owned(),
            link,
        });
        self.invalidated = true;
        if link.is_some() {
            self.follow_focused_link();
        } else {
            self.page_notice("Page focused; tab moves through links, enter follows, o opens in a browser, p opens a panel, esc returns");
        }
        true
    }

    /// Whether `stroke` is a page key in the current state (it must not release transcript
    /// focus before reaching [`Self::page_key`]).
    #[must_use]
    pub fn page_claims_key(&self, keymap: &BmuxKeyMap, stroke: KeyStroke) -> bool {
        if self.page_focused() {
            return true;
        }
        self.engine
            .focus()
            .transcript_target()
            .and_then(|target| self.unit_page(&target.unit))
            .is_some()
            && (plain(stroke, 'o')
                || plain(stroke, 'p')
                || keymap.action("visual", stroke) == Some("tui.control.focus_next"))
    }

    /// Route a key to the focused page or panel. `None` leaves it to the transcript.
    pub(super) fn page_key(
        &mut self,
        keymap: &BmuxKeyMap,
        stroke: KeyStroke,
    ) -> Option<TranscriptInputOutcome> {
        let action = keymap.action("visual", stroke);
        if self.pages.panel.is_some() {
            return Some(self.panel_key(action, stroke));
        }
        if let Some(focused) = self.pages.focused.clone() {
            let changed = match action {
                Some("tui.control.cancel") => {
                    self.pages.focused = None;
                    true
                }
                Some("tui.control.focus_next") => self.step_link(false),
                Some("tui.control.focus_previous") => self.step_link(true),
                Some("tui.control.submit") => {
                    self.follow_focused_link();
                    true
                }
                _ if plain(stroke, 'o') => {
                    self.request_open(&focused.unit, &focused.contribution_id);
                    false
                }
                _ if plain(stroke, 'p') => {
                    self.open_panel(focused.unit, focused.contribution_id);
                    true
                }
                _ if super::focus::resolve_key(keymap, stroke, false)
                    .is_some_and(|key| matches!(key, super::focus::TranscriptKey::Scroll(_))) =>
                {
                    return None;
                }
                _ => {
                    self.pages.focused = None;
                    self.invalidated = true;
                    return None;
                }
            };
            self.invalidated |= changed;
            return Some(if changed {
                TranscriptInputOutcome::Redraw
            } else {
                TranscriptInputOutcome::Consumed
            });
        }
        let unit = self.engine.focus().transcript_target()?.unit.clone();
        let contribution_id = self.unit_page(&unit)?;
        if plain(stroke, 'o') {
            self.request_open(&unit, &contribution_id);
            return Some(TranscriptInputOutcome::Consumed);
        }
        if plain(stroke, 'p') {
            self.open_panel(unit, contribution_id);
            return Some(TranscriptInputOutcome::Redraw);
        }
        if action == Some("tui.control.focus_next") {
            self.pages.focused = Some(FocusedPage {
                unit,
                contribution_id,
                link: None,
            });
            let _ = self.step_link(false);
            self.invalidated = true;
            return Some(TranscriptInputOutcome::Redraw);
        }
        None
    }

    fn step_link(&mut self, backwards: bool) -> bool {
        let Some(focused) = self.pages.focused.clone() else {
            return false;
        };
        let Some((_, Some(rendering))) = self.page_parts(&focused.unit, &focused.contribution_id)
        else {
            return false;
        };
        let count = u32::try_from(rendering.snapshot.links.len()).unwrap_or(u32::MAX);
        if count == 0 {
            return false;
        }
        let next = match (focused.link, backwards) {
            (None, false) => 0,
            (None, true) => count - 1,
            (Some(link), false) => (link + 1) % count,
            (Some(link), true) => (link + count - 1) % count,
        };
        if let Some(focused) = self.pages.focused.as_mut() {
            focused.link = Some(next);
        }
        true
    }

    fn follow_focused_link(&mut self) {
        let Some(focused) = self.pages.focused.clone() else {
            return;
        };
        let href = self
            .page_parts(&focused.unit, &focused.contribution_id)
            .and_then(|(_, rendering)| {
                let link = focused.link?;
                rendering?
                    .snapshot
                    .links
                    .get(link as usize)
                    .map(|link| link.href.clone())
            });
        if let Some(href) = href {
            self.follow_link(&href);
        }
    }

    fn follow_link(&mut self, href: &str) {
        use bcode_markdown_render::{MarkdownDestination, resolve_markdown_destination};
        let destination = match page_link_target(href) {
            PageLinkTarget::Web(url) => resolve_markdown_destination(&url, None),
            PageLinkTarget::File(path) => {
                let context = self.render_base_directory().map(|base| {
                    bcode_markdown_render::MarkdownDocumentContext {
                        base_directory: Some(base),
                        ..bcode_markdown_render::MarkdownDocumentContext::default()
                    }
                });
                resolve_markdown_destination(&path, context.as_ref())
            }
            PageLinkTarget::Inert => {
                self.page_notice("This page link does nothing here");
                return;
            }
        };
        if !matches!(
            destination,
            MarkdownDestination::Web(_) | MarkdownDestination::LocalPath(_)
        ) {
            self.page_notice("This page link is not allowed");
            return;
        }
        match self.open_page_destination(&destination) {
            Ok(_) => self.page_notice("Opened page link"),
            Err(error) => self.page_notice(format!("Could not open page link: {error}")),
        }
    }

    #[cfg(not(test))]
    #[expect(
        clippy::unused_self,
        reason = "tests replace the opener with a recorder on the host"
    )]
    fn open_page_destination(
        &self,
        destination: &bcode_markdown_render::MarkdownDestination,
    ) -> Result<
        crate::markdown_activation::MarkdownActivation,
        crate::markdown_activation::MarkdownActivationError,
    > {
        crate::markdown_activation::activate_markdown_destination(destination)
    }

    #[cfg(test)]
    fn open_page_destination(
        &mut self,
        destination: &bcode_markdown_render::MarkdownDestination,
    ) -> Result<
        crate::markdown_activation::MarkdownActivation,
        crate::markdown_activation::MarkdownActivationError,
    > {
        let opened = &mut self.pages.opened;
        crate::markdown_activation::activate_markdown_destination_with(destination, |target| {
            opened.push(target.to_string_lossy().into_owned());
            Ok(())
        })
    }

    fn request_open(&mut self, unit: &UnitKey, contribution_id: &str) {
        if let Some((page, _)) = self.page_parts(unit, contribution_id) {
            self.pages.open_requests.push(PageOpenRequest { page });
            self.page_notice("Opening the page in a browser…");
        }
    }

    fn open_panel(&mut self, unit: UnitKey, contribution_id: String) {
        let link = self.pages.focused.as_ref().and_then(|focused| focused.link);
        self.pages.panel = Some(PagePanel {
            unit,
            contribution_id,
            scroll_row: 0,
            link,
            area: None,
        });
        self.full_damage = true;
        self.invalidated = true;
    }

    fn panel_key(&mut self, action: Option<&str>, stroke: KeyStroke) -> TranscriptInputOutcome {
        let Some(panel) = self.pages.panel.clone() else {
            return TranscriptInputOutcome::Ignored;
        };
        let rendering = self
            .page_parts(&panel.unit, &panel.contribution_id)
            .and_then(|(_, rendering)| rendering);
        let rows = panel
            .area
            .map_or(1, |area| u32::from(area.height.saturating_sub(1)).max(1));
        let max = rendering
            .as_ref()
            .map_or(0, |rendering| rendering.snapshot.rows.saturating_sub(rows));
        let scroll = |delta: i64| {
            u32::try_from((i64::from(panel.scroll_row) + delta).clamp(0, i64::from(max)))
                .unwrap_or(0)
        };
        let (scroll_row, link) = match action {
            Some("tui.control.cancel") => {
                self.pages.panel = None;
                self.full_damage = true;
                self.invalidated = true;
                return TranscriptInputOutcome::Redraw;
            }
            Some("tui.control.up") => (scroll(-1), panel.link),
            Some("tui.control.down") => (scroll(1), panel.link),
            Some("tui.control.page_up") => (scroll(-i64::from(rows)), panel.link),
            Some("tui.control.page_down") => (scroll(i64::from(rows)), panel.link),
            Some("tui.control.home") => (0, panel.link),
            Some("tui.control.end") => (max, panel.link),
            Some(step @ ("tui.control.focus_next" | "tui.control.focus_previous")) => {
                let Some(rendering) = rendering.as_ref() else {
                    return TranscriptInputOutcome::Consumed;
                };
                let mut state = bmux_html_view::HtmlViewState {
                    scroll_row: panel.scroll_row,
                    focus: panel
                        .link
                        .and_then(|link| rendering.snapshot.links.get(link as usize))
                        .map(|link| link.node),
                };
                let node = state.focus_next(
                    &rendering.snapshot,
                    rows,
                    step == "tui.control.focus_previous",
                );
                let link = node.and_then(|node| {
                    rendering
                        .snapshot
                        .links
                        .iter()
                        .position(|link| link.node == node)
                        .and_then(|index| u32::try_from(index).ok())
                });
                (state.scroll_row, link)
            }
            Some("tui.control.submit") => {
                if let Some(href) = panel.link.and_then(|link| {
                    rendering
                        .as_ref()?
                        .snapshot
                        .links
                        .get(link as usize)
                        .map(|link| link.href.clone())
                }) {
                    self.follow_link(&href);
                }
                return TranscriptInputOutcome::Redraw;
            }
            _ if plain(stroke, 'o') => {
                self.request_open(&panel.unit, &panel.contribution_id);
                return TranscriptInputOutcome::Consumed;
            }
            _ => return TranscriptInputOutcome::Consumed,
        };
        if let Some(open) = self.pages.panel.as_mut() {
            open.scroll_row = scroll_row;
            open.link = link;
        }
        self.full_damage = true;
        self.invalidated = true;
        TranscriptInputOutcome::Redraw
    }

    /// Whether `point` (terminal cells) lies on the painted page panel.
    #[must_use]
    pub fn page_panel_contains(&self, point: Point) -> bool {
        self.pages
            .panel
            .as_ref()
            .and_then(|panel| panel.area)
            .is_some_and(|area| area.contains(point))
    }

    /// Drop page focus and the panel when their page is gone (unit evicted or replaced).
    pub(super) fn reconcile_pages(&mut self) {
        let alive = |host: &Self, unit: &UnitKey, id: &str| host.page_parts(unit, id).is_some();
        if let Some(focused) = self.pages.focused.clone()
            && !alive(self, &focused.unit, &focused.contribution_id)
        {
            self.pages.focused = None;
        }
        if let Some(panel) = self.pages.panel.clone()
            && !alive(self, &panel.unit, &panel.contribution_id)
        {
            self.pages.panel = None;
            self.full_damage = true;
        }
    }

    /// Paint the focus highlight of the focused page into the viewport context: reversed
    /// cells over the focused link, or an underline over the block's first row (paint-only).
    pub(super) fn paint_page_focus(&self, cx: &mut PaintCx<'_, '_>) {
        let (Some(focused), Some(snapshot)) = (&self.pages.focused, self.last_frame.as_ref())
        else {
            return;
        };
        let block =
            bcode_tui_transcript::layout::producers::page::block_action(&focused.contribution_id);
        let wanted = focused
            .link
            .map_or_else(|| block.clone(), |link| format!("{block}#{link}"));
        for region in &snapshot.hit_regions {
            if region.hit.unit != focused.unit {
                continue;
            }
            let ItemAction::Activate(key) = &region.hit.action else {
                continue;
            };
            if *key != wanted {
                continue;
            }
            let rect = region.rect;
            let height = if focused.link.is_some() {
                rect.height
            } else {
                1.min(rect.height)
            };
            let style = if focused.link.is_some() {
                Style::new().add_modifier(Modifier::REVERSED)
            } else {
                Style::new().add_modifier(Modifier::UNDERLINE)
            };
            cx.restyle(
                LocalRect::new(
                    i32::try_from(rect.x).unwrap_or(i32::MAX),
                    i64::try_from(rect.y).unwrap_or(i64::MAX),
                    u16::try_from(rect.width).unwrap_or(u16::MAX),
                    u16::try_from(height).unwrap_or(u16::MAX),
                ),
                style,
            );
        }
    }

    /// Lay out the panel area for the prepared frame (inside the viewport).
    pub(super) fn prepare_page_panel(&mut self, viewport: Rect) {
        let Some(panel) = self.pages.panel.as_mut() else {
            return;
        };
        panel.area = (!viewport.is_empty()).then_some(viewport);
    }

    /// Paint the page panel over the viewport (terminal coordinates): a title row naming the
    /// keys, then the page from its accepted snapshot at the panel's scroll position. Output
    /// under it is occluded, so no hidden region stays interactive (B7).
    pub(super) fn paint_page_panel(
        &self,
        cx: &mut PaintCx<'_, '_>,
        background: Style,
        title: Style,
    ) {
        let Some(panel) = &self.pages.panel else {
            return;
        };
        let Some(area) = panel.area else {
            return;
        };
        let local = LocalRect::terminal(area);
        cx.occlude(local);
        cx.fill(local, " ", background);
        let parts = self.page_parts(&panel.unit, &panel.contribution_id);
        let name = parts
            .as_ref()
            .map_or("page", |(page, _)| page.display_title())
            .to_owned();
        let heading = Line::from_spans(vec![Span::styled(
            format!(" ▤ {name} · ↑↓ scroll · tab links · enter follow · o browser · esc close "),
            title.add_modifier(Modifier::BOLD),
        )]);
        cx.write_line(
            LocalRect::terminal(Rect::new(area.x, area.y, area.width, 1)),
            &heading,
        );
        let body = Rect::new(
            area.x,
            area.y.saturating_add(1),
            area.width,
            area.height.saturating_sub(1),
        );
        if body.is_empty() {
            return;
        }
        let Some((page, Some(rendering))) = parts else {
            cx.write_line(
                LocalRect::terminal(Rect::new(body.x, body.y, body.width, 1)),
                &Line::from_spans(vec![Span::styled("laying out page…", title)]),
            );
            return;
        };
        let state = bmux_html_view::HtmlViewState {
            scroll_row: panel.scroll_row,
            focus: panel
                .link
                .and_then(|link| rendering.snapshot.links.get(link as usize))
                .map(|link| link.node),
        };
        let mut options =
            bmux_html_view::HtmlViewOptions::new(format!("page-panel:{}", page.render_key()));
        options.base = background;
        let view = bmux_html_view::HtmlView::new(&rendering.snapshot, &state, &options)
            .with_rasters(&rendering.rasters);
        cx.with_child(
            i32::from(body.x),
            i64::from(body.y),
            LocalRect::new(0, 0, body.width, body.height),
            |child| {
                let node = bmux_tui::component::LayoutNode::leaf(
                    bmux_tui::component::LayoutId::new("page-panel"),
                    bmux_tui::component::LogicalSize::new(
                        u64::from(body.width),
                        u64::from(body.height),
                    ),
                );
                bmux_tui::component::Component::paint(&view, &node, child);
            },
        );
    }
}

/// Write a self-contained export of `page` to the temporary directory and return its path.
///
/// # Errors
///
/// Returns an error when the page has no HTML or the file cannot be written.
pub fn export_to_temp_file(page: &PageRef) -> Result<std::path::PathBuf, String> {
    let html = page
        .html
        .as_deref()
        .ok_or_else(|| "the page carries no renderable HTML".to_owned())?;
    let export = bcode_page::export_html(html, &std::collections::BTreeMap::new(), &page.policy);
    let dir = std::env::temp_dir().join("bcode-pages");
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    let digest = page.html_digest.get(..16).unwrap_or(&page.html_digest);
    let path = dir.join(format!("{}-{digest}.html", page.page_id));
    std::fs::write(&path, export).map_err(|error| error.to_string())?;
    Ok(path)
}

#[cfg(test)]
mod tests;

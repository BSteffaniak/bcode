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
    config: live::PageEngineConfig,
    storage: Arc<live::PageStorage>,
    session: std::sync::Mutex<Option<bcode_session_models::SessionId>>,
    /// Origin of document time (ticks and wakes).
    epoch: std::time::Instant,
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
        Self::with_engine_config(engine, live::PageEngineConfig::default())
    }

    /// A worker over `engine` under `config` (`[page] js` and `[page.limits]`). Every document
    /// gets the `bcode` bridge object, logs its console to the debug log and persists
    /// `localStorage` when its policy asks for it ([`live`]).
    #[must_use]
    pub fn with_engine_config(
        engine: bmux_html::HtmlEngine,
        config: live::PageEngineConfig,
    ) -> Self {
        install_panic_hook();
        let storage = Arc::new(live::PageStorage::new(config.limits.storage_bytes));
        let engine = engine
            .with_bridge(bmux_html::BridgeConfig::new(
                live::BRIDGE_GLOBAL,
                live::BRIDGE_METHODS,
            ))
            .with_console(Arc::new(live::LogConsole))
            .with_storage(Arc::clone(&storage) as Arc<dyn bmux_html::StorageHook>);
        Self {
            inner: Arc::new(WorkerInner {
                engine,
                documents: std::sync::Mutex::new(Vec::new()),
                config,
                storage,
                session: std::sync::Mutex::new(None),
                epoch: std::time::Instant::now(),
            }),
        }
    }

    /// The same engine under `config`, with no loaded documents.
    #[must_use]
    pub fn with_config(self, config: live::PageEngineConfig) -> Self {
        if self.inner.config == config {
            return self;
        }
        Self::with_engine_config(self.inner.engine.clone(), config)
    }

    /// Engine configuration.
    #[must_use]
    pub fn config(&self) -> &live::PageEngineConfig {
        &self.inner.config
    }

    /// The session whose page store keeps persisted page storage.
    pub fn set_session(&self, session: Option<bcode_session_models::SessionId>) {
        *self
            .inner
            .session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = session;
    }

    /// Document time of `at`.
    fn document_time(&self, at: std::time::Instant) -> std::time::Duration {
        at.saturating_duration_since(self.inner.epoch)
    }

    /// Wall time of document time `time`.
    fn wall_time(&self, time: std::time::Duration) -> std::time::Instant {
        self.inner.epoch + time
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
        let base = live::document_base(page);
        let session = *self
            .inner
            .session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(file) = live::storage_file(session, page) {
            self.inner.storage.register(&base, file);
        }
        let document = Arc::new(
            self.inner
                .engine
                .load(html, Some(&base), engine_policy(page, &self.inner.config))
                .map_err(|error| error.to_string())?,
        );
        let mut documents = self.documents();
        // Another worker may have loaded the same rendering meanwhile (a layout and a live
        // job): keep one document per rendering so input and layout see the same state.
        if let Some((_, existing)) = documents
            .iter()
            .find(|(cached, existing)| *cached == key && !existing.crashed())
        {
            return Ok(Arc::clone(existing));
        }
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
        if cancellation.is_cancelled() {
            return Err("cancelled".to_owned());
        }
        let document = self.document(page)?;
        let rendering = self.render_document(&document, width, dark, graphics, cancellation);
        if cancellation.is_cancelled() {
            return Err("cancelled".to_owned());
        }
        Ok(rendering)
    }

    /// Lay a loaded document out `width` cells wide and rasterize its islands when `graphics`
    /// (canvas islands are drawn again whenever their pixels changed).
    fn render_document(
        &self,
        document: &bmux_html::Document,
        width: u16,
        dark: bool,
        graphics: bool,
        cancellation: &PageCancellation,
    ) -> PageRendering {
        use bmux_html::models::{CellPixels, ColorScheme, IslandSource, PixelSize, Viewport};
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
                    break;
                }
                let size = bmux_html::bound_pixels(
                    PixelSize::new(
                        island.rect.width * u32::from(CellPixels::DEFAULT.width),
                        island.rect.height * u32::from(CellPixels::DEFAULT.height),
                    ),
                    self.inner.config.limits.island_max_px,
                );
                if let Ok(raster) = document.rasterize(island.id, size) {
                    rasters.insert(island.id, raster);
                }
            }
        }
        PageRendering {
            snapshot,
            rasters: Arc::new(rasters),
        }
    }
}

/// The engine policy of a page under `config`: scripts run when the page and `[page] js`
/// allow them; network access as the page allows (the host installs no network resolver, so
/// remote assets and external scripts stay unloaded); resource bounds from `[page.limits]`.
fn engine_policy(page: &PageRef, config: &live::PageEngineConfig) -> bmux_html::models::PagePolicy {
    use bcode_page_models::{NetworkPolicy, ScriptPolicy};
    bmux_html::models::PagePolicy {
        script: if config.scripts && page.policy.js == ScriptPolicy::On {
            bmux_html::models::ScriptPolicy::On
        } else {
            bmux_html::models::ScriptPolicy::Off
        },
        network: match &page.policy.network {
            NetworkPolicy::Deny => bmux_html::models::NetworkPolicy::Deny,
            NetworkPolicy::Allow { hosts } => bmux_html::models::NetworkPolicy::Allow {
                hosts: hosts.clone(),
            },
        },
        limits: config.limits,
    }
}

/// A page focused in the transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FocusedPage {
    unit: UnitKey,
    contribution_id: String,
    /// Focused link (index into the accepted snapshot's links).
    link: Option<u32>,
    /// Focused node of a live page (links, buttons and form controls).
    node: Option<bmux_html::models::NodeId>,
    /// The page takes its input ([`live::is_live`]); kept while its layout is being
    /// replaced.
    live: bool,
}

/// The open page panel.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PagePanel {
    unit: UnitKey,
    contribution_id: String,
    scroll_row: u32,
    link: Option<u32>,
    /// Focused node of a live page.
    node: Option<bmux_html::models::NodeId>,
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
    /// Live pages: input forwarding, ticks and bridge messages ([`live`]).
    live: live::LiveState,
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

    /// Handle a click at viewport cell `(column, row)` on a page region (block or link).
    /// A live page receives the click itself; on other pages a link click follows the link.
    /// Returns whether anything changed.
    pub(super) fn page_hit(
        &mut self,
        unit: &UnitKey,
        key: &str,
        (column, row): (u64, u64),
    ) -> bool {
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
        let contribution_id = contribution_id.to_owned();
        if self.page_is_live(unit, &contribution_id) {
            let keep = self.pages.focused.as_ref().is_some_and(|focused| {
                &focused.unit == unit && focused.contribution_id == contribution_id
            });
            if !keep {
                self.pages.focused = Some(FocusedPage {
                    unit: unit.clone(),
                    contribution_id: contribution_id.clone(),
                    link: None,
                    node: None,
                    live: true,
                });
                self.page_notice(
                    "Page focused; keys and clicks go to the page, tab moves focus, esc returns",
                );
            }
            if let Some((left, top)) = self.page_origin(unit, &contribution_id) {
                let col = i64::try_from(column).unwrap_or(i64::MAX) - left;
                let row = i64::try_from(row).unwrap_or(i64::MAX) - top;
                if let (Ok(col), Ok(row)) = (u32::try_from(col), u32::try_from(row)) {
                    self.queue_page_input(
                        unit,
                        &contribution_id,
                        bmux_html::models::InputEvent::Click {
                            point: bmux_html::models::CellPoint::new(col, row),
                        },
                    );
                }
            }
            self.invalidated = true;
            return true;
        }
        self.pages.focused = Some(FocusedPage {
            unit: unit.clone(),
            contribution_id,
            link,
            node: None,
            live: false,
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
            if focused.live || self.page_is_live(&focused.unit, &focused.contribution_id) {
                return Some(self.live_page_key(keymap, &focused, action, stroke));
            }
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
            let live = self.page_is_live(&unit, &contribution_id);
            self.pages.focused = Some(FocusedPage {
                unit: unit.clone(),
                contribution_id: contribution_id.clone(),
                link: None,
                node: None,
                live,
            });
            if live {
                let _ = self.step_page_focus(false);
            } else {
                let _ = self.step_link(false);
            }
            self.invalidated = true;
            return Some(TranscriptInputOutcome::Redraw);
        }
        None
    }

    /// Route a key to a focused live page: `esc` returns to the transcript, `tab` /
    /// `shift+tab` move the page's focus, page scroll keys keep scrolling the transcript, `o`
    /// and `p` open the page unless a text field has focus (then `esc` first, and `o` / `p`
    /// act on the transcript-focused unit), and every other key goes to the page.
    fn live_page_key(
        &mut self,
        keymap: &BmuxKeyMap,
        focused: &FocusedPage,
        action: Option<&str>,
        stroke: KeyStroke,
    ) -> TranscriptInputOutcome {
        let typing = self.page_focus_is_text_field(focused);
        match action {
            Some("tui.control.cancel") => {
                self.pages.focused = None;
                self.invalidated = true;
                return TranscriptInputOutcome::Redraw;
            }
            Some("tui.control.focus_next") => {
                let _ = self.step_page_focus(false);
                return TranscriptInputOutcome::Redraw;
            }
            Some("tui.control.focus_previous") => {
                let _ = self.step_page_focus(true);
                return TranscriptInputOutcome::Redraw;
            }
            _ => {}
        }
        if !typing && plain(stroke, 'o') {
            self.request_open(&focused.unit, &focused.contribution_id);
            return TranscriptInputOutcome::Consumed;
        }
        if !typing && plain(stroke, 'p') {
            self.open_panel(focused.unit.clone(), focused.contribution_id.clone());
            return TranscriptInputOutcome::Redraw;
        }
        if let Some(event) = live::dom_key(stroke) {
            self.queue_page_input(&focused.unit, &focused.contribution_id, event);
            return TranscriptInputOutcome::Consumed;
        }
        if super::focus::resolve_key(keymap, stroke, false)
            .is_some_and(|key| matches!(key, super::focus::TranscriptKey::Scroll(_)))
        {
            // Page keys the page has no use for keep scrolling the transcript.
            return TranscriptInputOutcome::Ignored;
        }
        TranscriptInputOutcome::Consumed
    }

    /// Whether the focused node of a live page is a text field (keys type into it).
    fn page_focus_is_text_field(&self, focused: &FocusedPage) -> bool {
        let Some(node) = focused.node else {
            return false;
        };
        self.page_parts(&focused.unit, &focused.contribution_id)
            .and_then(|(_, rendering)| rendering)
            .is_some_and(|rendering| {
                rendering.snapshot.focusables.iter().any(|focusable| {
                    focusable.node == node && focusable.role == bmux_html::models::FocusRole::Input
                })
            })
    }

    /// Move a focused live page's focus to its next (or previous) focus target and tell the
    /// document.
    fn step_page_focus(&mut self, backwards: bool) -> bool {
        let Some(focused) = self.pages.focused.clone() else {
            return false;
        };
        let Some((_, Some(rendering))) = self.page_parts(&focused.unit, &focused.contribution_id)
        else {
            return false;
        };
        let mut state = bmux_html_view::HtmlViewState {
            scroll_row: 0,
            focus: focused.node,
        };
        let node = state.focus_next(
            &rendering.snapshot,
            rendering.snapshot.rows.max(1),
            backwards,
        );
        self.mirror_page_focus(&focused.unit, &focused.contribution_id, node);
        self.queue_page_input(
            &focused.unit,
            &focused.contribution_id,
            bmux_html::models::InputEvent::Focus { node },
        );
        self.invalidated = true;
        true
    }

    /// Mirror the document focus of a live page into the host's focus highlight.
    fn mirror_page_focus(
        &mut self,
        unit: &UnitKey,
        contribution_id: &str,
        node: Option<bmux_html::models::NodeId>,
    ) {
        let link = node.and_then(|node| {
            self.page_parts(unit, contribution_id)
                .and_then(|(_, rendering)| rendering)
                .and_then(|rendering| {
                    rendering
                        .snapshot
                        .links
                        .iter()
                        .position(|link| link.node == node)
                        .and_then(|index| u32::try_from(index).ok())
                })
        });
        if let Some(focused) = self.pages.focused.as_mut()
            && &focused.unit == unit
            && focused.contribution_id == contribution_id
        {
            focused.node = node;
            focused.link = link;
            self.invalidated = true;
        }
        if let Some(panel) = self.pages.panel.as_mut()
            && &panel.unit == unit
            && panel.contribution_id == contribution_id
        {
            panel.link = link;
            panel.node = node;
            self.full_damage = true;
            self.invalidated = true;
        }
    }

    /// A paste while a live page (or its panel) is focused goes to the page as text.
    /// Returns whether the page took it.
    pub fn page_paste(&mut self, text: &str) -> bool {
        let target = self
            .pages
            .panel
            .as_ref()
            .map(|panel| (panel.unit.clone(), panel.contribution_id.clone()))
            .or_else(|| {
                self.pages
                    .focused
                    .as_ref()
                    .map(|focused| (focused.unit.clone(), focused.contribution_id.clone()))
            });
        let Some((unit, contribution_id)) = target else {
            return false;
        };
        if !self.page_is_live(&unit, &contribution_id) {
            return false;
        }
        self.queue_page_input(
            &unit,
            &contribution_id,
            bmux_html::models::InputEvent::Text {
                text: text.to_owned(),
            },
        );
        true
    }

    /// A click at `position` (terminal cells) on the page panel: a live page receives it, a
    /// link of another page is followed. Returns whether anything changed.
    pub(super) fn page_panel_click(&mut self, position: Point) -> bool {
        let Some(panel) = self.pages.panel.clone() else {
            return false;
        };
        let Some(area) = panel.area else {
            return false;
        };
        if position.y <= area.y || !area.contains(position) {
            return false;
        }
        let point = bmux_html::models::CellPoint::new(
            u32::from(position.x - area.x),
            u32::from(position.y - area.y - 1) + panel.scroll_row,
        );
        if self.page_is_live(&panel.unit, &panel.contribution_id) {
            self.queue_page_input(
                &panel.unit,
                &panel.contribution_id,
                bmux_html::models::InputEvent::Click { point },
            );
            return true;
        }
        let href = self
            .page_parts(&panel.unit, &panel.contribution_id)
            .and_then(|(_, rendering)| rendering)
            .and_then(|rendering| {
                rendering
                    .snapshot
                    .links
                    .iter()
                    .find(|link| link.rects.iter().any(|rect| rect.contains(point)))
                    .map(|link| link.href.clone())
            });
        if let Some(href) = href {
            self.follow_link(&href);
            return true;
        }
        false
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
        let node = self.pages.focused.as_ref().and_then(|focused| focused.node);
        self.pages.panel = Some(PagePanel {
            unit,
            contribution_id,
            scroll_row: 0,
            link,
            node,
            area: None,
        });
        self.full_damage = true;
        self.invalidated = true;
    }

    /// Move the panel's focus (links, and on live pages buttons and fields too); returns the
    /// new scroll row and focused link.
    fn panel_focus_step(
        &mut self,
        panel: &PagePanel,
        rendering: &PageRendering,
        rows: u32,
        backwards: bool,
        live: bool,
    ) -> (u32, Option<u32>) {
        let mut state = bmux_html_view::HtmlViewState {
            scroll_row: panel.scroll_row,
            focus: panel.node.or_else(|| {
                panel
                    .link
                    .and_then(|link| rendering.snapshot.links.get(link as usize))
                    .map(|link| link.node)
            }),
        };
        let node = state.focus_next(&rendering.snapshot, rows, backwards);
        if live {
            if let Some(open) = self.pages.panel.as_mut() {
                open.node = node;
            }
            self.queue_page_input(
                &panel.unit,
                &panel.contribution_id,
                bmux_html::models::InputEvent::Focus { node },
            );
        }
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

    fn panel_key(&mut self, action: Option<&str>, stroke: KeyStroke) -> TranscriptInputOutcome {
        let Some(panel) = self.pages.panel.clone() else {
            return TranscriptInputOutcome::Ignored;
        };
        let live = self.page_is_live(&panel.unit, &panel.contribution_id);
        let typing = live
            && self.page_focus_is_text_field(&FocusedPage {
                unit: panel.unit.clone(),
                contribution_id: panel.contribution_id.clone(),
                link: None,
                node: panel.node,
                live: true,
            });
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
                self.panel_focus_step(
                    &panel,
                    rendering,
                    rows,
                    step == "tui.control.focus_previous",
                    live,
                )
            }
            Some("tui.control.submit") if live && panel.link.is_none() => {
                if let Some(event) = live::dom_key(stroke) {
                    self.queue_page_input(&panel.unit, &panel.contribution_id, event);
                }
                return TranscriptInputOutcome::Consumed;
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
            _ if plain(stroke, 'o') && !typing => {
                self.request_open(&panel.unit, &panel.contribution_id);
                return TranscriptInputOutcome::Consumed;
            }
            _ => {
                if live && let Some(event) = live::dom_key(stroke) {
                    self.queue_page_input(&panel.unit, &panel.contribution_id, event);
                }
                return TranscriptInputOutcome::Consumed;
            }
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
        // A unit whose layout is being replaced (a live page changed) keeps its page.
        let alive = |host: &Self, unit: &UnitKey, id: &str| {
            host.page_parts(unit, id).is_some()
                || (host.engine.units().contains(unit)
                    && host.engine.layouts().current(unit).is_none())
        };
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
        if focused.link.is_none()
            && let Some(node) = focused.node
        {
            // A focused button or form control of a live page: reverse its painted cells.
            let rect = self
                .page_parts(&focused.unit, &focused.contribution_id)
                .and_then(|(_, rendering)| rendering)
                .and_then(|rendering| {
                    rendering
                        .snapshot
                        .focusables
                        .iter()
                        .find(|focusable| focusable.node == node)
                        .map(|focusable| focusable.rect)
                });
            if let (Some(rect), Some((left, top))) = (
                rect,
                self.page_origin(&focused.unit, &focused.contribution_id),
            ) {
                cx.restyle(
                    LocalRect::new(
                        i32::try_from(left + i64::from(rect.col)).unwrap_or(i32::MAX),
                        top + i64::from(rect.row),
                        u16::try_from(rect.width).unwrap_or(u16::MAX),
                        u16::try_from(rect.height).unwrap_or(u16::MAX),
                    ),
                    Style::new().add_modifier(Modifier::REVERSED),
                );
            }
            return;
        }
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
            focus: panel.node.or_else(|| {
                panel
                    .link
                    .and_then(|link| rendering.snapshot.links.get(link as usize))
                    .map(|link| link.node)
            }),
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

pub mod live;

#[cfg(test)]
mod tests;

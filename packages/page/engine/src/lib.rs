#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Runs agent-authored HTML pages for Bcode's terminal hosts: the transcript, the guide panel
//! of a review and plugin page surfaces all lay pages out, run their scripts and take their
//! input through this crate, so every place a page shows behaves the same.
//!
//! * **Layout.** [`PageLayoutWorker`] loads a page into a `bmux_html` document (cached per
//!   page rendering, bounded), lays it out at a width with a light or dark color scheme and
//!   rasterizes its image islands when the terminal shows images. It blocks: call it off the
//!   draw path. Engine panics are caught by the engine and reported as error snapshots; the
//!   worker keeps their messages out of the terminal.
//! * **Diagrams.** A page's Mermaid blocks are drawn natively by `bmux_mermaid` before it
//!   loads ([`diagrams`]): as SVG with graphics, as a box-drawing text grid without, cached by
//!   content. No script or JS engine is involved.
//! * **Libraries.** Fetched scripts and stylesheets a page references by digest load through
//!   [`libraries::PageLibraries`] (the host's [`libraries::LibraryReader`], verified, cached
//!   for the process within a memory budget) before the page loads.
//! * **Policy.** A page's own policy and `[page]` configuration decide whether its scripts run
//!   ([`PageEngineConfig`]); the terminal installs no network resolver.
//! * **Streaming pages.** A page still being written lays out through
//!   [`PageLayoutWorker::layout_streaming`]: one reconciled document per stream, no scripts, no
//!   network ([`streaming`]).
//! * **Live pages.** [`live`] holds the engine hooks (the `bcode` bridge, console, storage),
//!   live jobs (input, ticks, activations, re-layout) and a [`live::LiveScheduler`] that keeps
//!   one bounded job running at a time for a host.
//!
//! Hosts own where a page is shown, which page has focus and what an activation means there;
//! this crate owns how pages run.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use bcode_page_models::PageRef;

pub mod diagrams;
pub mod libraries;
pub mod live;
pub mod streaming;

pub use live::PageEngineConfig;
pub use streaming::StreamingLayout;

/// Most loaded page documents kept for re-layout at other widths.
pub const MAX_CACHED_DOCUMENTS: usize = 8;
/// Most image islands rasterized for one layout.
pub const MAX_ISLANDS_PER_LAYOUT: usize = 32;
/// Rows the engine is told the viewport has (a layout's height is the document's own).
pub const VIEWPORT_ROWS: u16 = 48;

/// A laid-out page: its layout snapshot and rasterized islands.
pub use bmux_html_models::Rendering as PageRendering;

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
    /// Loaded documents by render key, with their document base.
    documents: Mutex<Vec<(String, String, Arc<bmux_html::Document>)>>,
    libraries: Arc<libraries::PageLibraries>,
    diagrams: Arc<diagrams::DiagramRenderer>,
    config: PageEngineConfig,
    storage: Arc<live::PageStorage>,
    session: Mutex<Option<bcode_session_models::SessionId>>,
    /// The host theme's palette: pages without their own styles get the base stylesheet.
    palette: Mutex<Option<bcode_page::style::PagePalette>>,
    /// Origin of document time (ticks and wakes).
    epoch: Instant,
    /// Documents of pages still being written, by stream key.
    streams: streaming::Streams,
}

/// Lays pages out and runs them with the `bmux_html` engine, blocking the caller.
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
    /// The built-in engine (the owned native engine, with scripts and canvases), when this build
    /// includes it (the `html-pages` feature).
    #[must_use]
    #[cfg_attr(
        not(any(feature = "html-pages", feature = "html-pages-quickjs")),
        expect(
            clippy::missing_const_for_fn,
            reason = "builds with the html-pages feature construct an engine"
        )
    )]
    pub fn builtin() -> Option<Self> {
        #[cfg(any(feature = "html-pages", feature = "html-pages-quickjs"))]
        {
            Some(Self::with_engine(bmux_html::HtmlEngine::native()))
        }
        #[cfg(not(any(feature = "html-pages", feature = "html-pages-quickjs")))]
        {
            None
        }
    }

    /// Whether this build includes the built-in engine.
    #[must_use]
    pub const fn builtin_available() -> bool {
        cfg!(any(feature = "html-pages", feature = "html-pages-quickjs"))
    }

    /// A worker over `engine` (tests use the simulator backend).
    #[must_use]
    pub fn with_engine(engine: bmux_html::HtmlEngine) -> Self {
        Self::with_engine_config(engine, PageEngineConfig::default())
    }

    /// A worker over `engine` under `config` (`[page] js` and `[page.limits]`). Every document
    /// gets the `bcode` bridge object, logs its console and persists `localStorage` when its
    /// policy asks for it ([`live`]).
    #[must_use]
    pub fn with_engine_config(engine: bmux_html::HtmlEngine, config: PageEngineConfig) -> Self {
        install_panic_hook();
        let storage = Arc::new(live::PageStorage::new(config.limits.storage_bytes));
        let libraries = Arc::new(libraries::PageLibraries::new(config.max_library_bytes));
        let engine = engine
            .with_resolver(Arc::clone(&libraries) as Arc<dyn bmux_html::AssetResolver>)
            .with_bridge(bmux_html::BridgeConfig::new(
                live::BRIDGE_GLOBAL,
                live::BRIDGE_METHODS,
            ))
            .with_console(Arc::new(live::LogConsole))
            .with_storage(Arc::clone(&storage) as Arc<dyn bmux_html::StorageHook>);
        let diagrams = Arc::new(diagrams::DiagramRenderer::new());
        Self {
            inner: Arc::new(WorkerInner {
                engine,
                documents: Mutex::new(Vec::new()),
                libraries,
                diagrams,
                config,
                storage,
                session: Mutex::new(None),
                palette: Mutex::new(None),
                epoch: Instant::now(),
                streams: streaming::Streams::default(),
            }),
        }
    }

    /// This worker unchanged when it already runs under `config`; otherwise a new one over
    /// the same engine with the same library reader and palette, but no session, loaded
    /// documents or streams.
    #[must_use]
    pub fn with_config(self, config: PageEngineConfig) -> Self {
        if self.inner.config == config {
            return self;
        }
        let worker = Self::with_engine_config(self.inner.engine.clone(), config);
        worker
            .inner
            .libraries
            .set_reader(self.inner.libraries.reader());
        worker.set_palette(
            self.inner
                .palette
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        );
        worker
    }

    /// Whether a reader of page libraries is installed.
    #[must_use]
    pub fn has_library_reader(&self) -> bool {
        self.inner.libraries.reader().is_some()
    }

    /// Install the host's reader of page libraries (session artifact references).
    pub fn set_library_reader(&self, reader: Option<Arc<dyn libraries::LibraryReader>>) {
        self.inner.libraries.set_reader(reader);
    }

    /// `page` with its libraries inlined: the self-contained form a browser view or an export
    /// needs. Reads libraries like a layout does; call it off the draw path.
    ///
    /// # Errors
    ///
    /// Returns an error when a library cannot be loaded ([`libraries::PageLibraries::load`]).
    pub fn self_contained(&self, page: &PageRef) -> Result<PageRef, String> {
        if page.libraries.is_empty() {
            return Ok(page.clone());
        }
        let loaded = self.inner.libraries.load(self.session(), page)?;
        let bytes = loaded
            .into_iter()
            .map(|(path, (content_type, bytes))| (path, (content_type, bytes.to_vec())))
            .collect();
        Ok(bcode_page::inline_libraries(page, &bytes))
    }

    fn session(&self) -> Option<bcode_session_models::SessionId> {
        *self
            .inner
            .session
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Engine configuration.
    #[must_use]
    pub fn config(&self) -> &PageEngineConfig {
        &self.inner.config
    }

    /// The session whose page store keeps persisted page storage and whose artifacts serve
    /// page libraries. Documents already loaded keep the storage they were loaded with.
    pub fn set_session(&self, session: Option<bcode_session_models::SessionId>) {
        *self
            .inner
            .session
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = session;
    }

    /// Document time of `at`.
    fn document_time(&self, at: Instant) -> Duration {
        at.saturating_duration_since(self.inner.epoch)
    }

    /// Wall time of document time `time`.
    fn wall_time(&self, time: Duration) -> Instant {
        self.inner.epoch + time
    }

    fn documents(&self) -> MutexGuard<'_, Vec<(String, String, Arc<bmux_html::Document>)>> {
        self.inner
            .documents
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn cached(&self, key: &str) -> Option<Arc<bmux_html::Document>> {
        let mut documents = self.documents();
        let index = documents.iter().position(|(cached, _, _)| cached == key)?;
        let entry = documents.remove(index);
        if entry.2.crashed() {
            return None;
        }
        let document = Arc::clone(&entry.2);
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
        let session = self.session();
        if let Some(file) = live::storage_file(session, page) {
            self.inner.storage.register(&base, file);
        }
        // Libraries are read and verified before the document loads, so its scripts and
        // stylesheets resolve from memory.
        let libraries = self.inner.libraries.load(session, page)?;
        self.inner.libraries.register(&base, &libraries);
        let document = Arc::new(
            self.inner
                .engine
                .load(html, Some(&base), engine_policy(page, &self.inner.config))
                .map_err(|error| error.to_string())?,
        );
        let mut documents = self.documents();
        // Another worker may have loaded the same rendering meanwhile (a layout and a live
        // job): keep one document per rendering so input and layout see the same state.
        if let Some((_, _, existing)) = documents
            .iter()
            .find(|(cached, _, existing)| *cached == key && !existing.crashed())
        {
            return Ok(Arc::clone(existing));
        }
        documents.push((key, base, Arc::clone(&document)));
        while documents.len() > MAX_CACHED_DOCUMENTS {
            let (_, evicted, _) = documents.remove(0);
            if !documents.iter().any(|(_, base, _)| *base == evicted) {
                self.inner.libraries.unregister(&evicted);
            }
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
        self.layout_window(page, width, None, (dark, graphics), cancellation)
    }

    /// [`Self::layout`] for a host that shows the page's document rows `window` (`None`:
    /// all of them): the engine paints and lists those rows with a margin
    /// (`snapshot.root_rows`), and a first layout at a new width may stop below them
    /// (`snapshot.pending`: the next layout or live tick finishes it). Lay out again with a
    /// new window when the view leaves the listed rows.
    ///
    /// # Errors
    ///
    /// Returns an error when the request was cancelled or the page cannot be loaded.
    /// Layout failures and engine crashes return an error snapshot instead.
    pub fn layout_window(
        &self,
        page: &PageRef,
        width: u16,
        window: Option<std::ops::Range<u32>>,
        (dark, graphics): (bool, bool),
        cancellation: &PageCancellation,
    ) -> Result<PageRendering, String> {
        if cancellation.is_cancelled() {
            return Err("cancelled".to_owned());
        }
        let page = self.prepared(page, dark, graphics);
        let document = self.document(&page)?;
        // Documents are shared between workers: every layout says which rows it wants.
        document
            .set_root_window(window)
            .map_err(|error| error.to_string())?;
        let rendering = self.render_document(&document, width, dark, graphics, cancellation);
        if cancellation.is_cancelled() {
            return Err("cancelled".to_owned());
        }
        Ok(rendering)
    }

    /// Style pages that bring no styles of their own with the base stylesheet in `palette`
    /// (the host theme's colors), from now on; `None` lays them out as written.
    pub fn set_palette(&self, palette: Option<bcode_page::style::PagePalette>) {
        *self
            .inner
            .palette
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = palette;
    }

    /// `page` as it is laid out: without styles of its own, with the base stylesheet in the
    /// host's palette ([`Self::set_palette`]); its diagram blocks drawn natively
    /// ([`diagrams`]): as SVG with graphics, as box-drawing text without.
    #[must_use]
    pub fn prepared(&self, page: &PageRef, dark: bool, graphics: bool) -> Arc<PageRef> {
        let palette = self
            .inner
            .palette
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let page = match (palette, page.html.as_deref()) {
            (Some(palette), Some(html)) if !bcode_page::style::has_own_css(html) => {
                let styled = bcode_page::style::apply(html, &palette);
                let mut page = page.clone();
                page.html_digest = bcode_page::sha256_hex(styled.as_bytes());
                page.html = Some(styled);
                Arc::new(page)
            }
            _ => Arc::new(page.clone()),
        };
        self.inner.diagrams.expand(&page, dark, graphics)
    }

    /// The renderer of diagram blocks, shared with this worker.
    ///
    /// A shared handle rather than a borrow: `bmux_html` built with no backend feature
    /// (`native` or `simulator`, which this crate leaves to its dependents) has an uninhabited
    /// `HtmlEngine`, so a function returning `&DiagramRenderer` there returns a reference to an
    /// uninhabited type (`clippy::uninhabited_references`).
    #[must_use]
    pub fn diagrams(&self) -> Arc<diagrams::DiagramRenderer> {
        Arc::clone(&self.inner.diagrams)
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
        self.render_with(
            |viewport| document.layout(viewport),
            |island, size| document.rasterize(island, size),
            (width, dark, graphics),
            cancellation,
        )
    }

    /// Lay a document out through `layout` `width` cells wide and rasterize its islands
    /// through `rasterize` when `graphics`.
    fn render_with(
        &self,
        layout: impl FnOnce(bmux_html::models::Viewport) -> Arc<bmux_html::models::LayoutSnapshot>,
        rasterize: impl Fn(
            bmux_html::models::IslandId,
            bmux_html::models::PixelSize,
        )
            -> Result<bmux_html::models::RasterImage, bmux_html::models::HtmlError>,
        (width, dark, graphics): (u16, bool, bool),
        cancellation: &PageCancellation,
    ) -> PageRendering {
        use bmux_html::models::{CellPixels, ColorScheme, IslandSource, PixelSize, Viewport};
        let scheme = if dark {
            ColorScheme::Dark
        } else {
            ColorScheme::Light
        };
        let snapshot = layout(
            Viewport::new(width.max(1), VIEWPORT_ROWS)
                .with_color_scheme(scheme)
                .with_cell_px(CellPixels::DEFAULT),
        );
        let mut rasters = BTreeMap::new();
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
                if let Ok(raster) = rasterize(island.id, size) {
                    rasters.insert(island.id, raster);
                }
            }
        }
        PageRendering {
            snapshot,
            rasters: Arc::new(rasters),
        }
    }

    /// Lay out the page of stream `key` from `html`, the sanitized source written so far,
    /// `width` cells wide, waiting so layouts of the stream start at least `interval` apart.
    ///
    /// The stream keeps one document from its first layout to [`Self::finalize_streaming`],
    /// unless it is dropped as the least recently used
    /// ([`streaming::MAX_STREAMING_DOCUMENTS`]);
    /// each layout reconciles it with the new source. The page runs no scripts, loads nothing
    /// and shows its diagram blocks as placeholders; without styles of its own it gets the
    /// base stylesheet like a complete page ([`Self::prepared`]). Call it off the draw path:
    /// it blocks while an earlier layout of the stream runs, and may then wait up to
    /// `interval`.
    ///
    /// # Errors
    ///
    /// Returns an error when the request was cancelled or the stream's document cannot be
    /// created or updated. Layout failures and engine crashes return an error snapshot.
    pub fn layout_streaming(
        &self,
        key: &str,
        html: &str,
        (width, dark, graphics): (u16, bool, bool),
        interval: Duration,
        cancellation: &PageCancellation,
    ) -> Result<StreamingLayout, String> {
        if cancellation.is_cancelled() {
            return Err("cancelled".to_owned());
        }
        let streams = &self.inner.streams;
        let (number, document, job) = streams.request(key, || {
            self.inner
                .engine
                .load_streaming(
                    Some(&streaming::stream_base(key)),
                    streaming::stream_policy(self.inner.config.limits),
                )
                .map_err(|error| error.to_string())
        })?;
        let _job = job.lock().unwrap_or_else(PoisonError::into_inner);
        if !streams.is_latest(key, number) {
            return Ok(StreamingLayout::Superseded);
        }
        let wait = streams.wait(key, interval);
        if !wait.is_zero() {
            std::thread::sleep(wait);
            if !streams.is_latest(key, number) {
                return Ok(StreamingLayout::Superseded);
            }
        }
        if cancellation.is_cancelled() {
            return Err("cancelled".to_owned());
        }
        streams.started(key);
        document
            .update(&self.streaming_source(html))
            .map_err(|error| error.to_string())?;
        let rendering = self.render_with(
            |viewport| document.layout(viewport),
            |island, size| document.rasterize(island, size),
            (width, dark, graphics),
            cancellation,
        );
        if cancellation.is_cancelled() {
            return Err("cancelled".to_owned());
        }
        Ok(StreamingLayout::Laid(rendering))
    }

    /// The source a streaming page lays out: with the base stylesheet when it has no styles
    /// of its own, and its diagram blocks as placeholders.
    fn streaming_source(&self, html: &str) -> String {
        let palette = self
            .inner
            .palette
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let html = match palette {
            Some(palette) if !bcode_page::style::has_own_css(html) => {
                bcode_page::style::apply(html, &palette)
            }
            _ => html.to_owned(),
        };
        bcode_page::diagrams::placeholders(&html)
    }

    /// Drop the document of stream `key` (its page is complete, or was abandoned). Returns
    /// whether the stream existed.
    #[must_use = "whether the stream existed"]
    pub fn finalize_streaming(&self, key: &str) -> bool {
        self.inner.streams.remove(key)
    }

    /// Number of streaming documents kept.
    #[must_use]
    pub fn streaming_documents(&self) -> usize {
        self.inner.streams.len()
    }
}

/// The engine policy of a page under `config`.
///
/// Scripts run when the page and `[page] js` allow them; network access is as the page allows
/// (the host installs no network resolver, so remote assets and external scripts stay
/// unloaded); resource bounds come from `[page.limits]`.
#[must_use]
pub fn engine_policy(page: &PageRef, config: &PageEngineConfig) -> bmux_html::models::PagePolicy {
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

//! HTML section bodies in the guide panel.
//!
//! A section written as HTML is rendered to plain HTML once per model build
//! ([`bcode_code_review::guide::html::render`]: citations become `bcode://cite` links carrying
//! their badges, file references `bcode://open` links, parts anchored `<section>`s) and keyed by
//! its section and content. [`GuideHtml`] lays it out with the `bmux_html` engine on a blocking
//! task, never while drawing, and keeps the snapshots bounded per key, width and color scheme.
//! The panel paints a snapshot with `bmux_html_view` and resolves clicks against the same
//! snapshot's link regions, so painting and hit testing agree. Until a snapshot for the panel's
//! width arrives the body keeps the rows of its last snapshot (or one row) and says it is laying
//! out; builds without page rendering show the body's text.

use bcode_code_review::guide::html::{CiteLinks, cite_of_href, file_of_href};
use bmux_html_models::{CellPoint, LayoutSnapshot};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

/// Snapshots kept at most.
pub const MAX_CACHED_SNAPSHOTS: usize = 12;
/// Rows the engine is told the viewport has (layout height is the document's own).
const VIEWPORT_ROWS: u16 = 48;

/// An HTML section body as the panel shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HtmlBody {
    /// Stable identity of the rendering: the section and the digest of [`Self::html`].
    pub key: String,
    /// The rendered HTML.
    pub html: Arc<str>,
    /// The part to scroll to (a part entry's `<bc-section>` id).
    pub anchor: Option<String>,
    /// The body's text, shown where it cannot be laid out.
    pub text: Arc<str>,
}

impl HtmlBody {
    /// The panel's rendering of the stored HTML `body` of section `section`, its citations
    /// shown by `badge`.
    #[must_use]
    pub fn new(
        section: &str,
        body: &str,
        badge: &dyn Fn(&str) -> Option<bcode_code_review::guide::html::CiteBadge>,
        anchor: Option<String>,
    ) -> Self {
        let html = bcode_code_review::guide::html::render(body, badge, CiteLinks::Bcode);
        let digest = bcode_page::sha256_hex(html.as_bytes());
        let text = bcode_page::html::document_text(&html).text;
        Self {
            key: format!("{section}@{}", digest.get(..16).unwrap_or(&digest)),
            html: Arc::from(html),
            anchor,
            text: Arc::from(text),
        }
    }
}

/// What a link of a laid-out body does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BodyLink {
    /// Show this citation.
    Citation(String),
    /// Open this file (at this line).
    File(String, Option<u32>),
    /// Open this web address.
    Web(String),
}

/// What the link under document cell `point` of `snapshot` does, if any.
#[must_use]
pub fn link_at(snapshot: &LayoutSnapshot, point: CellPoint) -> Option<BodyLink> {
    let link = snapshot
        .links
        .iter()
        .find(|link| link.rects.iter().any(|rect| rect.contains(point)))?;
    link_target(&link.href)
}

/// What a link `href` does: citations and files of the review, and web addresses.
#[must_use]
pub fn link_target(href: &str) -> Option<BodyLink> {
    if let Some(id) = cite_of_href(href) {
        return Some(BodyLink::Citation(id));
    }
    if let Some((file, line)) = file_of_href(href) {
        return Some(BodyLink::File(file, line));
    }
    let lower = href.trim().to_ascii_lowercase();
    (lower.starts_with("https://") || lower.starts_with("http://"))
        .then(|| BodyLink::Web(href.trim().to_owned()))
}

/// The snapshot row a part anchor starts at.
#[must_use]
pub fn anchor_row(snapshot: &LayoutSnapshot, anchor: &str) -> Option<u32> {
    snapshot
        .anchors
        .iter()
        .find(|found| found.name == anchor)
        .map(|found| found.rect.row)
}

/// One layout of a body.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct RenderKey {
    body: String,
    width: u16,
    dark: bool,
}

/// What the panel can show of a body at a width.
#[derive(Debug, Clone)]
pub enum Shown {
    /// The body laid out at that width.
    Ready(Arc<LayoutSnapshot>),
    /// Laying out: the rows to keep meanwhile.
    Pending {
        /// Rows of the body's last snapshot, or one.
        rows: u32,
    },
    /// This build cannot lay HTML out: show the text.
    Unavailable,
}

#[derive(Default)]
struct Cache {
    done: Vec<(RenderKey, Arc<LayoutSnapshot>)>,
    pending: BTreeSet<RenderKey>,
    /// Rows of each body's last snapshot, so a resize keeps its height while it lays out.
    rows: BTreeMap<String, u32>,
}

struct Inner {
    engine: Option<bmux_html::HtmlEngine>,
    cache: Mutex<Cache>,
    generation: AtomicU64,
}

/// Lays guide HTML bodies out off the draw path and keeps the snapshots.
#[derive(Clone)]
pub struct GuideHtml {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for GuideHtml {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuideHtml")
            .field("available", &self.available())
            .finish_non_exhaustive()
    }
}

impl Default for GuideHtml {
    fn default() -> Self {
        Self::new()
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
            if !html_worker {
                previous(info);
            }
        }));
    });
}

impl GuideHtml {
    /// The built-in engine, when this build includes page rendering (tests use the simulator).
    #[must_use]
    pub fn new() -> Self {
        #[cfg(feature = "html-pages")]
        let engine = Some(bmux_html::HtmlEngine::blitz());
        #[cfg(all(test, not(feature = "html-pages")))]
        let engine = Some(bmux_html::HtmlEngine::simulator());
        #[cfg(not(any(feature = "html-pages", test)))]
        let engine = None;
        Self::with(engine)
    }

    /// Layouts with `engine` (`None`: bodies show their text).
    #[must_use]
    pub fn with(engine: Option<bmux_html::HtmlEngine>) -> Self {
        if engine.is_some() {
            install_panic_hook();
        }
        Self {
            inner: Arc::new(Inner {
                engine,
                cache: Mutex::new(Cache::default()),
                generation: AtomicU64::new(0),
            }),
        }
    }

    /// Whether bodies can be laid out.
    #[must_use]
    pub fn available(&self) -> bool {
        self.inner.engine.is_some()
    }

    /// Changes whenever a layout lands.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.inner.generation.load(Ordering::SeqCst)
    }

    fn cache(&self) -> std::sync::MutexGuard<'_, Cache> {
        self.inner
            .cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// `body` laid out `width` cells wide (`dark`: the dark color scheme), or what to show
    /// meanwhile. A layout not done or under way is started with `spawn`, which runs it off
    /// the draw path.
    pub fn shown(
        &self,
        body: &HtmlBody,
        width: u16,
        dark: bool,
        spawn: &dyn Fn(Box<dyn FnOnce() + Send>),
    ) -> Shown {
        let Some(engine) = self.inner.engine.clone() else {
            return Shown::Unavailable;
        };
        let key = RenderKey {
            body: body.key.clone(),
            width,
            dark,
        };
        if let Some(snapshot) = self.done(&key) {
            return Shown::Ready(snapshot);
        }
        let mut cache = self.cache();
        let rows = cache.rows.get(&body.key).copied().unwrap_or(1).max(1);
        if cache.pending.insert(key.clone()) {
            drop(cache);
            let html = Arc::clone(&body.html);
            let inner = Arc::clone(&self.inner);
            let wanted = key.clone();
            spawn(Box::new(move || {
                let snapshot = layout(&engine, &html, width, dark);
                let mut cache = inner.cache.lock().unwrap_or_else(PoisonError::into_inner);
                cache.pending.remove(&key);
                cache.rows.insert(key.body.clone(), snapshot.rows);
                while cache.rows.len() > MAX_CACHED_SNAPSHOTS * 4 {
                    cache.rows.pop_first();
                }
                cache.done.push((key, snapshot));
                while cache.done.len() > MAX_CACHED_SNAPSHOTS {
                    cache.done.remove(0);
                }
                drop(cache);
                inner.generation.fetch_add(1, Ordering::SeqCst);
            }));
            // A runner that lays out at once has the snapshot already.
            if let Some(snapshot) = self.done(&wanted) {
                return Shown::Ready(snapshot);
            }
        }
        Shown::Pending { rows }
    }

    /// The snapshot laid out for `key`, made the most recently used.
    fn done(&self, key: &RenderKey) -> Option<Arc<LayoutSnapshot>> {
        let mut cache = self.cache();
        let position = cache.done.iter().position(|(done, _)| done == key)?;
        let entry = cache.done.remove(position);
        let snapshot = Arc::clone(&entry.1);
        cache.done.push(entry);
        drop(cache);
        Some(snapshot)
    }
}

/// `html` laid out `width` cells wide; failures are error snapshots.
fn layout(
    engine: &bmux_html::HtmlEngine,
    html: &str,
    width: u16,
    dark: bool,
) -> Arc<LayoutSnapshot> {
    use bmux_html_models::{
        CellPixels, ColorScheme, NetworkPolicy, PagePolicy, ResourceLimits, ScriptPolicy, Viewport,
    };
    let policy = PagePolicy {
        script: ScriptPolicy::Off,
        network: NetworkPolicy::Deny,
        limits: ResourceLimits::default(),
    };
    match engine.load(html, None, policy) {
        Ok(document) => document.layout(
            Viewport::new(width.max(1), VIEWPORT_ROWS)
                .with_color_scheme(if dark {
                    ColorScheme::Dark
                } else {
                    ColorScheme::Light
                })
                .with_cell_px(CellPixels::DEFAULT),
        ),
        Err(error) => Arc::new(LayoutSnapshot::from_error(error)),
    }
}

#[cfg(test)]
mod tests;

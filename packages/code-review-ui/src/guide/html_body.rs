//! HTML section bodies in the guide panel.
//!
//! A section written as HTML is rendered to plain HTML once per model build
//! ([`bcode_code_review::guide::html::render`]: citations become `bcode://cite` links carrying
//! their badges, file references `bcode://open` links, parts anchored `<section>`s) and keyed by
//! its section and content. Each body is a page ([`HtmlBody::page`]) run by the shared page
//! engine ([`bcode_page_engine`]), the same one transcript pages use:
//!
//! * **Layout.** [`GuideHtml`] lays a body out on the host's blocking tasks, never while
//!   drawing, rasterizes its images, SVG and canvases when the terminal shows images, and keeps
//!   the renderings bounded per body, width and color scheme. The panel paints a rendering with
//!   `bmux_html_view` and resolves clicks against the same snapshot, so painting and hit testing
//!   agree. Until a rendering for the panel's width arrives the body keeps the rows of its last
//!   one (or one row) and says it is laying out; builds without page rendering show the body's
//!   text.
//! * **Scripts and input.** Bodies run their scripts under the page policy and `[page]`
//!   configuration ([`configure`]). A body with scripts, buttons or form fields takes its input
//!   once clicked: clicks, keys and focus moves go to its document as one bounded job at a time
//!   ([`bcode_page_engine::live::LiveScheduler`]), visible scripted bodies tick on their own
//!   timers, and new renderings replace the shown one.
//! * **Activations.** What the user's input activates in a body ([`GuideActivation`]) is acted
//!   on by the guide: citations drive the diff, file links open the file, web links open in the
//!   browser, and `bcode.send` / form submissions become a message to the review assistant.
//!   Activations scripts request on their own are reported and dropped.

use bcode_code_review::guide::html::{CiteLinks, cite_of_href, file_of_href};
use bcode_page_engine::live::{
    ActivationEffect, LiveScheduler, LiveSlot, MAX_MESSAGES_PER_JOB, PageEngineConfig, PageMessage,
    SlotLookup, activation_effect, earliest, is_live,
};
use bcode_page_engine::{PageCancellation, PageLayoutWorker, PageRendering};
use bcode_page_models::{PageId, PagePolicy, PageRef};
use bmux_html_models::{CellPoint, FocusRole, InputEvent, LayoutSnapshot, NodeId};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};

/// Renderings kept at most.
pub const MAX_CACHED_SNAPSHOTS: usize = 12;
/// Body pages remembered at most (live input finds its body's page here).
const MAX_PAGES: usize = 32;
/// Activations kept for the guide at most.
const MAX_ACTIVATIONS: usize = 32;

/// `[page]` configuration guide bodies run under.
static ENGINE_CONFIG: RwLock<Option<PageEngineConfig>> = RwLock::new(None);
/// Whether the terminal shows images.
static GRAPHICS: AtomicBool = AtomicBool::new(false);

/// Run guide bodies under `[page]` configuration `page` from now on.
pub fn configure(page: &bcode_config::PageConfig) {
    *ENGINE_CONFIG
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(PageEngineConfig::of(page));
}

/// Whether the terminal shows images: bodies then rasterize their image, SVG and canvas
/// islands; otherwise those show their alt text.
pub fn set_graphics(graphics: bool) {
    GRAPHICS.store(graphics, Ordering::SeqCst);
}

/// Whether bodies are drawn with terminal images.
#[must_use]
pub fn graphics() -> bool {
    GRAPHICS.load(Ordering::SeqCst)
}

/// Whether `[page] js` lets guide sections run scripts (in the panel and in the browser).
#[must_use]
pub fn scripts_enabled() -> bool {
    engine_config().scripts
}

fn engine_config() -> PageEngineConfig {
    ENGINE_CONFIG
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .unwrap_or_default()
}

/// The colors and roles of `theme` for agent HTML: the guide's base stylesheet and diagram theme.
///
/// See [`bcode_page::style`]. Colors the theme leaves to the terminal fall back to a neutral
/// palette of the same lightness; text keeps the terminal's foreground.
#[must_use]
pub fn palette(theme: &crate::theme::ReviewTheme, dark: bool) -> bcode_page::style::PagePalette {
    use bcode_page::style::{PagePalette, Rgb};
    use bmux_tui::style::{Color, Style};
    let fallback = if dark {
        PagePalette::dark()
    } else {
        PagePalette::light()
    };
    let rgb = |color: Option<Color>| match color {
        Some(Color::Rgb(r, g, b)) => Some([r, g, b]),
        _ => None,
    };
    let fg = |style: Style, or: Rgb| rgb(style.fg).unwrap_or(or);
    let background = rgb(theme.canvas.bg);
    let text = rgb(theme.text.fg).or_else(|| rgb(theme.canvas.fg));
    let mix = |ink: Rgb, share: u16| -> Option<Rgb> {
        let base = background?;
        Some(std::array::from_fn(|index| {
            let blended =
                (u16::from(ink[index]) * share + u16::from(base[index]) * (100 - share)) / 100;
            u8::try_from(blended).unwrap_or(u8::MAX)
        }))
    };
    let ink = text.unwrap_or(if dark { [0xdd; 3] } else { [0x22; 3] });
    PagePalette {
        dark,
        background: None,
        text: None,
        muted: fg(theme.muted, fallback.muted),
        accent: fg(theme.accent, fallback.accent),
        accent_alt: fg(theme.tiers.accent_alt, fallback.accent_alt),
        surface: rgb(theme.tiers.surface_alt.bg)
            .or_else(|| mix(ink, 10))
            .unwrap_or(fallback.surface),
        stripe: mix(ink, 5).unwrap_or(fallback.stripe),
        border: mix(ink, 30).unwrap_or(fallback.border),
        added: fg(theme.additions, fallback.added),
        removed: fg(theme.deletions, fallback.removed),
        warning: fg(theme.notice, fallback.warning),
    }
}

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
    /// The body as a page the engine runs.
    pub page: Arc<PageRef>,
}

impl HtmlBody {
    /// The panel's rendering of the stored HTML `body` of section `section`, its citations
    /// shown by `badge`, styled with the base stylesheet in `palette` (the author's own styles
    /// win).
    #[must_use]
    pub fn new(
        section: &str,
        body: &str,
        badge: &dyn Fn(&str) -> Option<bcode_code_review::guide::html::CiteBadge>,
        anchor: Option<String>,
        palette: &bcode_page::style::PagePalette,
    ) -> Self {
        Self::of_page(section, body, badge, anchor, palette, None)
    }

    /// [`Self::new`] for a section that is an attached page (`source`): the body runs under
    /// the page's own policy and loads its libraries.
    #[must_use]
    pub fn of_page(
        section: &str,
        body: &str,
        badge: &dyn Fn(&str) -> Option<bcode_code_review::guide::html::CiteBadge>,
        anchor: Option<String>,
        palette: &bcode_page::style::PagePalette,
        source: Option<&PageRef>,
    ) -> Self {
        let html = bcode_page::style::apply(
            &bcode_code_review::guide::html::render(body, badge, CiteLinks::Bcode),
            palette,
        );
        let digest = bcode_page::sha256_hex(html.as_bytes());
        let text = bcode_page::html::document_text(&html).text;
        let page = PageRef {
            page_id: page_id(section),
            version: None,
            title: Some(format!("Guide section {section}")),
            policy: source.map_or_else(PagePolicy::default, |source| source.policy.clone()),
            fallback_text: text.clone(),
            html: Some(html.clone()),
            html_digest: digest.clone(),
            libraries: source.map_or_else(Vec::new, |source| source.libraries.clone()),
            library_artifact: source.and_then(|source| source.library_artifact.clone()),
        };
        Self {
            key: format!("{section}@{}", digest.get(..16).unwrap_or(&digest)),
            html: Arc::from(html),
            anchor,
            text: Arc::from(text),
            page: Arc::new(page),
        }
    }
}

/// The page id of section `section`'s body: `guide-` and the section id, with characters page
/// ids do not allow replaced.
fn page_id(section: &str) -> PageId {
    let cleaned: String = format!("guide-{section}")
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '-'
            }
        })
        .take(bcode_page_models::MAX_PAGE_ID_BYTES)
        .collect();
    PageId::new(cleaned)
        .or_else(|_| PageId::new("guide"))
        .unwrap_or_else(|_| unreachable!("`guide` is a valid page id"))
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
    /// Show this guide (a stack map's layer).
    Guide(bcode_page::components::GuideTarget),
    /// Show this layer of the stack (a page's pull request link): its number and source.
    Layer(u64, Option<String>),
    /// Show this section of the guide, at this anchor (a page's link to a page or heading).
    Section(String, Option<String>),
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
    if let Some(target) = bcode_page::components::guide_of_href(href) {
        return Some(BodyLink::Guide(target));
    }
    if let Some((number, source)) = bcode_code_review::guide::pages::layer_of_href(href) {
        return Some(BodyLink::Layer(number, source));
    }
    if let Some((section, anchor)) = bcode_code_review::guide::pages::section_of_href(href) {
        return Some(BodyLink::Section(section, anchor));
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
        .find(|found| &*found.name == anchor)
        .map(|found| found.rect.row)
}

/// One layout of a body: the body, the width and the color scheme.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RenderKey {
    /// The body's [`HtmlBody::key`].
    pub body: String,
    /// Width in cells.
    pub width: u16,
    /// The dark color scheme.
    pub dark: bool,
}

/// What the panel can show of a body at a width.
#[derive(Debug, Clone)]
pub enum Shown {
    /// The body laid out at that width.
    Ready(PageRendering),
    /// Laying out: the rows to keep meanwhile.
    Pending {
        /// Rows of the body's last rendering, or one.
        rows: u32,
    },
    /// This build cannot lay HTML out, or the body failed to load: show the text.
    Unavailable,
}

/// Something the user's input activated in a body, for the guide to act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuideActivation {
    /// A link of the review, or a web address.
    Link(BodyLink),
    /// A message for the review assistant (`bcode.send` or a submitted form).
    Message(PageMessage),
    /// Something to tell the reviewer (an inert link, or a script acting on its own).
    Notice(String),
}

/// Renderings, pages, live work and focus of the guide's bodies.
#[derive(Debug, Default)]
struct State {
    done: Vec<(RenderKey, PageRendering)>,
    pending: BTreeSet<RenderKey>,
    failed: BTreeSet<RenderKey>,
    /// Rows of each body's last rendering, so a resize keeps its height while it lays out.
    rows: BTreeMap<String, u32>,
    /// Pages of the bodies shown lately.
    pages: BTreeMap<String, Arc<PageRef>>,
    live: LiveScheduler<RenderKey>,
    /// The body taking input, and its focused element.
    focus: Option<(RenderKey, Option<NodeId>)>,
    /// The body a held pointer press went to, and its document row less the panel row.
    pressed: Option<(RenderKey, i64)>,
    activations: Vec<GuideActivation>,
}

impl State {
    fn rendering(&self, key: &RenderKey) -> Option<&PageRendering> {
        self.done
            .iter()
            .find(|(done, _)| done == key)
            .map(|(_, rendering)| rendering)
    }

    fn insert(&mut self, key: RenderKey, rendering: PageRendering) {
        self.rows.insert(key.body.clone(), rendering.snapshot.rows);
        while self.rows.len() > MAX_CACHED_SNAPSHOTS * 4 {
            self.rows.pop_first();
        }
        self.done.retain(|(done, _)| *done != key);
        self.done.push((key, rendering));
        while self.done.len() > MAX_CACHED_SNAPSHOTS {
            self.done.remove(0);
        }
    }

    fn lookup(&self, key: &RenderKey) -> SlotLookup {
        let Some(page) = self.pages.get(&key.body) else {
            return SlotLookup::Gone;
        };
        if self.rendering(key).is_none() {
            return if self.pending.contains(key) {
                SlotLookup::Waiting
            } else {
                SlotLookup::Gone
            };
        }
        SlotLookup::Ready(LiveSlot {
            page: Arc::clone(page),
            width: key.width,
            source_key: page.render_key(),
        })
    }

    fn notice(&mut self, activation: GuideActivation) {
        if self.activations.len() < MAX_ACTIVATIONS {
            self.activations.push(activation);
        }
    }
}

struct Inner {
    worker: Option<PageLayoutWorker>,
    state: Mutex<State>,
    generation: AtomicU64,
}

impl Inner {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn bump(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
    }
}

/// Lays guide HTML bodies out and runs them off the draw path, and keeps their renderings.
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

/// Runs a task off the draw path.
pub type Spawn<'a> = &'a dyn Fn(Box<dyn FnOnce() + Send>);

impl GuideHtml {
    /// The built-in engine under the configured `[page]` settings, when this build includes
    /// page rendering (tests use the simulator).
    #[must_use]
    pub fn new() -> Self {
        #[cfg(all(test, not(feature = "html-pages")))]
        let worker = Some(PageLayoutWorker::with_engine(
            bmux_html::HtmlEngine::simulator(),
        ));
        #[cfg(not(all(test, not(feature = "html-pages"))))]
        let worker = PageLayoutWorker::builtin();
        Self::with_worker(worker.map(|worker| worker.with_config(engine_config())))
    }

    /// Layouts with `engine` under the configured `[page]` settings (`None`: bodies show their
    /// text).
    #[must_use]
    pub fn with(engine: Option<bmux_html::HtmlEngine>) -> Self {
        Self::with_worker(
            engine.map(|engine| PageLayoutWorker::with_engine_config(engine, engine_config())),
        )
    }

    /// Layouts and live work on `worker`.
    #[must_use]
    pub fn with_worker(worker: Option<PageLayoutWorker>) -> Self {
        Self {
            inner: Arc::new(Inner {
                worker,
                state: Mutex::new(State::default()),
                generation: AtomicU64::new(0),
            }),
        }
    }

    /// The page worker bodies lay out on, when this build lays HTML out.
    #[must_use]
    pub fn worker(&self) -> Option<PageLayoutWorker> {
        self.inner.worker.clone()
    }

    /// Whether bodies can be laid out.
    #[must_use]
    pub fn available(&self) -> bool {
        self.inner.worker.is_some()
    }

    /// Changes whenever a layout or live job lands, or focus moves.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.inner.generation.load(Ordering::SeqCst)
    }

    /// `body` laid out `width` cells wide (`dark`: the dark color scheme), or what to show
    /// meanwhile. A layout not done or under way is started with `spawn`, which runs it off
    /// the draw path.
    pub fn shown(&self, body: &HtmlBody, width: u16, dark: bool, spawn: Spawn<'_>) -> Shown {
        let Some(worker) = self.inner.worker.clone() else {
            return Shown::Unavailable;
        };
        let key = RenderKey {
            body: body.key.clone(),
            width,
            dark,
        };
        let mut state = self.inner.state();
        if !state.pages.contains_key(&body.key) {
            if state.pages.len() >= MAX_PAGES {
                state.pages.pop_first();
            }
            state.pages.insert(body.key.clone(), Arc::clone(&body.page));
        }
        if let Some(position) = state.done.iter().position(|(done, _)| *done == key) {
            // Most recently used last.
            let entry = state.done.remove(position);
            let rendering = entry.1.clone();
            state.done.push(entry);
            return Shown::Ready(rendering);
        }
        if state.failed.contains(&key) {
            return Shown::Unavailable;
        }
        let rows = state.rows.get(&body.key).copied().unwrap_or(1).max(1);
        if !state.pending.insert(key.clone()) {
            return Shown::Pending { rows };
        }
        drop(state);
        let page = Arc::clone(&body.page);
        let inner = Arc::clone(&self.inner);
        let wanted = key.clone();
        let graphics = graphics();
        spawn(Box::new(move || {
            let laid = worker.layout(
                &page,
                width.max(1),
                dark,
                graphics,
                &PageCancellation::default(),
            );
            let mut state = inner.state();
            state.pending.remove(&key);
            match laid {
                Ok(rendering) => state.insert(key, rendering),
                Err(error) => {
                    tracing::debug!(target: "bcode_code_review_ui::guide", %error, "guide body did not lay out");
                    state.failed.insert(key);
                }
            }
            drop(state);
            inner.bump();
        }));
        // A runner that lays out at once has the rendering already.
        let state = self.inner.state();
        let shown = state.rendering(&wanted).map_or_else(
            || {
                if state.failed.contains(&wanted) {
                    Shown::Unavailable
                } else {
                    Shown::Pending { rows }
                }
            },
            |rendering| Shown::Ready(rendering.clone()),
        );
        drop(state);
        shown
    }

    /// Whether the body laid out as `key` takes input beyond following links: it runs
    /// scripts, or it has buttons or form fields.
    #[must_use]
    pub fn is_live(&self, key: &RenderKey) -> bool {
        let Some(worker) = &self.inner.worker else {
            return false;
        };
        let scripts = worker.config().scripts;
        let mut state = self.inner.state();
        let Some(page) = state.pages.get(&key.body).cloned() else {
            return false;
        };
        let rendering = state.rendering(key).cloned();
        state.live.scripted(scripts, &page) || is_live(false, &page, rendering.as_ref())
    }

    /// The body taking input and its focused element.
    #[must_use]
    pub fn focused(&self) -> Option<(RenderKey, Option<NodeId>)> {
        self.inner.state().focus.clone()
    }

    /// Give input to the body laid out as `key` (`None`: to none).
    pub fn focus(&self, key: Option<RenderKey>) {
        let mut state = self.inner.state();
        if state.focus.as_ref().map(|(focused, _)| focused) == key.as_ref() {
            return;
        }
        state.focus = key.map(|key| (key, None));
        drop(state);
        self.inner.bump();
    }

    /// A pointer press went to the body laid out as `key`, whose document row is the panel row
    /// plus `rows`: the drags and release that follow go there too.
    pub fn press(&self, key: RenderKey, rows: i64) {
        self.inner.state().pressed = Some((key, rows));
    }

    /// The body a held pointer press went to, with its row offset ([`Self::press`]).
    #[must_use]
    pub fn pressed(&self) -> Option<(RenderKey, i64)> {
        self.inner.state().pressed.clone()
    }

    /// The held pointer press ended.
    pub fn release(&self) {
        self.inner.state().pressed = None;
    }

    /// Whether the focused element of the focused body is a text field (keys type into it).
    #[must_use]
    pub fn typing(&self) -> bool {
        let state = self.inner.state();
        let Some((key, Some(node))) = &state.focus else {
            return false;
        };
        state.rendering(key).is_some_and(|rendering| {
            rendering
                .snapshot
                .focusables
                .iter()
                .any(|focusable| focusable.node == *node && focusable.role == FocusRole::Input)
        })
    }

    /// Move the focused body's focus to its next (or previous) element and tell its document.
    pub fn step_focus(&self, backwards: bool, spawn: Spawn<'_>) {
        let mut state = self.inner.state();
        let Some((key, node)) = state.focus.clone() else {
            return;
        };
        let Some(rendering) = state.rendering(&key).cloned() else {
            return;
        };
        let mut view = bmux_html_view::HtmlViewState {
            scroll_row: 0,
            focus: node,
        };
        let next = view.focus_next(
            &rendering.snapshot,
            rendering.snapshot.rows.max(1),
            backwards,
        );
        state.focus = Some((key.clone(), next));
        drop(state);
        self.inner.bump();
        self.input(key, InputEvent::Focus { node: next }, spawn);
    }

    /// Queue input for the body laid out as `key` and start a job when none runs.
    pub fn input(&self, key: RenderKey, event: InputEvent, spawn: Spawn<'_>) {
        self.inner.state().live.queue(key, event);
        self.start(spawn);
    }

    /// The bodies laid out as `visible` show now: visible scripted bodies tick when due (a
    /// redraw is asked for with `redraw_after` at the next tick), the others are suspended.
    pub fn pump(&self, visible: &[RenderKey], spawn: Spawn<'_>, redraw_after: &dyn Fn(Duration)) {
        let Some(worker) = &self.inner.worker else {
            return;
        };
        let scripts = worker.config().scripts;
        let deadline = {
            let mut state = self.inner.state();
            let mut scripted = BTreeSet::new();
            for key in visible {
                if let Some(page) = state.pages.get(&key.body).cloned()
                    && state.rendering(key).is_some()
                    && state.live.scripted(scripts, &page)
                {
                    scripted.insert(key.clone());
                }
            }
            if *state.live.visible() != scripted {
                state.live.set_visible(scripted);
            }
            let now = Instant::now();
            match state.live.tick_deadline() {
                Some(deadline) if deadline <= now => {
                    state.live.tick_now();
                    None
                }
                deadline => deadline.map(|deadline| deadline - now),
            }
        };
        self.start(spawn);
        if let Some(delay) = deadline {
            redraw_after(delay);
        }
    }

    /// Start a job for queued input or due ticks when none runs.
    fn start(&self, spawn: Spawn<'_>) {
        let Some(worker) = self.inner.worker.clone() else {
            return;
        };
        let graphics = graphics();
        let work = {
            let mut state = self.inner.state();
            let mut live = std::mem::take(&mut state.live);
            let dark = state.focus.as_ref().is_none_or(|(key, _)| key.dark);
            live.start(Some(&worker), |key| state.lookup(key), dark, graphics);
            let work = live.drain_work();
            state.live = live;
            work
        };
        for work in work {
            let inner = Arc::clone(&self.inner);
            spawn(Box::new(move || {
                let completion = work.run_blocking();
                complete(&inner, completion, Instant::now());
            }));
        }
    }

    /// What the user's input activated since the last call, in order.
    #[must_use]
    pub fn take_activations(&self) -> Vec<GuideActivation> {
        std::mem::take(&mut self.inner.state().activations)
    }
}

/// Install a finished live job: new renderings replace the shown ones, the focused element is
/// mirrored, the user's activations are kept for the guide, and the next tick is scheduled.
fn complete(
    inner: &Inner,
    completion: bcode_page_engine::live::LiveCompletion<RenderKey>,
    at: Instant,
) {
    let mut state = inner.state();
    if !state.live.finish(completion.id) {
        return;
    }
    let ticked = completion
        .outcomes
        .iter()
        .any(|outcome| outcome.target.tick);
    let mut wake = None;
    for outcome in completion.outcomes {
        if let Some(error) = &outcome.error {
            tracing::debug!(target: "bcode_code_review_ui::guide", %error, "live guide body work failed");
        }
        let key = outcome.target.key.clone();
        if state.rendering(&key).is_none() {
            continue;
        }
        if state.live.visible().contains(&key) {
            wake = earliest(wake, outcome.next_wake);
        }
        if let Some(rendering) = outcome.rendering {
            state.insert(key.clone(), rendering);
        }
        if outcome.focus_changed
            && let Some((focused, node)) = state.focus.as_mut()
            && *focused == key
        {
            *node = outcome.focus;
        }
        let mut delivered = 0;
        for activation in &outcome.activations {
            match activation_effect(&outcome.target.page, activation) {
                ActivationEffect::Follow(href) => match link_target(&href) {
                    Some(link) => state.notice(GuideActivation::Link(link)),
                    None if href.trim_start().starts_with('#') => {}
                    None => state.notice(GuideActivation::Notice(format!(
                        "this guide link does nothing here: {href}"
                    ))),
                },
                ActivationEffect::Deliver(message) if delivered < MAX_MESSAGES_PER_JOB => {
                    delivered += 1;
                    state.notice(GuideActivation::Message(message));
                }
                ActivationEffect::Deliver(_) | ActivationEffect::None => {}
            }
        }
        if outcome.background.iter().any(|activation| {
            activation_effect(&outcome.target.page, activation) != ActivationEffect::None
        }) {
            state.notice(GuideActivation::Notice(
                "a guide section asked to send or navigate without your input; ignored".to_owned(),
            ));
        }
    }
    state.live.schedule(ticked, wake, at);
    drop(state);
    inner.bump();
}

#[cfg(test)]
mod tests;

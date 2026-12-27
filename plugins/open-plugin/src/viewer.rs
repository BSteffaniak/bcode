//! The full-screen viewer of `bcode open -i`.
//!
//! * The page fills the screen above one status row; it is laid out at the terminal width and
//!   scrolled by rows. Graphics (images, SVG, canvases) show as terminal images where the
//!   terminal supports them, else their alt text.
//! * `tab` / `shift+tab` move the page focus through links, buttons and fields; `enter`
//!   activates the focused element; while a field (or another focusable element that is not
//!   a link, button or summary) has focus, typing and paste go to it.
//! * Following a link opens its page; `alt+←` / `alt+→` go back and forward (`backspace`
//!   outside a field also goes back). Same-document fragments scroll to their anchor.
//! * `o` (outside a field) opens the current page in the browser; `q` (outside a field) and
//!   `esc` exit.
//! * Subresources the source policy asks about are listed before the page shows; `y` fetches
//!   them, `n` skips them.
//! * Scripts' timers and animation frames tick while the viewer runs.

use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bcode_page::resources::{Fetcher, SourceRules};
use bmux_html::models::{
    Activation, CellPoint, FocusRole, InputEvent, IslandId, LayoutSnapshot, Modifiers, RasterImage,
};
use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_tui::event::{Event, MouseEventKind};
use bmux_tui::geometry::Rect;
use bmux_tui::prelude::{Line, Span, Style};
use bmux_tui::style::Modifier;
use bmux_tui_runtime::{Program, RuntimeEvent, Update};

use crate::load::{Fetched, Loaded, Plan, Target};
use crate::render::EngineSettings;

/// How often the viewer checks whether page timers are due.
pub const TICK_INTERVAL: Duration = Duration::from_millis(33);
/// Rows a mouse wheel step scrolls.
const WHEEL_ROWS: i64 = 3;
/// Most asked URLs the prompt lists.
const PROMPT_URLS: usize = 12;

/// Viewer messages.
#[derive(Debug)]
pub enum Message {
    /// Check page timers.
    Tick,
    /// Terminal input failed.
    InputFailed(String),
}

/// Where a load moves the history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HistoryMove {
    /// The first page.
    Initial,
    /// A followed link.
    Push,
    /// Back.
    Back,
    /// Forward.
    Forward,
}

/// A page waiting for the user to decide about subresources the source policy asks about.
struct Prompt {
    fetched: Fetched,
    plan: Plan,
    history: HistoryMove,
}

/// The shown page.
struct Page {
    loaded: Loaded,
    document: bmux_html::Document,
    snapshot: Arc<LayoutSnapshot>,
    rasters: BTreeMap<IslandId, RasterImage>,
    state: bmux_html_view::HtmlViewState,
    width: u16,
    next_wake: Option<Duration>,
}

/// Opens a URL or file path in the user's browser.
pub type BrowserOpener = fn(&str) -> io::Result<()>;

fn open_in_browser(target: &str) -> io::Result<()> {
    open::that_detached(target)
}

/// Write a page to a new temporary file that only the user can read.
fn export(html: &str) -> io::Result<tempfile::TempPath> {
    let mut file = tempfile::Builder::new()
        .prefix("bcode-open-")
        .suffix(".html")
        .tempfile()?;
    io::Write::write_all(&mut file, html.as_bytes())?;
    Ok(file.into_temp_path())
}

/// The viewer state machine.
pub struct Viewer {
    engine: bmux_html::HtmlEngine,
    settings: EngineSettings,
    rules: SourceRules,
    fetcher: Arc<dyn Fetcher + Send + Sync>,
    styled: bool,
    graphics: bool,
    size: (u16, u16),
    page: Option<Page>,
    prompt: Option<Prompt>,
    back: Vec<Target>,
    forward: Vec<Target>,
    status: String,
    epoch: Instant,
    browser: BrowserOpener,
    /// The page from stdin as a file for the browser. Only the user can read it, and it is
    /// removed with the viewer.
    exported: Option<tempfile::TempPath>,
    /// A pointer press on the page is held: its drags and release go to the page.
    pressed: bool,
}

const fn is_plain(stroke: &KeyStroke) -> bool {
    !stroke.modifiers.ctrl && !stroke.modifiers.alt && !stroke.modifiers.meta
}

/// The DOM key event of a key stroke.
fn dom_key(stroke: KeyStroke) -> Option<InputEvent> {
    let modifiers = Modifiers {
        shift: stroke.modifiers.shift,
        ctrl: stroke.modifiers.ctrl,
        alt: stroke.modifiers.alt,
        meta: stroke.modifiers.meta || stroke.modifiers.super_key,
    };
    let key = match stroke.key {
        KeyCode::Char(ch) if stroke.modifiers.shift => ch.to_uppercase().collect(),
        KeyCode::Char(ch) => ch.to_string(),
        KeyCode::Space => " ".to_owned(),
        KeyCode::Enter => "Enter".to_owned(),
        KeyCode::Backspace => "Backspace".to_owned(),
        KeyCode::Delete => "Delete".to_owned(),
        KeyCode::Up => "ArrowUp".to_owned(),
        KeyCode::Down => "ArrowDown".to_owned(),
        KeyCode::Left => "ArrowLeft".to_owned(),
        KeyCode::Right => "ArrowRight".to_owned(),
        KeyCode::Home => "Home".to_owned(),
        KeyCode::End => "End".to_owned(),
        _ => return None,
    };
    Some(InputEvent::Key { key, modifiers })
}

impl Viewer {
    /// A viewer with no page yet.
    ///
    /// `styled` keeps page colors; `graphics` draws images as terminal images.
    #[must_use]
    pub fn new(
        engine: bmux_html::HtmlEngine,
        settings: EngineSettings,
        rules: SourceRules,
        fetcher: Arc<dyn Fetcher + Send + Sync>,
        styled: bool,
        graphics: bool,
    ) -> Self {
        Self {
            engine,
            settings,
            rules,
            fetcher,
            styled,
            graphics,
            size: (80, 24),
            page: None,
            prompt: None,
            back: Vec::new(),
            forward: Vec::new(),
            status: String::new(),
            epoch: Instant::now(),
            browser: open_in_browser,
            exported: None,
            pressed: false,
        }
    }

    /// Open pages in the browser with `browser` (tests record instead).
    #[must_use]
    pub fn with_browser(mut self, browser: BrowserOpener) -> Self {
        self.browser = browser;
        self
    }

    /// The shown page's target.
    #[must_use]
    pub fn target(&self) -> Option<&Target> {
        self.page.as_ref().map(|page| &page.loaded.target)
    }

    /// The message in the status row (without the title and key hints); empty when there is
    /// none.
    #[must_use]
    pub fn status(&self) -> &str {
        &self.status
    }

    /// Whether subresources are being asked about.
    #[must_use]
    pub const fn prompting(&self) -> bool {
        self.prompt.is_some()
    }

    /// Run `source` in the shown page and return its result (tests inspect page state).
    ///
    /// # Errors
    ///
    /// Returns an error when no page is shown or the script fails.
    pub fn evaluate(&self, source: &str) -> Result<String, String> {
        self.page
            .as_ref()
            .ok_or_else(|| "no page".to_owned())?
            .document
            .evaluate(source)
            .map_err(|error| error.to_string())
    }

    /// The shown page's first visible row.
    #[must_use]
    pub fn scroll_row(&self) -> u32 {
        self.page.as_ref().map_or(0, |page| page.state.scroll_row)
    }

    /// The shown page's layout.
    #[must_use]
    pub fn snapshot(&self) -> Option<&LayoutSnapshot> {
        self.page.as_ref().map(|page| page.snapshot.as_ref())
    }

    fn page_rows(&self) -> u16 {
        self.size.1.saturating_sub(1).max(1)
    }

    /// Resize the viewer.
    pub fn resize(&mut self, width: u16, height: u16) {
        self.size = (width.max(1), height.max(2));
        self.relayout();
    }

    /// Open `target`, without adding the page it replaces to the history.
    ///
    /// When subresources have to be asked about, the page shows only after the answer (see
    /// [`Self::prompting`]). A failure to load is reported in [`Self::status`].
    pub fn open(&mut self, target: &Target) {
        self.open_with(target, HistoryMove::Initial);
    }

    fn open_with(&mut self, target: &Target, history: HistoryMove) {
        let fetched = match crate::load::fetch_document(target, self.fetcher.as_ref()) {
            Ok(fetched) => fetched,
            Err(error) => {
                self.status = error.to_string();
                return;
            }
        };
        let plan = crate::load::plan(&fetched, &self.rules);
        if plan.asked.is_empty() {
            self.finish(fetched, plan, false, history);
        } else {
            self.prompt = Some(Prompt {
                fetched,
                plan,
                history,
            });
        }
    }

    fn finish(&mut self, fetched: Fetched, plan: Plan, allow_asked: bool, history: HistoryMove) {
        let loaded = crate::load::finish(
            fetched,
            plan,
            allow_asked,
            &self.rules,
            self.fetcher.as_ref(),
            self.settings.fetch,
        );
        let document = match crate::render::load_document(
            &self.engine,
            &loaded,
            &self.settings,
            &self.rules,
            Arc::clone(&self.fetcher),
        ) {
            Ok(document) => document,
            Err(error) => {
                self.status = format!("cannot show {}: {error}", loaded.target.display());
                return;
            }
        };
        if let Some(previous) = self.page.as_ref().map(|page| page.loaded.target.clone()) {
            match history {
                HistoryMove::Initial => {}
                HistoryMove::Push => {
                    self.back.push(previous);
                    self.forward.clear();
                }
                HistoryMove::Back => self.forward.push(previous),
                HistoryMove::Forward => self.back.push(previous),
            }
        }
        self.status = match loaded.issues.len() {
            0 => String::new(),
            1 => format!(
                "skipped {}: {}",
                loaded.issues[0].url, loaded.issues[0].reason
            ),
            count => format!(
                "skipped {count} subresources (first: {})",
                loaded.issues[0].url
            ),
        };
        self.page = Some(Page {
            loaded,
            document,
            snapshot: Arc::new(LayoutSnapshot::default()),
            rasters: BTreeMap::new(),
            state: bmux_html_view::HtmlViewState::default(),
            width: 0,
            next_wake: None,
        });
        self.relayout();
    }

    /// Lay the page out at the current size and rasterize its visible islands.
    fn relayout(&mut self) {
        let rows = self.page_rows();
        let width = self.size.0;
        let graphics = self.graphics;
        let max_px = self.settings.limits.island_max_px;
        let now = self.epoch.elapsed();
        let Some(page) = self.page.as_mut() else {
            return;
        };
        // The engine paints only the rows around the view (the viewer lays out again when
        // the view leaves them), and may stop a layout at a new width below them.
        let top = page.state.scroll_row;
        let _ = page
            .document
            .set_root_window(Some(top..top.saturating_add(u32::from(rows))));
        page.snapshot = page
            .document
            .layout(crate::render::viewport(width, rows, true));
        page.width = width;
        let max = bmux_html_view::HtmlViewState::max_scroll(&page.snapshot, u32::from(rows));
        page.state.scroll_row = page.state.scroll_row.min(max);
        page.next_wake = if page.snapshot.pending {
            // The rest of the layout at the next tick, with no input.
            Some(now)
        } else {
            page.document.next_wake().ok().flatten()
        };
        page.rasters.clear();
        if graphics {
            for request in bmux_html_view::HtmlView::visible_islands(
                &page.snapshot,
                &page.state,
                u32::from(rows),
                bmux_html::models::CellPixels::DEFAULT,
            ) {
                let size = bmux_html::bound_pixels(request.pixels, max_px);
                if let Ok(raster) = page.document.rasterize(request.id, size) {
                    page.rasters.insert(request.id, raster);
                }
            }
        }
    }

    fn scroll_by(&mut self, delta: i64) {
        let rows = u32::from(self.page_rows());
        if let Some(page) = self.page.as_mut() {
            page.state.scroll_by(&page.snapshot, rows, delta);
        }
        if self.graphics || !self.shows_view() {
            self.relayout();
        }
    }

    /// Whether the snapshot lists the rows the view shows (it lists those around the view
    /// it was laid out for).
    fn shows_view(&self) -> bool {
        let rows = u32::from(self.page_rows());
        self.page.as_ref().is_none_or(|page| {
            let top = page.state.scroll_row;
            page.snapshot
                .root_rows
                .as_ref()
                .is_none_or(|listed| listed.start <= top && top.saturating_add(rows) <= listed.end)
        })
    }

    fn typing(&self) -> bool {
        let typed = |role: FocusRole| matches!(role, FocusRole::Input | FocusRole::Other);
        self.page.as_ref().is_some_and(|page| {
            page.state.focus.is_some_and(|node| {
                // Snapshots list the focus targets their scroll panes show; the document
                // knows the rest.
                page.snapshot
                    .focusables
                    .iter()
                    .find(|target| target.node == node)
                    .map_or_else(
                        || {
                            page.document
                                .focus_target(node)
                                .ok()
                                .flatten()
                                .is_some_and(|target| typed(target.role))
                        },
                        |target| typed(target.role),
                    )
            })
        })
    }

    /// Move the page focus to the next (or previous) element in the whole document: the
    /// page scrolls its own panes to it, and the view scrolls to where it shows.
    fn step_focus(&mut self, backwards: bool) {
        self.dispatch(InputEvent::FocusStep { backwards });
        let rows = u32::from(self.page_rows());
        let Some(page) = self.page.as_mut() else {
            return;
        };
        let Some(node) = page.state.focus else {
            return;
        };
        let rect = page
            .snapshot
            .focusables
            .iter()
            .find(|t| t.node == node)
            .map(|target| target.rect)
            .or_else(|| {
                page.document
                    .focus_target(node)
                    .ok()
                    .flatten()
                    .map(|t| t.rect)
            });
        if let Some(rect) = rect {
            page.state.scroll_to(&page.snapshot, rows, rect);
            if self.graphics || !self.shows_view() {
                self.relayout();
            }
        }
    }

    /// Deliver user input to the page and act on what it activated.
    fn dispatch(&mut self, event: InputEvent) {
        let Some(page) = self.page.as_mut() else {
            return;
        };
        match page.document.dispatch(event) {
            Ok(outcome) => {
                page.state.focus = outcome.focus;
                if !outcome.dirty.is_clean() {
                    self.relayout();
                }
                for activation in outcome.activations {
                    if self.activate(activation) {
                        break;
                    }
                }
            }
            Err(error) => self.status = error.to_string(),
        }
    }

    /// Act on one activation the user's input caused; true when it went on to open another
    /// target (which may fail or first prompt).
    fn activate(&mut self, activation: Activation) -> bool {
        match activation {
            Activation::Link { href, .. }
            | Activation::Navigate { href }
            | Activation::OpenWindow { href, .. } => self.follow(&href),
            Activation::Submit {
                action,
                method,
                fields,
                ..
            } => {
                if method != "get" {
                    self.status = format!("{method} forms are not submitted by this viewer");
                    return false;
                }
                let Some(page) = self.page.as_ref() else {
                    return false;
                };
                let action = action.unwrap_or_else(|| page.loaded.base.clone());
                let Ok(mut url) = url::Url::parse(&action) else {
                    return false;
                };
                url.query_pairs_mut().clear().extend_pairs(fields);
                self.follow(url.as_str())
            }
            Activation::Toggled { .. }
            | Activation::HostMessage { .. }
            | Activation::PostMessage { .. }
            | Activation::CloseWindow { .. } => false,
        }
    }

    /// Follow `href` from the shown page; true when it went on to open another target (which
    /// may fail or first prompt).
    fn follow(&mut self, href: &str) -> bool {
        let Some(page) = self.page.as_mut() else {
            return false;
        };
        if let Some((document, fragment)) = href.split_once('#') {
            let current = page.loaded.base.split('#').next().unwrap_or_default();
            if document.is_empty() || document == current {
                if let Ok(Some(rect)) = page.document.scroll_to_anchor(fragment) {
                    let rows = u32::from(self.size.1.saturating_sub(1).max(1));
                    page.state.scroll_row = rect.row.min(
                        bmux_html_view::HtmlViewState::max_scroll(&page.snapshot, rows),
                    );
                }
                if !self.shows_view() {
                    self.relayout();
                }
                return false;
            }
        }
        if let Some(target) = crate::load::link_target(&page.loaded.origin, href) {
            self.open_with(&target, HistoryMove::Push);
            true
        } else {
            self.status = format!("not followed: {href}");
            false
        }
    }

    fn go_back(&mut self) {
        if let Some(target) = self.back.pop() {
            self.open_with(&target, HistoryMove::Back);
        } else {
            "no earlier page".clone_into(&mut self.status);
        }
    }

    fn go_forward(&mut self) {
        if let Some(target) = self.forward.pop() {
            self.open_with(&target, HistoryMove::Forward);
        } else {
            "no later page".clone_into(&mut self.status);
        }
    }

    fn open_externally(&mut self) {
        let Some(page) = self.page.as_ref() else {
            return;
        };
        let opened = match &page.loaded.target {
            Target::Url(url) => (self.browser)(url.as_str()).map(|()| url.to_string()),
            Target::File(path) => {
                (self.browser)(&path.display().to_string()).map(|()| path.display().to_string())
            }
            Target::Stdin => export(&page.loaded.html).and_then(|exported| {
                let path = exported.display().to_string();
                self.exported = Some(exported);
                (self.browser)(&path).map(|()| path)
            }),
        };
        self.status = match opened {
            Ok(target) => format!("opened {target} in the browser"),
            Err(error) => format!("cannot open a browser: {error}"),
        };
    }

    /// Answer the subresource prompt.
    fn answer_prompt(&mut self, allow: bool) {
        if let Some(prompt) = self.prompt.take() {
            self.finish(prompt.fetched, prompt.plan, allow, prompt.history);
        }
    }

    /// Handle one key; true to exit.
    fn key(&mut self, stroke: KeyStroke) -> bool {
        if self.prompt.is_some() {
            match stroke.key {
                KeyCode::Char('y' | 'Y') => self.answer_prompt(true),
                KeyCode::Char('n' | 'N') => self.answer_prompt(false),
                KeyCode::Char('q') | KeyCode::Escape => return true,
                _ => {}
            }
            return false;
        }
        let typing = self.typing();
        let rows = i64::from(self.page_rows());
        match stroke.key {
            KeyCode::Escape => return true,
            KeyCode::Tab => self.step_focus(stroke.modifiers.shift),
            KeyCode::Left if stroke.modifiers.alt => self.go_back(),
            KeyCode::Right if stroke.modifiers.alt => self.go_forward(),
            KeyCode::PageDown => self.scroll_by(rows - 1),
            KeyCode::PageUp => self.scroll_by(1 - rows),
            _ if typing => {
                if let Some(event) = dom_key(stroke) {
                    self.dispatch(event);
                }
            }
            KeyCode::Char('q') if is_plain(&stroke) => return true,
            KeyCode::Char('o') if is_plain(&stroke) => self.open_externally(),
            KeyCode::Backspace => self.go_back(),
            KeyCode::Down | KeyCode::Char('j') => self.scroll_by(1),
            KeyCode::Up | KeyCode::Char('k') => self.scroll_by(-1),
            KeyCode::Char(' ') | KeyCode::Space if !self.has_focus() => self.scroll_by(rows - 1),
            KeyCode::Char('g') | KeyCode::Home => self.scroll_by(i64::MIN / 2),
            KeyCode::Char('G') | KeyCode::End => self.scroll_by(i64::MAX / 2),
            _ => {
                if self.has_focus()
                    && let Some(event) = dom_key(stroke)
                {
                    self.dispatch(event);
                }
            }
        }
        false
    }

    fn has_focus(&self) -> bool {
        self.page
            .as_ref()
            .is_some_and(|page| page.state.focus.is_some())
    }

    /// Handle one terminal event; true to exit.
    pub fn handle(&mut self, event: &Event) -> bool {
        match event {
            Event::Key(stroke) => return self.key(*stroke),
            Event::Paste(text) => {
                if self.prompt.is_none() {
                    self.dispatch(InputEvent::Text { text: text.clone() });
                }
            }
            Event::Resize(size) => self.resize(size.width, size.height),
            Event::Mouse(mouse) if self.prompt.is_none() => self.mouse(mouse),
            _ => {}
        }
        false
    }

    /// Pointer input: presses on the page go to it and hold the gesture, whose drags and
    /// release follow to the page wherever they are; the wheel reaches the page and scrolls it.
    /// Plain moves are not forwarded (the page runs on this thread).
    fn mouse(&mut self, mouse: &bmux_tui::event::MouseEvent) {
        let on_page = mouse.position.y < self.page_rows();
        match mouse.kind {
            MouseEventKind::Down(_) if on_page => self.pressed = true,
            MouseEventKind::Drag(_) | MouseEventKind::Up(_) if self.pressed => {
                if matches!(mouse.kind, MouseEventKind::Up(_)) {
                    self.pressed = false;
                }
            }
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp if on_page => {}
            _ => return,
        }
        let point = CellPoint::new(
            u32::from(mouse.position.x),
            self.scroll_row() + u32::from(mouse.position.y.min(self.page_rows().saturating_sub(1))),
        );
        if let Some(event) = bmux_html_view::pointer_input(mouse, point) {
            self.dispatch(event);
        }
        match mouse.kind {
            MouseEventKind::ScrollDown => self.scroll_by(WHEEL_ROWS),
            MouseEventKind::ScrollUp => self.scroll_by(-WHEEL_ROWS),
            _ => {}
        }
    }

    /// Run due page timers; true when the page changed.
    pub fn tick(&mut self) -> bool {
        let now = self.epoch.elapsed();
        let Some(page) = self.page.as_mut() else {
            return false;
        };
        if page.next_wake.is_none_or(|wake| wake > now) {
            return false;
        }
        let dirty = page
            .document
            .tick(now)
            .unwrap_or(bmux_html::models::Dirty::CLEAN);
        // Activations scripts request on their own (timers) are not followed.
        let _ = page.document.take_activations();
        page.next_wake = page.document.next_wake().ok().flatten();
        if dirty.is_clean() && !page.snapshot.pending {
            return false;
        }
        self.relayout();
        true
    }

    fn status_line(&self) -> Line {
        let title = self
            .page
            .as_ref()
            .map_or_else(|| "bcode open".to_owned(), |page| page.loaded.title());
        let hints = if self.typing() {
            "esc quit · tab next"
        } else {
            "q quit · tab focus · enter open · ⌫ back · o browser"
        };
        let text = if self.status.is_empty() {
            format!(" {title} · {hints}")
        } else {
            format!(" {title} · {} · {hints}", self.status)
        };
        Line::from_spans(vec![Span::styled(
            text,
            Style::new().add_modifier(Modifier::REVERSED),
        )])
    }

    fn prompt_lines(prompt: &Prompt) -> Vec<Line> {
        let bold = Style::new().add_modifier(Modifier::BOLD);
        let mut lines = vec![
            Line::from_spans(vec![Span::styled(
                format!(
                    " {} loads {} resource{} from other hosts:",
                    prompt.fetched.target.display(),
                    prompt.plan.asked.len(),
                    if prompt.plan.asked.len() == 1 {
                        ""
                    } else {
                        "s"
                    }
                ),
                bold,
            )]),
            Line::default(),
        ];
        lines.extend(
            prompt
                .plan
                .asked
                .iter()
                .take(PROMPT_URLS)
                .map(|url| Line::from_spans(vec![Span::raw(format!("   {url}"))])),
        );
        if prompt.plan.asked.len() > PROMPT_URLS {
            lines.push(Line::from_spans(vec![Span::raw(format!(
                "   … and {} more",
                prompt.plan.asked.len() - PROMPT_URLS
            ))]));
        }
        lines.push(Line::default());
        lines.push(Line::from_spans(vec![Span::styled(
            " y fetch them · n skip them · q quit",
            bold,
        )]));
        lines
    }

    /// Paint the viewer into `cx`.
    pub fn paint(&self, cx: &mut bmux_tui::paint::PaintCx<'_, '_>) {
        let area = cx.area();
        let page_area = Rect::new(0, 0, area.width, area.height.saturating_sub(1).max(1));
        if let Some(prompt) = &self.prompt {
            for (row, line) in Self::prompt_lines(prompt)
                .iter()
                .take(usize::from(page_area.height))
                .enumerate()
            {
                let row = u16::try_from(row).unwrap_or(u16::MAX);
                cx.write_line(
                    bmux_tui::paint::LocalRect::terminal(Rect::new(0, row, area.width, 1)),
                    line,
                );
            }
        } else if let Some(page) = &self.page {
            let mut options = bmux_html_view::HtmlViewOptions::new("open");
            options.graphics = self.graphics;
            if !self.styled {
                options.colors = bmux_html_view::PageColors::Theme;
            }
            crate::render::paint_snapshot(
                cx,
                page_area,
                &page.snapshot,
                &page.state,
                &options,
                &page.rasters,
            );
        }
        if area.height > 1 {
            cx.write_line(
                bmux_tui::paint::LocalRect::terminal(Rect::new(0, area.height - 1, area.width, 1)),
                &self.status_line(),
            );
        }
    }
}

/// The viewer as a BMUX runtime program.
struct App {
    viewer: Viewer,
    error: Option<String>,
}

impl Program for App {
    type Message = Message;
    type Error = String;

    fn update(&mut self, event: RuntimeEvent<Message>) -> Result<Update<Message>, String> {
        Ok(match event {
            RuntimeEvent::Terminal(event) => {
                if self.viewer.handle(&event) {
                    Update::exit()
                } else {
                    Update::redraw()
                }
            }
            RuntimeEvent::Message(Message::Tick) => {
                if self.viewer.tick() {
                    Update::redraw()
                } else {
                    Update::none()
                }
            }
            RuntimeEvent::Message(Message::InputFailed(error)) => {
                self.error = Some(error);
                Update::exit()
            }
            RuntimeEvent::Timer(_) => Update::none(),
        })
    }
}

type ViewerPresenter = bmux_tui_runtime::ImageTerminalPresenter<
    std::io::Stdout,
    fn(&mut App, &mut bmux_tui::paint::PaintCx<'_, '_>),
>;

fn paint_app(app: &mut App, cx: &mut bmux_tui::paint::PaintCx<'_, '_>) {
    app.viewer.paint(cx);
}

/// Open `target` in the full-screen viewer and return when the user exits.
///
/// # Errors
///
/// Returns an error when this build has no page engine, stdout is not a terminal, `target`
/// cannot be loaded, the terminal or async runtime cannot be set up, or terminal input or
/// drawing fails while the viewer runs.
///
/// # Panics
///
/// Panics when called from within an async context of a Tokio runtime, unless it fails before
/// starting its own runtime.
pub fn run(
    target: &Target,
    settings: EngineSettings,
    rules: SourceRules,
    fetcher: Arc<dyn Fetcher + Send + Sync>,
    styled: bool,
) -> io::Result<()> {
    use std::io::IsTerminal as _;
    let engine = crate::render::builtin_engine().ok_or_else(|| {
        io::Error::other("`bcode open --interactive` needs a build with page rendering")
    })?;
    if !io::stdout().is_terminal() {
        return Err(io::Error::other(
            "`bcode open --interactive` requires terminal stdout",
        ));
    }
    let capabilities = bmux_image::host_caps::detect_from_env();
    let mut viewer = Viewer::new(
        engine,
        settings,
        rules,
        fetcher,
        styled,
        capabilities.any_supported(),
    );
    let size = bmux_tui::terminal_io::terminal_size()?;
    viewer.resize(size.width, size.height);
    // Load before entering the alternate screen, so a failure is reported plainly.
    viewer.open(target);
    if viewer.page.is_none() && viewer.prompt.is_none() {
        return Err(io::Error::other(viewer.status.clone()));
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(present(viewer, capabilities, size))
}

async fn present(
    viewer: Viewer,
    capabilities: bmux_image::host_caps::HostImageCapabilities,
    size: bmux_tui::geometry::Size,
) -> io::Result<()> {
    let guard = bmux_tui::terminal_io::TerminalGuard::enter(std::io::stdout())?;
    let terminal = bmux_tui::terminal::Terminal::new(
        std::io::stdout(),
        Rect::new(0, 0, size.width, size.height),
    );
    let presenter: ViewerPresenter = bmux_tui_runtime::ImageTerminalPresenter::new(
        terminal,
        paint_app,
        capabilities,
        bmux_image::ImageConfig::default(),
    );
    let app = App {
        viewer,
        error: None,
    };
    let (runtime, handle) =
        bmux_tui_runtime::Runtime::new(app, presenter, bmux_tui_runtime::RuntimeConfig::default());
    let input_handle = handle.clone();
    let input = tokio::spawn(async move {
        let mut input = bmux_tui_runtime::ManagedTerminalInput::start(32);
        loop {
            match input.recv().await {
                Some(Ok(Some(event))) => {
                    if input_handle.send_terminal(event).await.is_err() {
                        break;
                    }
                }
                Some(Ok(None)) => {}
                Some(Err(error)) => {
                    let _ = input_handle
                        .send(Message::InputFailed(error.to_string()))
                        .await;
                    break;
                }
                None => break,
            }
        }
        input.shutdown().await;
    });
    let tick_handle = handle.clone();
    let tick = tokio::spawn(async move {
        loop {
            tokio::time::sleep(TICK_INTERVAL).await;
            if tick_handle.send(Message::Tick).await.is_err() {
                break;
            }
        }
    });
    let result = runtime.run().await;
    input.abort();
    tick.abort();
    drop(guard);
    let error = match result {
        Ok(output) => output.program.error,
        Err(bmux_tui_runtime::RuntimeError::Program { error, .. }) => Some(error),
        Err(bmux_tui_runtime::RuntimeError::Presenter { error, .. }) => Some(error.to_string()),
    };
    error.map_or(Ok(()), |error| Err(io::Error::other(error)))
}

#[cfg(test)]
mod tests;

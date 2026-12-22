//! Page surfaces: plugin surfaces that mount an HTML page in their region
//! ([`PluginTuiSurface::page_surface`], `tui-frontend/v6`).
//!
//! Every plugin surface the host opens is wrapped in a [`PageSurfaceView`]. While the surface
//! mounts no page (or this build has no page rendering, or the page carries no renderable
//! HTML) the wrapper forwards everything to the surface, so its own rendering stays the
//! renderer-neutral fallback. While it mounts one:
//!
//! * **Painting.** The page is laid out with the host's page engine at the region's width
//!   (when the width or the page changes, outside painting), painted with `bmux_html_view`,
//!   and scrolled by the host's logical row slices. Painting, clicks and focus come from the
//!   same retained snapshot.
//! * **Input.** `esc` and keys the page has no use for reach the surface (so it can close);
//!   `tab` / `shift+tab` move the page focus; other keys, clicks and paste go to the page.
//! * **Time.** A page with a pending timer or animation frame is ticked when the host polls
//!   or paints the surface, no more often than live pages in the transcript, and asks for a
//!   redraw while it has one.
//! * **Activations.** Links and script navigation follow the page link policy (web links
//!   only); a `bcode.send` call or a submitted form made by the user's input goes to the
//!   surface ([`PluginTuiSurface::page_message`]), which decides what it means. Activations
//!   scripts request on their own are dropped.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;

use bcode_plugin_sdk::interaction::InteractionInput;
use bcode_plugin_sdk::tui::{
    BoxedPluginTuiSurface, FocusedTextFieldEdit, FocusedTextFieldSnapshot, PluginTuiAction,
    PluginTuiEventResult, PluginTuiFocusedTextFieldEditResult, PluginTuiHost, PluginTuiPageMessage,
    PluginTuiPageSurface, PluginTuiSurface, PluginTuiSurfaceUpdateReceiver, PluginTuiTheme,
    PluginTuiWorkShape,
};
use bcode_session_models::SessionId;
use bcode_tui_transcript::layout::producers::page::PageRendering;
use bmux_html::models::{Activation, InputEvent, NodeId};
use bmux_keyboard::KeyCode;
use bmux_tui::event::{Event, MouseEventKind};
use bmux_tui::geometry::Rect;
use bmux_tui::paint::{LocalRect, PaintCx};

use crate::transcript_v2_host::pages::{PageCancellation, PageLayoutWorker, live};

/// `[page]` configuration page surfaces open with.
static ENGINE_CONFIG: std::sync::RwLock<live::PageEngineConfig> =
    std::sync::RwLock::new(live::PageEngineConfig {
        scripts: true,
        limits: bmux_html::models::ResourceLimits {
            island_max_px: bmux_html::models::ResourceLimits::DEFAULT_ISLAND_MAX_PX,
            max_asset_bytes: bmux_html::models::ResourceLimits::DEFAULT_MAX_ASSET_BYTES,
            script_memory_bytes: bmux_html::models::ResourceLimits::DEFAULT_SCRIPT_MEMORY_BYTES,
            script_turn_ms: bmux_html::models::ResourceLimits::DEFAULT_SCRIPT_TURN_MS,
            storage_bytes: bmux_html::models::ResourceLimits::DEFAULT_STORAGE_BYTES,
        },
        max_library_bytes: bcode_page_models::DEFAULT_MAX_LIBRARY_BYTES,
    });

/// Apply `[page]` configuration to page surfaces opened from now on.
pub fn set_engine_config(config: &live::PageEngineConfig) {
    let mut current = ENGINE_CONFIG
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if *current != *config {
        *current = config.clone();
    }
}

/// Document rows a surface first lays out, before it knows which rows show.
const FIRST_WINDOW_ROWS: u32 = 64;

/// The laid-out page of a surface.
struct Mounted {
    key: String,
    width: u16,
    rendering: PageRendering,
}

impl Mounted {
    /// Whether the rendering lists document rows `shown` (a whole rendering lists all).
    fn lists(&self, shown: &std::ops::Range<u32>) -> bool {
        self.rendering
            .snapshot
            .root_rows
            .as_ref()
            .is_none_or(|rows| rows.start <= shown.start && shown.end <= rows.end)
    }
}

/// A plugin surface that may mount a page (module documentation).
pub struct PageSurfaceView {
    inner: BoxedPluginTuiSurface,
    worker: Option<PageLayoutWorker>,
    mounted: Option<Mounted>,
    focus: Option<NodeId>,
    /// Terminal area and first logical row of the last paint.
    painted: Option<(Rect, u32)>,
    /// A pointer press on the page is held: its drags and release go to the page.
    pressed: bool,
    dark: bool,
    next_tick: Option<Instant>,
}

impl PageSurfaceView {
    /// Wrap `inner`; pages lay out with `worker` (none: the surface always renders itself).
    #[must_use]
    pub fn new(inner: BoxedPluginTuiSurface, worker: Option<PageLayoutWorker>) -> Self {
        Self {
            inner,
            worker,
            mounted: None,
            focus: None,
            painted: None,
            pressed: false,
            dark: true,
            next_tick: None,
        }
    }

    /// Wrap `inner` with the built-in page engine under the current `[page]` configuration
    /// ([`set_engine_config`]).
    #[must_use]
    pub fn boxed(inner: BoxedPluginTuiSurface) -> BoxedPluginTuiSurface {
        let config = ENGINE_CONFIG
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        Box::new(Self::new(
            inner,
            crate::transcript_v2_host::pages::builtin_worker()
                .map(|worker| worker.with_config(config)),
        ))
    }

    /// The mounted page, when this host renders it.
    fn page(&self) -> Option<PluginTuiPageSurface> {
        self.worker.as_ref()?;
        self.inner
            .page_surface()
            .filter(|surface| surface.page.html.is_some())
    }

    /// Lay the mounted page out `width` cells wide unless it already is, listing document
    /// rows `shown` (`None`: whichever rows it lists already). The engine paints only the
    /// rows around the view; the surface lays out again as the view leaves them.
    fn ensure_layout(
        &mut self,
        width: u16,
        shown: Option<std::ops::Range<u32>>,
    ) -> Option<&PageRendering> {
        let surface = self.page()?;
        let key = surface.page.render_key();
        let current = self.mounted.as_ref().is_some_and(|mounted| {
            mounted.key == key
                && mounted.width == width
                && shown.as_ref().is_none_or(|shown| mounted.lists(shown))
        });
        if !current {
            self.worker.as_ref()?;
            let window = shown.unwrap_or_else(|| {
                self.painted.map_or(0..FIRST_WINDOW_ROWS, |(area, row)| {
                    row..row.saturating_add(u32::from(area.height))
                })
            });
            self.layout_rows(&surface, width, Some(window))?;
        }
        self.mounted.as_ref().map(|mounted| &mounted.rendering)
    }

    /// Lay the mounted page out `width` cells wide listing document rows `window` (`None`:
    /// all of them).
    fn layout_rows(
        &mut self,
        surface: &PluginTuiPageSurface,
        width: u16,
        window: Option<std::ops::Range<u32>>,
    ) -> Option<()> {
        let key = surface.page.render_key();
        {
            let worker = self.worker.as_ref()?;
            let rendering = worker
                .layout_window(
                    &surface.page,
                    width.max(1),
                    window,
                    (self.dark, true),
                    &PageCancellation::default(),
                )
                .ok()?;
            if self
                .mounted
                .as_ref()
                .is_none_or(|mounted| mounted.key != key)
            {
                self.focus = None;
            }
            self.mounted = Some(Mounted {
                key,
                width,
                rendering,
            });
            // Ticks right away: the page's timers, and the rest of a layout that stopped
            // below the view (`snapshot.pending`), with no input.
            self.next_tick = Some(Instant::now());
        }
        Some(())
    }

    /// Tick the page when it is due and lay it out again when it changed.
    fn tick(&mut self, host: Option<&dyn PluginTuiHost>) {
        let (Some(surface), Some(due)) = (self.page(), self.next_tick) else {
            return;
        };
        let now = Instant::now();
        if due > now {
            if let Some(host) = host {
                host.request_redraw();
            }
            return;
        }
        let Some(mounted) = self.mounted.as_ref() else {
            return;
        };
        let Some(worker) = self.worker.clone() else {
            return;
        };
        let outcome = worker.live(
            bcode_page_engine::live::LiveTarget {
                key: (),
                source_key: mounted.key.clone(),
                page: Arc::new(surface.page),
                width: mounted.width,
                events: Vec::new(),
                tick: true,
            },
            self.dark,
            true,
        );
        self.apply(outcome, false, host);
    }

    /// Install a live outcome; returns the surface's action for the user's activations.
    fn apply(
        &mut self,
        outcome: bcode_page_engine::live::LiveOutcome<()>,
        user: bool,
        host: Option<&dyn PluginTuiHost>,
    ) -> PluginTuiAction {
        if let (Some(rendering), Some(mounted)) = (outcome.rendering, self.mounted.as_mut()) {
            mounted.rendering = rendering;
        }
        if outcome.focus_changed {
            self.focus = outcome.focus;
        }
        self.next_tick = outcome
            .next_wake
            .map(|wake| wake.max(Instant::now() + live::MIN_TICK_INTERVAL));
        if self.next_tick.is_some()
            && let Some(host) = host
        {
            host.request_redraw();
        }
        if !user {
            return PluginTuiAction::Redraw;
        }
        let page = outcome.target.page;
        let mut action = PluginTuiAction::Redraw;
        for activation in outcome.activations.iter().take(live::MAX_MESSAGES_PER_JOB) {
            let message = match activation {
                Activation::Link { href, .. }
                | Activation::Navigate { href }
                | Activation::OpenWindow { href, .. } => {
                    follow_web_link(href);
                    None
                }
                Activation::Submit { fields, .. } => Some(PluginTuiPageMessage {
                    page_id: page.page_id.to_string(),
                    method: "submit".to_owned(),
                    payload: serde_json::to_string(fields).unwrap_or_else(|_| "[]".to_owned()),
                }),
                Activation::HostMessage {
                    bridge,
                    method,
                    payload,
                } if bridge == live::BRIDGE_GLOBAL => Some(PluginTuiPageMessage {
                    page_id: page.page_id.to_string(),
                    method: method.clone(),
                    payload: payload.clone(),
                }),
                Activation::HostMessage { .. }
                | Activation::Toggled { .. }
                | Activation::PostMessage { .. }
                | Activation::CloseWindow { .. } => None,
            };
            if let (Some(message), Some(host)) = (message, host) {
                let answer = self.inner.page_message(&message, host);
                if !matches!(answer, PluginTuiAction::None) {
                    action = answer;
                }
            }
        }
        action
    }

    /// Deliver user input to the mounted page.
    fn dispatch(&mut self, event: InputEvent, host: &dyn PluginTuiHost) -> PluginTuiEventResult {
        let (Some(surface), Some(mounted), Some(worker)) =
            (self.page(), self.mounted.as_ref(), self.worker.clone())
        else {
            return PluginTuiEventResult::from_legacy(PluginTuiAction::None);
        };
        let outcome = worker.live(
            bcode_page_engine::live::LiveTarget {
                key: (),
                source_key: mounted.key.clone(),
                page: Arc::new(surface.page),
                width: mounted.width,
                events: vec![event],
                tick: false,
            },
            self.dark,
            true,
        );
        let action = self.apply(outcome, true, Some(host));
        let mut result = PluginTuiEventResult::consumed();
        result.action = action;
        result
    }

    /// Route input to the mounted page; `None` leaves it to the surface.
    fn page_event(
        &mut self,
        event: &Event,
        host: &dyn PluginTuiHost,
    ) -> Option<PluginTuiEventResult> {
        self.mounted.as_ref()?;
        self.page()?;
        match event {
            Event::Key(stroke) => match stroke.key {
                KeyCode::Escape => None,
                // The page steps through every focus target, those its own scroll panes hide
                // included (it scrolls them there); the new focus comes back with the outcome.
                KeyCode::Tab => Some(self.dispatch(
                    InputEvent::FocusStep {
                        backwards: stroke.modifiers.shift,
                    },
                    host,
                )),
                _ => live::dom_key(*stroke).map(|event| self.dispatch(event, host)),
            },
            Event::Paste(text) => {
                Some(self.dispatch(InputEvent::Text { text: text.clone() }, host))
            }
            Event::Mouse(mouse) => {
                let (area, row) = self.painted?;
                let inside = area.contains(mouse.position);
                // A held press follows the pointer wherever it goes until the release.
                let captured = self.pressed
                    && matches!(mouse.kind, MouseEventKind::Drag(_) | MouseEventKind::Up(_));
                // Hovering runs the page synchronously here, so plain moves are not forwarded.
                if (!inside && !captured) || mouse.kind == MouseEventKind::Move {
                    return None;
                }
                match mouse.kind {
                    MouseEventKind::Down(_) => self.pressed = true,
                    MouseEventKind::Up(_) => self.pressed = false,
                    _ => {}
                }
                let point = bmux_html::models::CellPoint::new(
                    u32::from(mouse.position.x.saturating_sub(area.x)),
                    u32::from(mouse.position.y.saturating_sub(area.y)) + row,
                );
                let event = bmux_html_view::pointer_input(mouse, point)?;
                let wheel = matches!(event, InputEvent::Wheel { .. });
                let result = self.dispatch(event, host);
                // The wheel still scrolls the surface.
                (!wheel).then_some(result)
            }
            _ => None,
        }
    }

    /// Paint the mounted page from logical row `row` into `area`; false when no page is
    /// mounted (the surface then renders itself).
    fn paint_page(&mut self, area: Rect, row: u16, frame: &mut PaintCx<'_, '_>) -> bool {
        let shown = u32::from(row)..u32::from(row).saturating_add(u32::from(area.height));
        if self.page().is_none() || self.ensure_layout(area.width, Some(shown)).is_none() {
            self.painted = None;
            return false;
        }
        let Some(mounted) = self.mounted.as_ref() else {
            return false;
        };
        let state = bmux_html_view::HtmlViewState {
            scroll_row: u32::from(row),
            focus: self.focus,
        };
        let options = bmux_html_view::HtmlViewOptions::new(format!("page-surface:{}", mounted.key));
        let view = bmux_html_view::HtmlView::new(&mounted.rendering.snapshot, &state, &options)
            .with_rasters(&mounted.rendering.rasters);
        frame.with_child(
            i32::from(area.x),
            i64::from(area.y),
            LocalRect::new(0, 0, area.width, area.height),
            |child| {
                let node = bmux_tui::component::LayoutNode::leaf(
                    bmux_tui::component::LayoutId::new("page-surface"),
                    bmux_tui::component::LogicalSize::new(
                        u64::from(area.width),
                        u64::from(area.height),
                    ),
                );
                bmux_tui::component::Component::paint(&view, &node, child);
            },
        );
        self.painted = Some((area, u32::from(row)));
        true
    }

    fn observe_theme(&mut self, theme: Option<&PluginTuiTheme>) {
        if let Some(bmux_tui::style::Color::Rgb(r, g, b)) = theme.and_then(|theme| theme.canvas.bg)
        {
            let luma = u32::from(r) * 299 + u32::from(g) * 587 + u32::from(b) * 114;
            self.dark = luma < 128_000;
        }
    }
}

/// Follow a web link of a page surface through the safe opener; other links are inert.
fn follow_web_link(href: &str) {
    if let crate::transcript_v2_host::pages::PageLinkTarget::Web(url) =
        crate::transcript_v2_host::pages::page_link_target(href)
    {
        let destination = bcode_markdown_render::resolve_markdown_destination(&url, None);
        #[cfg(not(test))]
        if let Err(error) = crate::markdown_activation::activate_markdown_destination(&destination)
        {
            tracing::debug!(target: "bcode_tui::page", %error, "cannot open a page surface link");
        }
        #[cfg(test)]
        let _ = destination;
    }
}

impl PluginTuiSurface for PageSurfaceView {
    fn page_surface(&self) -> Option<PluginTuiPageSurface> {
        self.inner.page_surface()
    }

    fn page_message(
        &mut self,
        message: &PluginTuiPageMessage,
        host: &dyn PluginTuiHost,
    ) -> PluginTuiAction {
        self.inner.page_message(message, host)
    }

    fn take_canonical_input(&mut self) -> Option<InteractionInput> {
        self.inner.take_canonical_input()
    }

    fn apply_canonical_snapshot(&mut self, snapshot: serde_json::Value) -> Result<(), String> {
        self.inner.apply_canonical_snapshot(snapshot)
    }

    fn take_completion_responsibility(
        &mut self,
    ) -> Result<
        Option<
            Box<dyn bcode_plugin_sdk::tui::portable::settlement::FrontendCompletionResponsibility>,
        >,
        bcode_plugin_sdk::tui::portable::settlement::CompletionResponsibilityError,
    > {
        self.inner.take_completion_responsibility()
    }

    fn take_focused_edit_completion_responsibility(
        &mut self,
    ) -> Result<
        Option<
            Box<dyn bcode_plugin_sdk::tui::portable::settlement::FrontendCompletionResponsibility>,
        >,
        bcode_plugin_sdk::tui::portable::settlement::CompletionResponsibilityError,
    > {
        self.inner.take_focused_edit_completion_responsibility()
    }

    fn require_completion_responsibility(
        &mut self,
    ) -> Result<
        Box<dyn bcode_plugin_sdk::tui::portable::settlement::FrontendCompletionResponsibility>,
        bcode_plugin_sdk::tui::portable::settlement::CompletionResponsibilityError,
    > {
        self.inner.require_completion_responsibility()
    }

    fn id(&self) -> &str {
        self.inner.id()
    }

    fn title(&self) -> &str {
        self.inner.title()
    }

    fn retry_resolution_event(&self, event: &Event, host: &dyn PluginTuiHost) -> bool {
        self.inner.retry_resolution_event(event, host)
    }

    fn prepare_keymap(&mut self, host: &dyn PluginTuiHost) {
        self.inner.prepare_keymap(host);
    }

    fn preferred_height(&mut self, width: u16) -> u16 {
        let inner = self.inner.preferred_height(width);
        self.ensure_layout(width, None).map_or(inner, |rendering| {
            u16::try_from(rendering.snapshot.rows.max(1)).unwrap_or(u16::MAX)
        })
    }

    fn render(&mut self, area: Rect, frame: &mut PaintCx<'_, '_>) {
        if !self.paint_page(area, 0, frame) {
            self.inner.render(area, frame);
        }
    }

    fn render_slice(
        &mut self,
        logical_height: u16,
        logical_row_offset: u16,
        destination: Rect,
        frame: &mut PaintCx<'_, '_>,
    ) {
        if !self.paint_page(destination, logical_row_offset, frame) {
            self.inner
                .render_slice(logical_height, logical_row_offset, destination, frame);
        }
    }

    fn render_slice_with_host(
        &mut self,
        logical_height: u16,
        logical_row_offset: u16,
        destination: Rect,
        frame: &mut PaintCx<'_, '_>,
        host: &dyn PluginTuiHost,
    ) {
        self.tick(Some(host));
        if !self.paint_page(destination, logical_row_offset, frame) {
            self.inner.render_slice_with_host(
                logical_height,
                logical_row_offset,
                destination,
                frame,
                host,
            );
        }
    }

    fn focused_row_range(&mut self, width: u16) -> Option<std::ops::Range<u16>> {
        if self.page().is_none() {
            return self.inner.focused_row_range(width);
        }
        let focus = self.focus?;
        let listed = self
            .ensure_layout(width, None)?
            .snapshot
            .focusables
            .iter()
            .any(|focusable| focusable.node == focus);
        if !listed {
            // Focus moved off the listed rows: find it in the whole document.
            let surface = self.page()?;
            self.layout_rows(&surface, width, None)?;
        }
        let rendering = &self.mounted.as_ref()?.rendering;
        let rect = rendering
            .snapshot
            .focusables
            .iter()
            .find(|focusable| focusable.node == focus)?
            .rect;
        let start = u16::try_from(rect.row).ok()?;
        Some(start..start.saturating_add(u16::try_from(rect.height).unwrap_or(1)))
    }

    fn render_with_theme(
        &mut self,
        area: Rect,
        frame: &mut PaintCx<'_, '_>,
        theme: Option<&PluginTuiTheme>,
    ) {
        self.observe_theme(theme);
        if !self.paint_page(area, 0, frame) {
            self.inner.render_with_theme(area, frame, theme);
        }
    }

    fn render_with_host(
        &mut self,
        area: Rect,
        frame: &mut PaintCx<'_, '_>,
        theme: Option<&PluginTuiTheme>,
        host: &dyn PluginTuiHost,
    ) {
        self.observe_theme(theme);
        self.tick(Some(host));
        if !self.paint_page(area, 0, frame) {
            self.inner.render_with_host(area, frame, theme, host);
        }
    }

    fn retained_selection_text(&self) -> BTreeMap<bmux_tui::selection::SelectionContentId, String> {
        self.inner.retained_selection_text()
    }

    fn retained_modal_scopes(&self) -> Vec<bmux_tui::focus::FocusScopeId> {
        self.inner.retained_modal_scopes()
    }

    fn handle_event(&mut self, event: &Event, host: &dyn PluginTuiHost) -> PluginTuiAction {
        match self.page_event(event, host) {
            Some(result) => result.action,
            None => self.inner.handle_event(event, host),
        }
    }

    fn handle_event_result(
        &mut self,
        event: &Event,
        host: &dyn PluginTuiHost,
    ) -> PluginTuiEventResult {
        match self.page_event(event, host) {
            Some(result) => result,
            None => self.inner.handle_event_result(event, host),
        }
    }

    fn focused_text_field(&self) -> Option<FocusedTextFieldSnapshot> {
        if self.page().is_some() {
            return None;
        }
        self.inner.focused_text_field()
    }

    fn apply_focused_text_field_edit(
        &mut self,
        edit: &FocusedTextFieldEdit,
        host: &dyn PluginTuiHost,
    ) -> PluginTuiEventResult {
        self.inner.apply_focused_text_field_edit(edit, host)
    }

    fn focused_text_field_event(
        &mut self,
        event: &Event,
        host: &dyn PluginTuiHost,
    ) -> PluginTuiEventResult {
        if self.page().is_some() {
            return PluginTuiEventResult::from_legacy(PluginTuiAction::None);
        }
        self.inner.focused_text_field_event(event, host)
    }

    fn apply_focused_text_field_edit_result(
        &mut self,
        edit: &FocusedTextFieldEdit,
        host: &dyn PluginTuiHost,
    ) -> PluginTuiFocusedTextFieldEditResult {
        self.inner.apply_focused_text_field_edit_result(edit, host)
    }

    fn take_focused_text_field_edit_result(
        &mut self,
    ) -> Option<PluginTuiFocusedTextFieldEditResult> {
        self.inner.take_focused_text_field_edit_result()
    }

    fn attach_updates(&mut self, updates: PluginTuiSurfaceUpdateReceiver) {
        self.inner.attach_updates(updates);
    }

    fn session_navigation_finished(&mut self, session_id: SessionId, result: Result<(), String>) {
        self.inner.session_navigation_finished(session_id, result);
    }

    fn work_shape(&self) -> PluginTuiWorkShape {
        self.inner.work_shape()
    }

    fn poll(&mut self, host: &dyn PluginTuiHost) -> PluginTuiAction {
        let action = self.inner.poll(host);
        if self.next_tick.is_some_and(|due| due <= Instant::now()) {
            host.request_redraw();
        }
        action
    }

    fn has_pending_effects(&self) -> bool {
        self.inner.has_pending_effects()
    }

    fn drain_effects<'a>(
        &'a mut self,
        host: &'a dyn PluginTuiHost,
    ) -> Pin<Box<dyn Future<Output = PluginTuiAction> + Send + 'a>> {
        self.inner.drain_effects(host)
    }
}

#[cfg(test)]
#[path = "plugin_page_surface_tests.rs"]
mod tests;

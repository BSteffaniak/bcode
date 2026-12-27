//! `/machines`: the panel inside Bcode's terminal interface.
use super::host::{Door, Host};
use crate::SURFACE;
use bcode_machines_ui::{MachinesHost, MachinesUi, keymap::Action};
use bcode_plugin_sdk::tui::{
    BoxedPluginTuiSurface, PluginTuiAction, PluginTuiEventResult, PluginTuiHost, PluginTuiRegistry,
    PluginTuiSurface, PluginTuiSurfaceFactory, PluginTuiSurfaceFuture, PluginTuiSurfaceOpenRequest,
    PluginTuiTheme,
};
use bmux_tui::{
    event::{Event, EventOutcome},
    geometry::Rect,
    paint::{LocalRect, PaintCx},
};
use std::{
    sync::{Arc, Mutex, PoisonError},
    time::Instant,
};

/// The panel and its keys, for Bcode's terminal interface.
pub fn tui_registry() -> PluginTuiRegistry {
    let mut registry = PluginTuiRegistry::default();
    for action in Action::ALL {
        registry.register_keymap_action(action.definition());
    }
    registry.register_factory(Box::new(Factory));
    registry
}

struct Factory;

impl PluginTuiSurfaceFactory for Factory {
    fn surface_kind(&self) -> &'static str {
        SURFACE
    }

    fn open(&self, _request: PluginTuiSurfaceOpenRequest) -> PluginTuiSurfaceFuture {
        Box::pin(async {
            let runtime = tokio::runtime::Handle::try_current()
                .map_err(|error| format!("the panel needs Bcode's runtime: {error}"))?;
            let host = Host::new(runtime, Door::Elsewhere);
            Ok(Box::new(Surface::new(Arc::new(host))) as BoxedPluginTuiSurface)
        })
    }
}

struct Surface {
    host: Arc<Host>,
    ui: MachinesUi,
    /// Bcode, from the first call that lent it.
    bcode: Option<Arc<dyn PluginTuiHost>>,
    /// Where the panel was drawn last, to bring the pointer into its coordinates.
    origin: (u16, u16),
    /// When the next frame was asked for.
    next_frame: Arc<Mutex<Option<Instant>>>,
}

impl Surface {
    fn new(host: Arc<Host>) -> Self {
        Self {
            ui: MachinesUi::new(Arc::clone(&host) as Arc<dyn MachinesHost>),
            host,
            bcode: None,
            origin: (0, 0),
            next_frame: Arc::default(),
        }
    }

    /// Keep Bcode for what happens between its calls.
    fn retain(&mut self, bcode: &dyn PluginTuiHost) {
        if self.bcode.is_some() {
            return;
        }
        if let Some(bcode) = bcode.retained_product_host() {
            let drawn_by = Arc::clone(&bcode);
            self.host
                .connect_redraw(Arc::new(move || drawn_by.request_redraw()));
            self.bcode = Some(bcode);
        }
    }

    /// Ask for the frame that a moving part of the panel needs.
    fn schedule(&self, now: Instant, due: Option<Instant>) {
        let (Some(due), Some(bcode)) = (due, &self.bcode) else {
            return;
        };
        let mut next = lock(&self.next_frame);
        if next.is_some_and(|at| at <= due && at > now) {
            return;
        }
        *next = Some(due);
        drop(next);
        let (next, redraw) = (Arc::clone(&self.next_frame), Arc::clone(bcode));
        bcode.spawn(Box::pin(async move {
            tokio::time::sleep_until(tokio::time::Instant::from_std(due)).await;
            let mut next = lock(&next);
            if *next == Some(due) {
                *next = None;
            }
            drop(next);
            redraw.request_redraw();
        }));
    }

    fn local(&self, event: &Event) -> Event {
        let mut event = event.clone();
        if let Event::Mouse(mouse) = &mut event {
            mouse.position.x = mouse.position.x.saturating_sub(self.origin.0);
            mouse.position.y = mouse.position.y.saturating_sub(self.origin.1);
        }
        event
    }
}

fn lock<T>(value: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

impl PluginTuiSurface for Surface {
    fn id(&self) -> &'static str {
        SURFACE
    }

    fn title(&self) -> &'static str {
        "Machines"
    }

    fn prepare_keymap(&mut self, host: &dyn PluginTuiHost) {
        self.retain(host);
    }

    fn preferred_height(&mut self, _width: u16) -> u16 {
        u16::MAX
    }

    fn render(&mut self, area: Rect, frame: &mut PaintCx<'_, '_>) {
        self.render_with_theme(area, frame, None);
    }

    fn render_with_theme(
        &mut self,
        area: Rect,
        frame: &mut PaintCx<'_, '_>,
        theme: Option<&PluginTuiTheme>,
    ) {
        if let Some(theme) = theme.and_then(PluginTuiTheme::component_theme) {
            self.host.present(&theme);
        }
        let now = Instant::now();
        self.origin = (area.x, area.y);
        let local = LocalRect::new(0, 0, area.width, area.height);
        let ui = &mut self.ui;
        frame.with_child(i32::from(area.x), i64::from(area.y), local, |cx| {
            ui.paint(cx, now);
        });
        let due = self.ui.advance(now);
        self.schedule(now, due);
    }

    fn render_with_host(
        &mut self,
        area: Rect,
        frame: &mut PaintCx<'_, '_>,
        theme: Option<&PluginTuiTheme>,
        host: &dyn PluginTuiHost,
    ) {
        self.retain(host);
        self.render_with_theme(area, frame, theme);
    }

    fn handle_event(&mut self, event: &Event, host: &dyn PluginTuiHost) -> PluginTuiAction {
        self.handle_event_result(event, host).action
    }

    fn handle_event_result(
        &mut self,
        event: &Event,
        host: &dyn PluginTuiHost,
    ) -> PluginTuiEventResult {
        self.retain(host);
        let now = Instant::now();
        let response = self.ui.handle_event(&self.local(event), now);
        if response.exit {
            return PluginTuiEventResult {
                outcome: EventOutcome::Handled,
                action: PluginTuiAction::Close { outcome: None },
            };
        }
        // The panel has the whole screen: what it does not use goes nowhere else.
        if response.redraw {
            PluginTuiEventResult {
                outcome: EventOutcome::Redraw,
                action: PluginTuiAction::Redraw,
            }
        } else {
            PluginTuiEventResult::consumed()
        }
    }

    fn poll(&mut self, host: &dyn PluginTuiHost) -> PluginTuiAction {
        self.retain(host);
        if self.ui.poll(Instant::now()) {
            PluginTuiAction::Redraw
        } else {
            PluginTuiAction::None
        }
    }

    fn has_pending_effects(&self) -> bool {
        false
    }
}

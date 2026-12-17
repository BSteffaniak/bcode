//! The Atlas application state: session panels on a BMUX plane.
//!
//! Every frame paints one [`Plane`] whose items are session panels. In this milestone one panel
//! is snapped: locked to the viewport ([`ViewportLock`]) and painted at the `Live` band, so it
//! reads as an ordinary chat at native 1:1 cells. Pointer input reaches panels through the
//! plane's [`LiveInput`], over exactly the layouts the plane painted; the keyboard goes to the
//! selected panel's composer (or its dock), as on every zoom level of the full plane.

use std::collections::BTreeMap;

use bcode_session_models::SessionId;
use bmux_tui::event::Event;
use bmux_tui::geometry::Rect;
use bmux_tui::paint::PaintCx;
use bmux_tui_components::plane::{
    ItemContent, ItemId, LiveInput, Plane, PlaneIndex, PlaneItem, PlaneItems, PlaneOptions,
    PlanePaint, PlaneState, PlaneStyles, WorldRect,
};

use crate::bands::Band;
use crate::bands::live::LiveBand;
use crate::camera::ViewportLock;
use crate::feed::{FeedCommand, FeedUpdate};
use crate::keymap::AtlasKeymap;
use crate::panel::{Dispatch, Effect, PanelId, SessionPanel};
use crate::theme::AtlasTheme;

/// Where a panel's daemon work runs: the client runtime in production, a recorder in tests.
pub trait Host {
    /// Run `dispatch` for `panel`; its settlement comes back as [`AppMessage::Settled`].
    fn dispatch(&self, panel: PanelId, dispatch: Dispatch);
    /// Send `command` to `panel`'s feed.
    fn feed(&self, panel: PanelId, command: FeedCommand);
}

/// What the client runtime reports to the application.
#[derive(Debug)]
pub enum AppMessage {
    /// A panel's feed reported.
    Feed {
        /// The panel.
        panel: PanelId,
        /// What it reported.
        update: FeedUpdate,
    },
    /// A panel's action finished.
    Settled {
        /// The panel.
        panel: PanelId,
        /// What the user asked for.
        label: &'static str,
        /// Why it failed, when it did.
        error: Option<String>,
    },
}

/// What handling an input or message asks of the runtime.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Outcome {
    /// Draw again.
    pub redraw: bool,
    /// Leave Atlas.
    pub quit: bool,
}

/// The session panels as plane items.
pub struct PanelItems<'a> {
    panels: &'a BTreeMap<PanelId, SessionPanel>,
    rects: &'a BTreeMap<PanelId, WorldRect>,
    theme: &'a AtlasTheme,
    keymap: &'a AtlasKeymap,
}

impl PanelItems<'_> {
    fn panel(&self, id: ItemId) -> Option<(&SessionPanel, WorldRect)> {
        let key = PanelId(id.0);
        Some((self.panels.get(&key)?, *self.rects.get(&key)?))
    }
}

impl PlaneItems for PanelItems<'_> {
    fn item(&self, id: ItemId) -> Option<PlaneItem<'_>> {
        let (panel, rect) = self.panel(id)?;
        let title = panel
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.title.clone())
            .unwrap_or_else(|| panel.session_id.to_string());
        Some(PlaneItem::new(id, rect, title))
    }

    fn content(&self, id: ItemId) -> Option<ItemContent<'_>> {
        let (panel, rect) = self.panel(id)?;
        match Band::for_screen(rect.width, rect.height, 1.0) {
            Band::Live => Some(
                ItemContent::component(LiveBand {
                    panel,
                    theme: self.theme,
                    keymap: self.keymap,
                })
                .framed(false),
            ),
        }
    }
}

/// The application.
pub struct Atlas<H> {
    host: H,
    panels: BTreeMap<PanelId, SessionPanel>,
    rects: BTreeMap<PanelId, WorldRect>,
    selected: Option<PanelId>,
    next_panel: u64,
    plane: PlaneState,
    index: PlaneIndex,
    lock: ViewportLock,
    live: LiveInput,
    painted: Option<PlanePaint>,
    styles: PlaneStyles,
    theme: AtlasTheme,
    keymap: AtlasKeymap,
}

impl<H: Host> Atlas<H> {
    /// An empty plane whose daemon work runs on `host`.
    #[must_use]
    pub fn new(host: H, keymap: AtlasKeymap) -> Self {
        Self {
            host,
            panels: BTreeMap::new(),
            rects: BTreeMap::new(),
            selected: None,
            next_panel: 1,
            plane: PlaneState::default(),
            index: PlaneIndex::new(64.0),
            lock: ViewportLock::default(),
            live: LiveInput::default(),
            painted: None,
            styles: PlaneStyles::default(),
            theme: AtlasTheme::default(),
            keymap,
        }
    }

    /// Add a panel for `session_id` and snap it (select it and lock it to the viewport).
    pub fn open(&mut self, session_id: SessionId) -> PanelId {
        let id = PanelId(self.next_panel);
        self.next_panel += 1;
        self.panels.insert(id, SessionPanel::new(id, session_id));
        self.selected = Some(id);
        let _ = self.live.focus(Some(ItemId(id.0)));
        id
    }

    /// The host daemon work runs on.
    #[must_use]
    pub const fn host(&self) -> &H {
        &self.host
    }

    /// The panel `id`.
    #[must_use]
    pub fn panel(&self, id: PanelId) -> Option<&SessionPanel> {
        self.panels.get(&id)
    }

    /// The panel `id`, mutably.
    pub fn panel_mut(&mut self, id: PanelId) -> Option<&mut SessionPanel> {
        self.panels.get_mut(&id)
    }

    /// The selected panel.
    #[must_use]
    pub const fn selected(&self) -> Option<PanelId> {
        self.selected
    }

    /// What the last paint reported.
    #[must_use]
    pub const fn painted(&self) -> Option<&PlanePaint> {
        self.painted.as_ref()
    }

    /// The plane's camera state.
    #[must_use]
    pub const fn plane(&self) -> &PlaneState {
        &self.plane
    }

    /// Paint the plane into `viewport`.
    pub fn render(&mut self, cx: &mut PaintCx<'_, '_>, viewport: Rect) {
        if let Some(selected) = self.selected
            && !self.lock.is_locked_to(viewport)
        {
            let rect = self.lock.fill(&mut self.plane, viewport);
            self.rects.insert(selected, rect);
            self.index = PlaneIndex::from_items([(ItemId(selected.0), rect)]);
        }
        let items = PanelItems {
            panels: &self.panels,
            rects: &self.rects,
            theme: &self.theme,
            keymap: &self.keymap,
        };
        let options = PlaneOptions {
            overview: None,
            zoom_control: None,
            ..PlaneOptions::DEFAULT
        };
        let plane = Plane::new(&items, &self.index, self.styles)
            .options(options)
            .hit_prefix("atlas.plane")
            .focused(self.selected.map(|id| ItemId(id.0)));
        self.painted = Some(plane.paint(cx, &mut self.plane, viewport));
    }

    /// Handle one terminal event.
    pub fn handle_event(&mut self, event: &Event) -> Outcome {
        let outcome = match event {
            Event::Key(_) | Event::Paste(_) => self.keyboard(event),
            Event::Mouse(_) => self.pointer(event),
            Event::Resize(_) => Outcome {
                redraw: true,
                quit: false,
            },
            _ => Outcome::default(),
        };
        self.after_input(outcome)
    }

    fn keyboard(&mut self, event: &Event) -> Outcome {
        let Some(id) = self.selected else {
            return Outcome::default();
        };
        let rows = self.transcript_rows(id);
        let Some(panel) = self.panels.get_mut(&id) else {
            return Outcome::default();
        };
        let handled = panel.handle_input(event, &self.keymap, rows);
        self.run_effects(id, handled.effects, handled.redraw)
    }

    fn pointer(&mut self, event: &Event) -> Outcome {
        let Some(painted) = self.painted.as_ref() else {
            return Outcome::default();
        };
        let items = PanelItems {
            panels: &self.panels,
            rects: &self.rects,
            theme: &self.theme,
            keymap: &self.keymap,
        };
        let routing = self.live.route(event, &items, painted);
        let mut redraw = routing.needs_redraw();
        if let Some(item) = routing.item
            && let Some(panel) = self.panels.get_mut(&PanelId(item.0))
        {
            redraw |= panel.transcript.drain_pressed();
            if routing.consumed() {
                redraw = true;
            }
        }
        Outcome {
            redraw,
            quit: false,
        }
    }

    /// Rows of the selected transcript's viewport, from its last layout.
    fn transcript_rows(&self, id: PanelId) -> u64 {
        self.panels
            .get(&id)
            .and_then(|panel| panel.transcript.list.borrow().resolved())
            .map_or_else(
                || u64::from(self.plane.viewport().height),
                |resolved| resolved.viewport_height,
            )
    }

    fn run_effects(&self, id: PanelId, effects: Vec<Effect>, redraw: bool) -> Outcome {
        let mut outcome = Outcome {
            redraw,
            quit: false,
        };
        for effect in effects {
            match effect {
                Effect::Quit => outcome.quit = true,
                Effect::Dispatch(dispatch) => self.host.dispatch(id, *dispatch),
                Effect::Feed(command) => self.host.feed(id, command),
            }
        }
        outcome
    }

    fn after_input(&mut self, outcome: Outcome) -> Outcome {
        let page = self.request_pages();
        Outcome {
            redraw: outcome.redraw || page.redraw,
            quit: outcome.quit,
        }
    }

    /// Ask for older pages where a reader nears the top of the loaded history. Call after each
    /// committed frame too: a resize or a short window can reveal the top without input.
    pub fn request_pages(&mut self) -> Outcome {
        let mut redraw = false;
        let ids: Vec<PanelId> = self.panels.keys().copied().collect();
        for id in ids {
            if let Some(effect) = self.panels.get_mut(&id).and_then(SessionPanel::wants_older) {
                redraw = true;
                let _ = self.run_effects(id, vec![effect], false);
            }
        }
        Outcome {
            redraw,
            quit: false,
        }
    }

    /// Handle one message from the client runtime.
    pub fn handle_message(&mut self, message: AppMessage) -> Outcome {
        let (id, effects) = match message {
            AppMessage::Feed { panel, update } => {
                let Some(state) = self.panels.get_mut(&panel) else {
                    return Outcome::default();
                };
                let effects = match update {
                    FeedUpdate::Snapshot(snapshot) => state.apply_snapshot(snapshot),
                    FeedUpdate::Draft(draft) => {
                        if state.composer_text().is_empty() {
                            state.set_composer_text(&draft);
                        }
                        Vec::new()
                    }
                    FeedUpdate::PageSettled { error } => {
                        state.page_settled(error);
                        Vec::new()
                    }
                    FeedUpdate::Failed { message } => {
                        state.failed = Some(message);
                        Vec::new()
                    }
                };
                (panel, effects)
            }
            AppMessage::Settled {
                panel,
                label,
                error,
            } => {
                if let Some(state) = self.panels.get_mut(&panel) {
                    state.action_settled(label, error);
                }
                (panel, Vec::new())
            }
        };
        let outcome = self.run_effects(id, effects, true);
        self.after_input(outcome)
    }
}

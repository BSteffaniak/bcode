//! [`WorkflowUi`]: the embeddable component.
//!
//! The component never owns the terminal. A host loop drives it:
//!
//! 1. [`WorkflowUi::poll`] drains feeds and finished actions (call it when the host's redraw
//!    callback fires, or every frame);
//! 2. [`WorkflowUi::handle_event`] applies terminal input;
//! 3. [`WorkflowUi::paint`] draws into a paint context;
//! 4. [`WorkflowUi::advance`] steps animations and says when the next frame is due.
//!
//! [`crate::run`] is such a loop for standalone use.

mod actions;
mod keys;
mod pointer;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Instant;

use bcode_workflow_models::RunId;
use bmux_keyboard::KeyStroke;
use bmux_tui::component::{Constraints, EventCx, LayoutCx, LayoutId, LayoutNode};
use bmux_tui::event::Event;
use bmux_tui::geometry::{Rect, Size};
use bmux_tui::paint::PaintCx;
use bmux_tui_components::panel_layout::{
    Direction, PanelEvent, PanelKeymap, PanelLayout, PanelLayoutOptions, PanelSpec, Size as Cells,
    Target, panel, row,
};
use bmux_tui_components::tab_bar::TabBarState;

use crate::graph::{GraphView, Motion, PlanePaintRequest};
use crate::host::WorkflowUiHost;
use crate::keymap::{Action, Keymap};
use crate::state::{Area, Author, Catalog, Inspector, Leaving, Modal, Pane, RunView, Runs};
use crate::styles::Styles;
use crate::view::{self, Frame, PLANE_SLOT};

use actions::Completion;

/// How every run id begins.
const RUN_ID_PREFIX: &str = "run-";

/// How the component starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UiOptions {
    /// The area shown first.
    pub area: Area,
    /// Animation.
    pub motion: Motion,
}

impl Default for UiOptions {
    fn default() -> Self {
        Self {
            area: Area::Discover,
            motion: Motion::Full,
        }
    }
}

/// What handling an event asks of the loop driving the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Response {
    /// The event was for the UI.
    pub handled: bool,
    /// Paint again.
    pub redraw: bool,
    /// The user asked to leave.
    pub exit: bool,
}

impl Response {
    const IGNORED: Self = Self {
        handled: false,
        redraw: false,
        exit: false,
    };
    const HANDLED: Self = Self {
        handled: true,
        redraw: false,
        exit: false,
    };
    const REDRAW: Self = Self {
        handled: true,
        redraw: true,
        exit: false,
    };
}

/// A message under the body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toast {
    /// The text.
    pub text: String,
    /// It reports a failure.
    pub error: bool,
}

/// The panel layout of the list, plane and inspector, kept across frames so the user's
/// arrangement stays: dragged dividers, moved, stacked, minimized, maximized and closed
/// panes.
///
/// Its rules give the narrower arrangements: below [`SizeClass::WIDE_MIN`] columns the
/// inspector moves under the list (beside the plane), and below [`SizeClass::MEDIUM_MIN`] only
/// the focused pane shows, switched with the page tabs.
///
/// [`SizeClass::WIDE_MIN`]: crate::view::SizeClass::WIDE_MIN
/// [`SizeClass::MEDIUM_MIN`]: crate::view::SizeClass::MEDIUM_MIN
#[derive(Debug)]
pub struct Panels {
    pub(crate) layout: RefCell<PanelLayout<Pane>>,
    /// Keys of a panel command sequence (`ctrl+w` …) typed so far.
    pending: Vec<KeyStroke>,
}

impl Default for Panels {
    fn default() -> Self {
        let side = PanelSpec::new().min(16, 4);
        let layout = PanelLayout::new(row([
            panel(Pane::List).size(Cells::cells(34)),
            panel(Pane::Plane).fill(),
            panel(Pane::Inspector).size(Cells::cells(44)),
        ]))
        .with_options(PanelLayoutOptions {
            focus_only_below: Some(view::SizeClass::MEDIUM_MIN),
            // The page tabs name the pane shown alone.
            bare_when_alone: true,
            ..PanelLayoutOptions::default()
        })
        .with_spec(&Pane::List, side.clone())
        .with_spec(&Pane::Inspector, side)
        .with_spec(&Pane::Plane, PanelSpec::new().min(20, 4).closable(false))
        .relocate_below(
            &Pane::Inspector,
            view::SizeClass::WIDE_MIN,
            Target::Edge {
                of: Pane::List,
                side: Direction::Down,
            },
        );
        Self {
            layout: RefCell::new(layout),
            pending: Vec::new(),
        }
    }
}

impl Panels {
    /// Whether `pane` is shown (not closed).
    pub(crate) fn is_open(&self, pane: Pane) -> bool {
        !self.layout.borrow().is_closed(&pane)
    }
}

/// What the last paint placed, for routing input through the same geometry.
#[derive(Debug, Default)]
struct Retained {
    size: Size,
    layout: Option<LayoutNode>,
    plane: Option<Rect>,
    fields: Vec<Rect>,
    rows: Option<Rect>,
}

/// The workflow UI.
///
/// It never owns the terminal: a host loop drives it with [`Self::poll`] (feeds and finished
/// actions), [`Self::handle_event`] (terminal input), [`Self::paint`] and [`Self::advance`]
/// (animation and when the next frame is due).
///
/// [`crate::run`] is such a loop.
pub struct WorkflowUi {
    pub(crate) host: Arc<dyn WorkflowUiHost>,
    pub(crate) keymap: Keymap,
    pub(crate) hint_keys: BTreeMap<Action, String>,
    pub(crate) styles: Styles,
    theme_generation: u64,
    pub(crate) area: Area,
    pub(crate) focus: Pane,
    pub(crate) catalog: Catalog,
    pub(crate) runs: Runs,
    pub(crate) author: Author,
    pub(crate) inspector: Inspector,
    pub(crate) modal: Option<Modal>,
    pub(crate) toast: Option<Toast>,
    /// What waits for the user's answer about unsaved changes.
    pub(crate) leaving: Option<Leaving>,
    pub(crate) area_tabs: RefCell<TabBarState>,
    pub(crate) page_tabs: RefCell<TabBarState>,
    pub(crate) panels: Panels,
    completions: (mpsc::Sender<Completion>, mpsc::Receiver<Completion>),
    retained: Retained,
    pending: Vec<KeyStroke>,
    /// A catalog name or run id to open once the catalog has loaded ([`Self::open_target`]).
    target: Option<String>,
    exit: bool,
    motion: Motion,
}

impl std::fmt::Debug for WorkflowUi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkflowUi")
            .field("area", &self.area)
            .field("focus", &self.focus)
            .finish_non_exhaustive()
    }
}

impl WorkflowUi {
    /// A UI over `host`, subscribed to the catalog and the run list.
    #[must_use]
    pub fn new(host: Arc<dyn WorkflowUiHost>, options: UiOptions) -> Self {
        let (keymap, keymap_error) = match Keymap::new(host.keymap_overrides()) {
            Ok(keymap) => (keymap, None),
            Err(error) => (Keymap::defaults(), Some(error.0)),
        };
        let hint_keys = Action::ALL
            .iter()
            .filter_map(|action| keymap.key(*action).map(|key| (*action, key)))
            .collect();
        let mut catalog = Catalog::new(options.motion);
        catalog.live.subscribe(host.subscribe_catalog());
        let mut runs = Runs::default();
        runs.live.subscribe(host.subscribe_runs());
        Self {
            styles: Styles::new(host.theme()),
            theme_generation: host.theme_generation(),
            keymap,
            hint_keys,
            area: options.area,
            focus: Pane::List,
            catalog,
            runs,
            author: Author::new(options.motion),
            inspector: Inspector::default(),
            modal: None,
            leaving: None,
            toast: keymap_error.map(|error| Toast {
                text: format!("keybindings: {error}; using the defaults"),
                error: true,
            }),
            area_tabs: RefCell::new(TabBarState::new(Some(options.area.index()))),
            page_tabs: RefCell::new(TabBarState::new(Some(0))),
            panels: Panels::default(),
            completions: mpsc::channel(),
            retained: Retained::default(),
            pending: Vec::new(),
            target: None,
            exit: false,
            motion: options.motion,
            host,
        }
    }

    /// The area shown.
    #[must_use]
    pub const fn area(&self) -> Area {
        self.area
    }

    /// The focused pane.
    #[must_use]
    pub const fn focus(&self) -> Pane {
        self.focus
    }

    /// Whether the user asked to leave.
    #[must_use]
    pub const fn wants_exit(&self) -> bool {
        self.exit
    }

    /// The message under the body.
    #[must_use]
    pub const fn toast(&self) -> Option<&Toast> {
        self.toast.as_ref()
    }

    /// The open form, when one is open.
    #[must_use]
    pub const fn modal(&self) -> Option<&Modal> {
        self.modal.as_ref()
    }

    /// Whether the editor has changes that are not saved.
    #[must_use]
    pub const fn has_unsaved_changes(&self) -> bool {
        self.author.dirty
    }

    /// The definition being edited.
    #[must_use]
    pub const fn authored(&self) -> Option<&bcode_workflow_models::Workflow> {
        self.author.workflow.as_ref()
    }

    /// The open run.
    #[must_use]
    pub fn open_run_id(&self) -> Option<&RunId> {
        self.runs.open.as_ref().map(|open| &open.run_id)
    }

    /// The plane of the area shown.
    #[must_use]
    pub fn graph(&self) -> Option<&GraphView> {
        match self.area {
            Area::Discover => Some(&self.catalog.preview),
            Area::Runs => self.runs.open.as_ref().map(|open| &open.graph),
            Area::Author => Some(&self.author.graph),
        }
    }

    pub(crate) fn graph_mut(&mut self) -> Option<&mut GraphView> {
        match self.area {
            Area::Discover => Some(&mut self.catalog.preview),
            Area::Runs => self.runs.open.as_mut().map(|open| &mut open.graph),
            Area::Author => Some(&mut self.author.graph),
        }
    }

    /// Where the last paint put the plane.
    #[must_use]
    pub const fn plane_viewport(&self) -> Option<Rect> {
        self.retained.plane
    }

    /// Show `area`; the focused pane stays. Changing area closes an open form, and showing
    /// the runs with none open opens the selected one.
    pub fn set_area(&mut self, area: Area, now: Instant) {
        if self.area != area {
            self.area = area;
            self.modal = None;
            self.inspector.cursor.select(Some(0), 1);
            self.pending.clear();
        }
        if area == Area::Runs && self.runs.open.is_none() {
            self.open_selected_run(now);
        }
    }

    /// Drain feeds and finished actions at `now`; returns whether anything visible changed.
    pub fn poll(&mut self, now: Instant) -> bool {
        let mut changed = false;
        let polled = self.catalog.live.poll();
        changed |= polled.changed;
        if polled.fresh {
            let len = self.catalog.visible().len();
            let selected = self.catalog.cursor.selected().unwrap_or(0);
            self.catalog.cursor.select(Some(selected), len);
            self.sync_preview(now);
            self.resolve_target(now);
        }
        let polled = self.runs.live.poll();
        changed |= polled.changed;
        if polled.fresh {
            let len = self.runs.runs().len();
            let selected = self.selected_run_index().or(Some(0));
            self.runs.cursor.select(selected, len);
            if self.area == Area::Runs && self.runs.open.is_none() {
                self.open_selected_run(now);
            }
            self.resolve_target(now);
        }
        if let Some(open) = self.runs.open.as_mut() {
            let polled = open.live.poll();
            changed |= polled.changed;
            if polled.fresh
                && let Some(snapshot) = open.live.snapshot()
            {
                let graph = snapshot.graph.clone();
                let blocked = snapshot
                    .blocked_tasks()
                    .filter_map(|(task, wait)| Some((task.record.step_key.clone()?, wait)))
                    .collect();
                open.graph.set_graph(graph, now);
                open.graph.set_blocked(blocked);
            }
        }
        while let Ok(completion) = self.completions.1.try_recv() {
            self.complete(completion, now);
            changed = true;
        }
        self.refresh_glance();
        self.refresh_requests();
        if self.host.theme_generation() != self.theme_generation {
            self.theme_generation = self.host.theme_generation();
            self.styles = Styles::new(self.host.theme());
            changed = true;
        }
        changed
    }

    /// The index of the open run in the run list.
    fn selected_run_index(&self) -> Option<usize> {
        let open = self.runs.open.as_ref()?;
        self.runs
            .runs()
            .iter()
            .position(|run| run.run_id == open.run_id)
    }

    /// Follow run `run` on the plane of [`Area::Runs`], without changing the area shown (no-op
    /// when it is already open).
    pub fn open_run(&mut self, run: RunId) {
        if self
            .runs
            .open
            .as_ref()
            .is_some_and(|open| open.run_id == run)
        {
            return;
        }
        let mut live = crate::live::Live::default();
        live.subscribe(self.host.subscribe_run(run.clone()));
        self.runs.open = Some(RunView {
            run_id: run,
            live,
            graph: GraphView::new(self.motion),
        });
        self.inspector.cursor.select(Some(0), 1);
    }

    /// Open what `target` names. Text starting with `run-` is taken as a run id and opens at
    /// once. Anything else waits for the catalog and opens the launch form of the listed entry
    /// with that name (or says why it cannot start); when none is listed, it waits for the run
    /// list and opens the run with that id.
    pub fn open_target(&mut self, target: &str, now: Instant) {
        let target = target.trim();
        if target.is_empty() {
            return;
        }
        if target.starts_with(RUN_ID_PREFIX) {
            self.set_area(Area::Runs, now);
            self.open_run(RunId::from(target));
            return;
        }
        self.set_area(Area::Discover, now);
        self.target = Some(target.to_owned());
        self.resolve_target(now);
    }

    /// Resolve a pending [`Self::open_target`] once the catalog (and, for a name it lacks, the
    /// run list) is known.
    fn resolve_target(&mut self, now: Instant) {
        let Some(target) = self.target.clone() else {
            return;
        };
        if self.catalog.live.snapshot().is_none() {
            return;
        }
        let index = self
            .catalog
            .visible()
            .iter()
            .position(|entry| entry.name == target);
        if let Some(index) = index {
            self.target = None;
            let len = self.catalog.visible().len();
            self.catalog.cursor.select(Some(index), len);
            self.sync_preview(now);
            self.open_launch();
            return;
        }
        if self.runs.live.snapshot().is_none() {
            return;
        }
        self.target = None;
        if self
            .runs
            .runs()
            .iter()
            .any(|run| run.run_id.as_str() == target)
        {
            self.set_area(Area::Runs, now);
            self.open_run(RunId::from(target));
        } else {
            self.say(format!("no workflow or run is named {target}"), true);
        }
    }

    fn open_selected_run(&mut self, _now: Instant) {
        if let Some(run) = self.runs.selected().map(|run| run.run_id.clone()) {
            self.open_run(run);
        }
    }

    /// Show the selected catalog entry's outline.
    pub(crate) fn sync_preview(&mut self, now: Instant) {
        let selected = self.catalog.selected_outline();
        let name = selected.as_ref().map(|(name, _)| name.clone());
        if name == self.catalog.previewed {
            if let Some((_, graph)) = selected {
                self.catalog.preview.set_graph(graph, now);
            }
            return;
        }
        self.catalog.preview.clear();
        self.catalog.previewed = name;
        if let Some((_, graph)) = selected {
            self.catalog.preview.set_graph(graph, now);
        }
    }

    /// Step animations to `now`; returns when the next frame is due (`None` when nothing
    /// moves).
    pub fn advance(&mut self, now: Instant) -> Option<Instant> {
        self.graph_mut().and_then(|graph| graph.advance(now))
    }

    fn sync_tabs(&self) {
        self.area_tabs
            .borrow_mut()
            .set_selected(Some(self.area.index()));
        let page = Pane::ALL.iter().position(|p| *p == self.focus);
        self.page_tabs.borrow_mut().set_selected(page);
        self.inspector
            .tab_bar
            .borrow_mut()
            .set_selected(Some(self.inspector.tabs[self.area.index()]));
    }

    /// Paint the UI into `cx`'s whole area at `now`. Pointer events must arrive in the same
    /// coordinates `cx` paints in.
    pub fn paint(&mut self, cx: &mut PaintCx<'_, '_>, now: Instant) {
        let area = cx.area();
        let size = Size::new(area.width, area.height);
        self.sync_tabs();
        self.sync_panels();
        let (layout, plane, fields, rows) = {
            let frame = Frame::new(self, size.width, size.height);
            let root = view::tree(self, &frame);
            let layout = root.layout(Constraints::tight(size), &mut LayoutCx::default());
            root.paint(&layout, cx);
            let placed = EventCx::new(&layout);
            let find = |id: &str| placed.find_visible_rect(&LayoutId::new(id.to_owned()));
            let plane = find(PLANE_SLOT);
            let fields = self.modal.as_ref().map_or_default(|modal| {
                (0..modal.form().fields.len())
                    .map(|i| find(&format!("{}.{i}", view::FORM_FIELD)).unwrap_or_default())
                    .collect()
            });
            let rows = find(view::INSPECTOR_ROWS);
            (layout, plane, fields, rows)
        };
        if let Some(viewport) = plane.filter(|r| r.width > 0 && r.height > 0) {
            let styles = &self.styles;
            let (graph, editor, prefix) = match self.area {
                Area::Discover => (Some(&mut self.catalog.preview), None, "workflows.outline"),
                Area::Runs => (
                    self.runs.open.as_mut().map(|open| &mut open.graph),
                    None,
                    "workflows.run",
                ),
                Area::Author => (
                    Some(&mut self.author.graph),
                    (!self.author.read_only).then_some(&self.author.editor),
                    "workflows.author",
                ),
            };
            if let Some(graph) = graph {
                graph.paint(
                    cx,
                    PlanePaintRequest {
                        viewport,
                        styles,
                        now,
                        prefix,
                        editor,
                    },
                );
            }
        }
        self.retained = Retained {
            size,
            layout: Some(layout),
            plane,
            fields,
            rows,
        };
    }

    /// Apply one terminal event at `now`.
    pub fn handle_event(&mut self, event: &Event, now: Instant) -> Response {
        let response = match event {
            Event::Key(stroke) => self.key(*stroke, now),
            Event::Mouse(mouse) => self.mouse(*mouse, event, now),
            Event::Paste(text) => self.paste(text, now),
            Event::Resize(_) => Response::REDRAW,
            Event::Focus(_) | Event::Tick | Event::User(_) => Response::IGNORED,
        };
        if response.exit {
            self.exit = true;
        }
        response
    }

    /// Bring the panel layout's focus in line with [`Self::focus`]; focusing a closed pane
    /// opens it again.
    pub(crate) fn sync_panels(&self) {
        let mut layout = self.panels.layout.borrow_mut();
        if layout.focused() != Some(&self.focus) && layout.focus(&self.focus).is_err() {
            let _ = layout.reveal(&self.focus);
        }
        // The application's own changes are not reported back to it.
        let _ = layout.drain_events();
    }

    /// React to what the panel layout did: a focused pane takes the focus, and closing the
    /// focused pane focuses the plane. Returns whether anything happened.
    pub(crate) fn panel_events(&mut self) -> bool {
        let (events, refusal) = {
            let mut layout = self.panels.layout.borrow_mut();
            (layout.drain_events(), layout.take_refusal())
        };
        if let Some(refusal) = refusal {
            self.say(refusal.message(), true);
        }
        let changed = !events.is_empty() || refusal.is_some();
        for event in events {
            match event {
                PanelEvent::Focused(Some(pane)) => self.focus = pane,
                PanelEvent::Closed(pane) if pane == self.focus => self.focus = Pane::Plane,
                _ => {}
            }
        }
        changed
    }

    /// Run a panel command (`ctrl+w` …) for `stroke`, if it is one.
    pub(crate) fn panel_key(&mut self, stroke: KeyStroke) -> Option<Response> {
        // `esc` restores a maximized or zoomed pane, and is the application's otherwise.
        if stroke.key == bmux_keyboard::KeyCode::Escape && self.panels.pending.is_empty() {
            self.sync_panels();
            let restore = bmux_tui_components::panel_layout::PanelCommand::RestoreMaximized;
            self.panels.layout.borrow_mut().command(restore).ok()?;
            self.panel_events();
            return Some(Response::REDRAW);
        }
        let pending = !self.panels.pending.is_empty();
        let mut keys = std::mem::take(&mut self.panels.pending);
        let outcome = PanelKeymap::default().feed(&mut keys, stroke);
        self.panels.pending = keys;
        match outcome {
            bmux_tui_components::panel_layout::KeymapOutcome::Pending => Some(Response::HANDLED),
            bmux_tui_components::panel_layout::KeymapOutcome::Command(command) => {
                self.sync_panels();
                let result = self.panels.layout.borrow_mut().command(command);
                if let Err(refusal) = result {
                    self.say(refusal.message(), true);
                }
                self.panel_events();
                Some(Response::REDRAW)
            }
            // An unknown key after the prefix ends the sequence.
            bmux_tui_components::panel_layout::KeymapOutcome::Ignored => {
                pending.then_some(Response::HANDLED)
            }
        }
    }

    pub(crate) fn say(&mut self, text: impl Into<String>, error: bool) {
        self.toast = Some(Toast {
            text: text.into(),
            error,
        });
    }
}

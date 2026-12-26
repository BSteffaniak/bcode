//! [`MachinesUi`]: the panel as a component that any loop can drive.
mod act;
mod forms;
mod input;

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

use bcode_machines_ui_models::{
    AgentStatus, Ask, Choices, Conversation, Doing, Fleet, Life, MachineKey, MachineStatus, Reach,
    SessionKey, Standing,
};
use bmux_keyboard::KeyStroke;
use bmux_tui::{
    component::{Constraints, EventCx, LayoutCx, LayoutId, LayoutNode},
    geometry::{Rect, Size},
    paint::PaintCx,
};
use bmux_tui_components::{
    button::ButtonState,
    panel_layout::{
        Direction, PanelLayout, PanelLayoutOptions, PanelSpec, Size as Cells, Target as Place,
        panel, row,
    },
    scroll_view::ScrollViewState,
    selectable_list::SelectableListState,
    tab_bar::TabBarState,
    table::TableState,
    text_input::TextInputState,
};

use crate::{
    answer::Draft,
    form::{text_state, typed},
    host::{HostError, MachinesHost},
    keymap::{Action, Keymap},
    live::Live,
    modal::Modal,
    operation::Operation,
    rows::{self, Filter, Grouping, Row, Target},
    styles::Styles,
    view::{self, Arrangement, Click, Frame},
};

/// How long a message stays.
const TOAST: Duration = Duration::from_secs(8);
/// How often times on the screen are brought up to date.
const TICK: Duration = Duration::from_secs(15);
/// A frame of what moves.
const ANIMATION: Duration = Duration::from_millis(120);
/// More buttons are never on the screen.
const BUTTONS: usize = 8;

/// What has the keyboard.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Focus {
    /// The list of machines.
    #[default]
    List,
    /// The details beside it.
    Detail,
    /// The text for the agent.
    Composer,
    /// The filter above the list.
    Filter,
}

/// The two panes.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Pane {
    List,
    Detail,
}

/// A page of the details.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Tab {
    /// What the agent and the user said.
    #[default]
    Conversation,
    /// Checkouts with what is only there.
    Work,
    /// Processor, memory and disk over time.
    Load,
    /// What the machine is.
    Machine,
}

impl Tab {
    /// Every tab, in order.
    pub const ALL: [Self; 4] = [Self::Conversation, Self::Work, Self::Load, Self::Machine];

    /// Its label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Conversation => "Conversation",
            Self::Work => "Work",
            Self::Load => "Load",
            Self::Machine => "Machine",
        }
    }

    pub(crate) fn index(self) -> usize {
        Self::ALL.iter().position(|tab| *tab == self).unwrap_or(0)
    }
}

/// What an event asks of the loop that drives the panel.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Response {
    /// The event was used.
    pub handled: bool,
    /// Draw again.
    pub redraw: bool,
    /// The user wants to leave.
    pub exit: bool,
}

impl Response {
    pub(crate) const IGNORED: Self = Self {
        handled: false,
        redraw: false,
        exit: false,
    };
    pub(crate) const HANDLED: Self = Self {
        handled: true,
        redraw: false,
        exit: false,
    };
    pub(crate) const REDRAW: Self = Self {
        handled: true,
        redraw: true,
        exit: false,
    };
}

/// A message at the bottom.
#[derive(Clone, Debug)]
pub struct Toast {
    pub text: String,
    pub error: bool,
    until: Instant,
}

/// Something that a task of the host brought.
pub enum Completion {
    Step(u64, String),
    Done(u64, Result<Option<String>, HostError>),
    Cancelled(u64),
    Returned(Result<Option<String>, HostError>),
    Choices(Result<Choices, HostError>),
    Losses(MachineKey, Result<Vec<String>, HostError>),
}

/// What the last frame placed where.
#[derive(Default)]
struct Retained {
    size: Size,
    layout: Option<LayoutNode>,
    clicks: Vec<(Rect, Click)>,
    list: Rect,
}

/// The control panel.
///
/// It never owns the terminal. A loop drives it with [`Self::poll`], [`Self::handle_event`],
/// [`Self::paint`] and [`Self::advance`].
pub struct MachinesUi {
    pub(crate) host: Arc<dyn MachinesHost>,
    pub(crate) keymap: Keymap,
    pub(crate) keys: BTreeMap<Action, String>,
    pub(crate) styles: Styles,
    theme_generation: u64,

    pub(crate) live: Live<Fleet>,
    /// The machines as shown: the last snapshot without what was answered since.
    pub(crate) fleet: Fleet,
    /// Requests that were answered here, until a snapshot is without them.
    answered: BTreeSet<String>,
    pub(crate) conversation: Live<Conversation>,
    followed: Option<SessionKey>,
    pub(crate) choices: Option<Result<Choices, String>>,

    pub(crate) grouping: Grouping,
    pub(crate) filter: RefCell<TextInputState>,
    pub(crate) only: Option<Standing>,
    pub(crate) rows: Vec<Row>,
    pub(crate) selected: Option<Target>,
    pub(crate) marked: BTreeSet<MachineKey>,

    pub(crate) focus: Focus,
    pub(crate) tab: Tab,
    pub(crate) draft: Draft,
    pub(crate) composer: RefCell<TextInputState>,
    /// Texts that were begun for other agents.
    drafts: BTreeMap<SessionKey, String>,
    pub(crate) operations: Vec<Operation>,
    next_operation: u64,
    pub(crate) modal: Option<Modal>,
    pub(crate) toast: Option<Toast>,

    // State of components.
    pub(crate) table: RefCell<TableState>,
    pub(crate) list: Cell<SelectableListState>,
    pub(crate) reveal: Cell<bool>,
    pub(crate) tabs: RefCell<TabBarState>,
    pub(crate) scroll: [Cell<ScrollViewState>; Tab::ALL.len()],
    /// Where the conversation is being read.
    pub(crate) place: RefCell<Option<view::Place>>,
    pub(crate) ask_scroll: Cell<ScrollViewState>,
    pub(crate) panels: RefCell<PanelLayout<Pane>>,
    pub(crate) buttons: Vec<Cell<ButtonState>>,

    completions: (mpsc::Sender<Completion>, mpsc::Receiver<Completion>),
    retained: Retained,
    pending: Vec<KeyStroke>,
    pub(crate) born: Instant,
}

impl std::fmt::Debug for MachinesUi {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MachinesUi")
            .field("selected", &self.selected)
            .field("focus", &self.focus)
            .finish_non_exhaustive()
    }
}

impl MachinesUi {
    /// The panel over this host, which it follows from now on.
    #[must_use]
    pub fn new(host: Arc<dyn MachinesHost>) -> Self {
        let now = Instant::now();
        let (keymap, problem) = match Keymap::new(host.keymap_overrides()) {
            Ok(keymap) => (keymap, None),
            Err(error) => (Keymap::defaults(), Some(error.0)),
        };
        let keys = Action::ALL
            .iter()
            .filter_map(|action| keymap.key(*action).map(|key| (*action, key)))
            .collect();
        let mut live = Live::default();
        live.subscribe(host.subscribe_fleet());
        let panels = PanelLayout::new(row([
            panel(Pane::List).size(Cells::Weight(11)),
            panel(Pane::Detail).size(Cells::Weight(9)),
        ]))
        .with_spec(
            &Pane::List,
            PanelSpec::new()
                .min(30, 6)
                .closable(false)
                .minimizable(false),
        )
        .with_spec(
            &Pane::Detail,
            PanelSpec::new()
                .min(34, 8)
                .closable(false)
                .minimizable(false),
        )
        .relocate_below(
            &Pane::Detail,
            Arrangement::SIDE_BY_SIDE,
            Place::Edge {
                of: Pane::List,
                side: Direction::Down,
            },
        );
        let ui = Self {
            styles: Styles::new(&host.theme()),
            theme_generation: host.theme_generation(),
            keymap,
            keys,
            live,
            fleet: Fleet::default(),
            answered: BTreeSet::new(),
            conversation: Live::default(),
            followed: None,
            choices: None,
            grouping: Grouping::default(),
            filter: text_state(""),
            only: None,
            rows: Vec::new(),
            selected: None,
            marked: BTreeSet::new(),
            focus: Focus::List,
            tab: Tab::default(),
            draft: Draft::default(),
            composer: text_state(""),
            drafts: BTreeMap::new(),
            operations: Vec::new(),
            next_operation: 0,
            modal: None,
            toast: problem.map(|problem| Toast {
                text: format!("The keys of the configuration are not used: {problem}"),
                error: true,
                until: now + TOAST,
            }),
            table: RefCell::new(TableState::new(None)),
            list: Cell::new(SelectableListState::new(None)),
            reveal: Cell::new(false),
            tabs: RefCell::new(TabBarState::new(Some(0))),
            scroll: Default::default(),
            place: RefCell::default(),
            ask_scroll: Cell::default(),
            panels: RefCell::new(panels),
            buttons: (0..BUTTONS).map(|_| Cell::default()).collect(),
            completions: mpsc::channel(),
            retained: Retained::default(),
            pending: Vec::new(),
            born: now,
            host,
        };
        ui.follow_end();
        ui.look_up_choices();
        ui
    }

    /// What has the keyboard.
    #[must_use]
    pub const fn focus(&self) -> Focus {
        self.focus
    }

    /// The selected machine.
    #[must_use]
    pub fn selected_machine(&self) -> Option<&MachineStatus> {
        rows::machine_of(&self.fleet, self.selected.as_ref()?)
    }

    /// The selected agent, which is the most urgent one of a selected machine.
    #[must_use]
    pub fn selected_agent(&self) -> Option<&AgentStatus> {
        rows::agent_of(&self.fleet, self.selected.as_ref()?)
    }

    /// The marked machines.
    #[must_use]
    pub const fn marked(&self) -> &BTreeSet<MachineKey> {
        &self.marked
    }

    /// The message at the bottom.
    #[must_use]
    pub fn message(&self) -> Option<&str> {
        self.toast.as_ref().map(|toast| &*toast.text)
    }

    /// Whether a dialog is open.
    #[must_use]
    pub const fn has_dialog(&self) -> bool {
        self.modal.is_some()
    }

    /// Whether the agent can be written to and answered now.
    pub(crate) fn can_reach(machine: &MachineStatus) -> bool {
        machine.life == Life::Running && !matches!(machine.reach, Reach::Unreachable(_))
    }

    pub(crate) fn session(&self) -> Option<SessionKey> {
        Some(SessionKey {
            machine: self.selected_machine()?.key.clone(),
            session: self.selected_agent()?.id.clone(),
        })
    }

    /// What the selected agent waits for first, while it can be answered.
    pub(crate) fn ask(&self) -> Option<&Ask> {
        let machine = self.selected_machine().filter(|one| Self::can_reach(one))?;
        let agent = rows::agent_of(&self.fleet, self.selected.as_ref()?)?;
        (machine.life == Life::Running)
            .then(|| agent.asks.first())
            .flatten()
    }

    /// The machines that an action is for: the marked ones, or else the selected one.
    pub(crate) fn aimed(&self) -> Vec<&MachineStatus> {
        if self.marked.is_empty() {
            return self.selected_machine().into_iter().collect();
        }
        self.fleet
            .machines
            .iter()
            .filter(|machine| self.marked.contains(&machine.key))
            .collect()
    }

    pub(crate) fn filter_now(&self) -> Filter {
        Filter {
            text: typed(&self.filter),
            only: self.only,
        }
    }

    /// Take in what the host brought. Returns whether to draw again.
    pub fn poll(&mut self, now: Instant) -> bool {
        let mut changed = false;
        let polled = self.live.poll();
        changed |= polled.changed;
        if polled.fresh {
            self.take_fleet();
        }
        changed |= self.conversation.poll().changed;
        while let Ok(completion) = self.completions.1.try_recv() {
            self.complete(completion, now);
            changed = true;
        }
        if self.toast.as_ref().is_some_and(|toast| toast.until <= now) {
            self.toast = None;
            changed = true;
        }
        changed | self.follow_theme()
    }

    /// Take the host's theme when it is another one than before.
    pub(crate) fn follow_theme(&mut self) -> bool {
        let generation = self.host.theme_generation();
        if generation == self.theme_generation {
            return false;
        }
        self.theme_generation = generation;
        self.styles = Styles::new(&self.host.theme());
        true
    }

    /// Show the last snapshot, without what was answered here.
    fn take_fleet(&mut self) {
        let Some(snapshot) = self.live.snapshot() else {
            return;
        };
        let mut fleet = snapshot.clone();
        let mut still_asked = BTreeSet::new();
        for agent in fleet
            .machines
            .iter_mut()
            .flat_map(|machine| &mut machine.agents)
        {
            let before = agent.asks.len();
            agent.asks.retain(|ask| {
                let answered = self.answered.contains(&ask.id);
                if answered {
                    still_asked.insert(ask.id.clone());
                }
                !answered
            });
            if agent.asks.is_empty() && before > 0 && agent.doing == Doing::NeedsAnswer {
                agent.doing = Doing::Working;
                agent.activity = Some("goes on with the answer".to_owned());
            }
        }
        self.answered = still_asked;
        self.marked
            .retain(|key| fleet.machines.iter().any(|machine| machine.key == *key));
        self.fleet = fleet;
        self.arrange();
    }

    /// Bring the rows up to date and keep the selection on what it was on.
    pub(crate) fn arrange(&mut self) {
        let before = self.position();
        self.rows = rows::rows(
            &self.fleet,
            &self.operations,
            self.grouping,
            &self.filter_now(),
        );
        if self.position().is_none() {
            // A created machine takes the place of its operation. Otherwise the one that is now
            // where the selection was, or before it.
            let target = |row: &Row| row.target(&self.fleet);
            let start = before.unwrap_or(0).min(self.rows.len());
            let next = self.rows[start..].iter().find_map(target);
            self.selected = next.or_else(|| self.rows[..start].iter().rev().find_map(target));
            self.reveal.set(true);
        }
        self.selection_changed();
    }

    /// The row of the selection.
    pub(crate) fn position(&self) -> Option<usize> {
        let selected = self.selected.as_ref()?;
        self.rows
            .iter()
            .position(|row| row.target(&self.fleet).as_ref() == Some(selected))
    }

    /// Follow the conversation of what is selected now.
    pub(crate) fn selection_changed(&mut self) {
        let session = self.session();
        if session != self.followed {
            if let Some(before) = self.followed.take() {
                let text = typed(&self.composer);
                if text.trim().is_empty() {
                    self.drafts.remove(&before);
                } else {
                    self.drafts.insert(before, text);
                }
            }
            let begun = session.as_ref().and_then(|key| self.drafts.remove(key));
            self.composer = text_state(&begun.unwrap_or_default());
            if self.focus == Focus::Composer {
                self.focus = Focus::List;
            }
            self.conversation = Live::default();
            if let Some(session) = &session {
                self.conversation
                    .subscribe(self.host.subscribe_conversation(session.clone()));
            }
            self.follow_end();
            self.followed = session;
        }
        let ask = self.ask().cloned();
        self.draft.follow(ask.as_ref());
    }

    /// Show the newest of the conversation and the beginning of everything else.
    fn follow_end(&self) {
        for (tab, scroll) in Tab::ALL.iter().zip(&self.scroll) {
            let mut state = ScrollViewState::default();
            state.set_follow_bottom(*tab == Tab::Conversation);
            scroll.set(state);
        }
        *self.place.borrow_mut() = None;
        self.ask_scroll.set(ScrollViewState::default());
    }

    pub(crate) fn say(&mut self, text: impl Into<String>, error: bool, now: Instant) {
        self.toast = Some(Toast {
            text: text.into(),
            error,
            until: now + TOAST,
        });
    }

    /// Whether something on the screen moves.
    fn moves(&self) -> bool {
        self.operations.iter().any(Operation::runs)
            || matches!(self.live.phase(), crate::live::Phase::Loading)
    }

    /// When the next frame is due without any event.
    pub fn advance(&mut self, now: Instant) -> Option<Instant> {
        let tick = now + if self.moves() { ANIMATION } else { TICK };
        Some(
            self.toast
                .as_ref()
                .map_or(tick, |toast| toast.until.max(now).min(tick)),
        )
    }

    /// Bring the state of the panes and lists in line with that of the panel.
    fn prepare(&self, size: Size) {
        let row = self.position();
        self.table.borrow_mut().set_selected(row);
        self.table
            .borrow_mut()
            .set_focused(self.focus == Focus::List);
        let mut list = self.list.get();
        list.set_selected(row);
        list.set_focused(row);
        self.list.set(list);
        self.tabs.borrow_mut().set_selected(Some(self.tab.index()));
        let arrangement = Arrangement::of(size.width, size.height);
        // Without a machine there is nothing to tell beside the list.
        let single = arrangement == Arrangement::Single
            || (self.fleet.machines.is_empty() && self.operations.is_empty());
        let mut panels = self.panels.borrow_mut();
        let options = PanelLayoutOptions {
            focus_only_below: single.then_some(u16::MAX),
            bare_when_alone: true,
            ..PanelLayoutOptions::default()
        };
        if *panels.options() != options {
            panels.set_options(options);
        }
        let _ = panels.focus(&self.pane());
        let _ = panels.drain_events();
    }

    pub(crate) const fn pane(&self) -> Pane {
        match self.focus {
            Focus::List | Focus::Filter => Pane::List,
            Focus::Detail | Focus::Composer => Pane::Detail,
        }
    }

    /// Draw the panel into the whole area of `cx`. Pointer events must come in its coordinates.
    pub fn paint(&mut self, cx: &mut PaintCx<'_, '_>, now: Instant) {
        let area = cx.area();
        let size = Size::new(area.width, area.height);
        if size.width == 0 || size.height == 0 {
            self.retained = Retained::default();
            return;
        }
        self.follow_theme();
        self.prepare(size);
        let retained = {
            let frame = Frame::new(self, size, now);
            let root = view::tree(self, &frame);
            let layout = root.layout(Constraints::tight(size), &mut LayoutCx::default());
            root.paint(&layout, cx);
            let placed = EventCx::new(&layout);
            let find = |id: &str| placed.find_visible_rect(&LayoutId::new(id.to_owned()));
            let clicks = frame
                .clicks()
                .filter_map(|(id, click)| Some((find(id)?, click.clone())))
                .filter(|(rect, _)| !rect.is_empty())
                .collect();
            Retained {
                size,
                clicks,
                list: [view::TABLE, view::LIST]
                    .iter()
                    .find_map(|id| find(id))
                    .unwrap_or_default(),
                layout: Some(layout),
            }
        };
        self.reveal.set(false);
        self.retained = retained;
    }
}

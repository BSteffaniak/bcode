//! [`MachinesUi`]: the panel as a component that any loop can drive.
mod act;
mod arrange;
mod ask;
mod care;
mod forms;
mod input;
mod start;
use start::Begun;

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

use bcode_machines_ui_models::{
    AgentStatus, Ask, Choices, Credential, Doing, Fleet, Life, MachineKey, MachineStatus, Notes,
    OffUntil, ProviderState, Reach, Relevance, Replaced, SessionKey,
};
use bmux_keyboard::KeyStroke;
use bmux_tui::{
    component::{Constraints, EventCx, LayoutCx, LayoutId, LayoutNode},
    geometry::{Rect, Size},
    paint::PaintCx,
};
use bmux_tui_components::{
    button::ButtonState,
    panel_layout::Arrangement as Placed,
    scroll_view::{ScrollExtent, ScrollViewState},
    selectable_list::SelectableListState,
    tab_bar::TabBarState,
    table::TableState,
    text_input::TextInputState,
};

use crate::{
    answer::Draft,
    form::{text_state, typed},
    host::{HostError, MachinesHost, Outcome},
    keymap::{Action, Keymap},
    live::Live,
    modal::{Modal, PAUSE},
    operation::{Operation, Returned, Sent},
    panels::{Pane, Panels},
    rows::{self, Filter, Grouping, Only, Row, Target},
    section::Section,
    styles::Styles,
    talks::Talks,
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
    /// A panel about a machine or an agent.
    Detail,
    /// The text for the agent.
    Composer,
    /// The filter above the list.
    Filter,
}

/// How a panel is being read.
#[derive(Default)]
pub struct PageState {
    pub scroll: Cell<ScrollViewState>,
    /// Where a conversation is being read.
    pub place: RefCell<Option<view::Place>>,
    /// What was begun to be written there, while the keys are for another panel.
    pub text: RefCell<TextInputState>,
}

impl PageState {
    /// Show the newest of a conversation and the beginning of everything else.
    pub fn begin(&self, pane: &Pane) {
        let mut state = ScrollViewState::default();
        state.set_follow_bottom(pane.is_conversation());
        self.scroll.set(state);
        *self.place.borrow_mut() = None;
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
    pub(crate) const EXIT: Self = Self {
        handled: true,
        redraw: false,
        exit: true,
    };
    pub(crate) const REDRAW: Self = Self {
        handled: true,
        redraw: true,
        exit: false,
    };
}

/// How a message at the bottom is meant.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Tone {
    /// Something was done.
    Done,
    /// Something to know.
    Note,
    /// It was not done, as it cannot be done now.
    Refused,
    /// Something failed.
    Failed,
}

/// A message at the bottom.
#[derive(Clone, Debug)]
pub struct Toast {
    pub text: String,
    pub tone: Tone,
    until: Instant,
}

/// Something that a task of the host brought.
pub enum Completion {
    Step(u64, String),
    Done(u64, Result<Outcome, HostError>),
    Returned(Result<Option<String>, HostError>),
    /// For the question of this number.
    Losses(u64, MachineKey, Result<Replaced, HostError>),
    Notes(MachineKey, Result<Notes, HostError>),
    Credentials(Result<Vec<Credential>, HostError>),
}

/// One question of a request, by the identifier of the request and its place there.
pub type Asked = (String, usize);

/// What was shown of the selection before something new was taken in.
#[derive(Clone)]
struct Before {
    selected: Option<Target>,
    followed: Option<SessionKey>,
    name: String,
    agent: Option<String>,
}

/// What the last frame placed where.
#[derive(Default)]
struct Retained {
    size: Size,
    layout: Option<LayoutNode>,
    clicks: Vec<(Rect, Click)>,
    list: Rect,
    /// Where the conversations are that somebody else draws.
    transcripts: BTreeMap<Pane, Rect>,
}

/// Which of these conversations the pointer is about.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
enum Pointer {
    #[default]
    Away,
    Over(Pane),
    /// Pressed there and not released yet, wherever it is now.
    Held(Pane),
}

/// The control panel.
///
/// It never owns the terminal. A loop drives it with [`Self::poll`], [`Self::handle_event`],
/// [`Self::paint`] and [`Self::advance`].
///
/// What the host brings is taken in when the next frame is drawn, and never between that and a key
/// or a press. So each of them acts on what was on the screen when it happened.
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
    pub(crate) talks: Talks,
    pointer: Pointer,
    /// Where the panel begins on the terminal.
    origin: (i32, i64),
    /// The agent that the keys are for.
    followed: Option<SessionKey>,
    /// The agent that is shown for the selection.
    shown: Option<SessionKey>,
    /// What can be chosen now, or why that is not known. Without it, it is still being read.
    pub(crate) choices: Option<Result<Choices, String>>,
    /// Brings it, again when something changed.
    choices_feed: Live<Choices>,

    pub(crate) grouping: Grouping,
    pub(crate) filter: RefCell<TextInputState>,
    pub(crate) only: Option<Only>,
    pub(crate) rows: Vec<Row>,
    pub(crate) selected: Option<Target>,
    /// Where its row was last.
    row: usize,
    /// The agent that is shown for a selected machine. It stays the same while others there get
    /// more urgent.
    lead: Option<(MachineKey, String)>,
    /// Agents that got a task while the user was elsewhere. Each is shown when its machine is
    /// selected next.
    tasked: BTreeMap<MachineKey, String>,
    /// Since when something else is selected or aimed at than the user chose, as that is gone.
    moved: Option<Instant>,
    /// Where the search for those that need somebody began, and where it is now.
    pub(crate) search: Option<(Target, Target)>,
    pub(crate) marked: BTreeSet<MachineKey>,

    pub(crate) section: Section,
    pub(crate) focus: Focus,
    /// The panel about a machine or an agent that is used, or was last.
    pub(crate) page: Pane,
    /// The same without the panels of one agent. From the list the keys go there, as whatever comes
    /// from the list is about what is selected.
    selection_page: Pane,
    pub(crate) draft: Draft,
    pub(crate) composer: RefCell<TextInputState>,
    /// The question that the text answers. Otherwise it is a message.
    writes: Option<Asked>,
    /// When it was told that the text would now go elsewhere.
    told: Option<Instant>,
    /// The question that can be read, since when.
    asked: Option<(Asked, Instant)>,
    /// The request that is shown at its whole length.
    whole: Option<String>,
    /// Texts that were begun for other agents.
    drafts: BTreeMap<SessionKey, String>,
    /// Messages that did not arrive.
    returned: BTreeMap<SessionKey, Returned>,
    pub(crate) operations: Vec<Operation>,
    /// Messages that no conversation has yet, the first one first.
    pub(crate) sent: Vec<Sent>,
    /// Work that was described and not started, for when the form is opened again. The last one
    /// comes first.
    begun: Vec<Begun>,
    /// What the open form began with, and then what waits for the answer to a question.
    work: Option<Begun>,
    /// The session that is shown since the last frame because it got a task.
    led: Option<String>,
    next_operation: u64,
    /// How many questions there were.
    questions: u64,
    /// What was selected at the last frame, with its name.
    before: Option<Before>,
    pub(crate) modal: Option<Modal>,
    /// Since when the dialog can be seen.
    opened: Option<Instant>,
    /// Whether the key that opened the form is also the one that sends it.
    by_enter: bool,
    /// An action is only for the selected machine, whatever is marked.
    alone: bool,
    pub(crate) toast: Option<Toast>,

    // State of components.
    pub(crate) table: RefCell<TableState>,
    pub(crate) list: Cell<SelectableListState>,
    pub(crate) reveal: Cell<bool>,
    pub(crate) tabs: RefCell<TabBarState>,
    /// The first panel that has a tab, where not all of them have room.
    pub(crate) first_tab: usize,
    /// How each panel about a machine or an agent is being read.
    pub(crate) pages: BTreeMap<Pane, PageState>,
    pub(crate) ask_scroll: Cell<ScrollViewState>,
    /// How long the request is, and how much of it was shown.
    pub(crate) ask_extent: Cell<ScrollExtent>,
    pub(crate) panels: Panels,
    /// Conversations with a panel of their own since an earlier start, until their agent is seen.
    remembered: BTreeSet<SessionKey>,
    /// Where the last frame has each panel.
    pub(crate) placed: Option<Placed<Pane>>,
    /// The part of the screen that the panels had there.
    body: Rect,
    pub(crate) buttons: Vec<Cell<ButtonState>>,

    completions: (mpsc::Sender<Completion>, mpsc::Receiver<Completion>),
    /// What tasks brought since the last frame.
    arrived: Vec<Completion>,
    retained: Retained,
    /// The user changed something since the last frame, so that it may be elsewhere now.
    unpainted: bool,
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
        let mut ui = Self {
            styles: Styles::new(&host.theme()),
            theme_generation: host.theme_generation(),
            keymap,
            keys,
            live,
            fleet: Fleet::default(),
            answered: BTreeSet::new(),
            talks: Talks::default(),
            pointer: Pointer::Away,
            origin: (0, 0),
            followed: None,
            shown: None,
            choices: None,
            choices_feed: Live::default(),
            grouping: Grouping::default(),
            filter: text_state(""),
            only: None,
            rows: Vec::new(),
            selected: None,
            row: 0,
            lead: None,
            tasked: BTreeMap::new(),
            moved: None,
            search: None,
            marked: BTreeSet::new(),
            section: Section::default(),
            focus: Focus::List,
            page: Pane::Conversation,
            selection_page: Pane::Conversation,
            draft: Draft::default(),
            composer: text_state(""),
            writes: None,
            told: None,
            asked: None,
            whole: None,
            drafts: BTreeMap::new(),
            returned: BTreeMap::new(),
            operations: Vec::new(),
            sent: Vec::new(),
            begun: Vec::new(),
            work: None,
            led: None,
            next_operation: 0,
            questions: 0,
            before: None,
            modal: None,
            opened: None,
            by_enter: false,
            alone: false,
            toast: problem.map(|problem| Toast {
                text: format!("The keys of the configuration are not used: {problem}"),
                tone: Tone::Failed,
                until: now + TOAST,
            }),
            table: RefCell::new(TableState::new(None)),
            list: Cell::new(SelectableListState::new(None)),
            reveal: Cell::new(false),
            tabs: RefCell::new(TabBarState::new(Some(0))),
            first_tab: 0,
            pages: BTreeMap::new(),
            ask_scroll: Cell::default(),
            ask_extent: Cell::default(),
            panels: Panels::new(host.layout_file()),
            placed: None,
            body: Rect::default(),
            remembered: BTreeSet::new(),
            buttons: (0..BUTTONS).map(|_| Cell::default()).collect(),
            completions: mpsc::channel(),
            arrived: Vec::new(),
            retained: Retained::default(),
            unpainted: false,
            pending: Vec::new(),
            born: now,
            host,
        };
        ui.mend_page();
        ui.leave_minimized();
        ui.remembered = ui.panels.own().into_iter().collect();
        ui.keep_pages();
        ui.begin_pages();
        ui.look_up_choices();
        ui
    }

    /// What has the keyboard.
    #[must_use]
    pub const fn focus(&self) -> Focus {
        self.focus
    }

    /// What the keys are for: the agent of the panel that is used, or else what is selected.
    pub(crate) fn subject(&self) -> Option<Target> {
        match (self.focus, &self.page) {
            (Focus::Detail | Focus::Composer, Pane::Own(session)) => Some(Target::Agent(
                session.machine.clone(),
                session.session.clone(),
            )),
            _ => self.selected.clone(),
        }
    }

    /// Whether the keys are for the agent of a panel of its own.
    pub(crate) const fn uses_own(&self) -> bool {
        matches!(self.focus, Focus::Detail | Focus::Composer) && matches!(self.page, Pane::Own(_))
    }

    /// The machine that the keys are for: the selected one, or that of the conversation that is used.
    #[must_use]
    pub fn selected_machine(&self) -> Option<&MachineStatus> {
        rows::machine_of(&self.fleet, &self.subject()?)
    }

    /// The agent that the keys are for. Of a selected machine that is the one that mattered most
    /// when it was selected.
    #[must_use]
    pub fn selected_agent(&self) -> Option<&AgentStatus> {
        self.agent_of(&self.subject()?)
    }

    fn agent_of(&self, target: &Target) -> Option<&AgentStatus> {
        let machine = rows::machine_of(&self.fleet, target)?;
        match (target, &self.lead) {
            (Target::Agent(_, session), _) => machine.agent(session),
            (_, Some((key, session))) if *key == machine.key => machine.agent(session),
            _ => machine.leading_agent(),
        }
    }

    /// The machine and the agent that a panel is about.
    pub(crate) fn about(&self, pane: &Pane) -> (Option<&MachineStatus>, Option<&AgentStatus>) {
        let own = match pane {
            Pane::Own(session) => Some(Target::Agent(
                session.machine.clone(),
                session.session.clone(),
            )),
            _ => None,
        };
        own.as_ref()
            .or(self.selected.as_ref())
            .map_or((None, None), |target| {
                (rows::machine_of(&self.fleet, target), self.agent_of(target))
            })
    }

    /// The session whose conversation a panel shows.
    pub(crate) fn session_of(&self, pane: &Pane) -> Option<SessionKey> {
        if let Pane::Own(session) = pane {
            return Some(session.clone());
        }
        let (machine, agent) = self.about(pane);
        Some(SessionKey {
            machine: machine?.key.clone(),
            session: agent?.id.clone(),
        })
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

    /// Whether something can be done on it. Unlike looking at it, that wakes one that sleeps or that
    /// is off until it is used.
    pub(crate) fn can_use(machine: &MachineStatus) -> bool {
        machine.life == Life::Asleep
            || machine.off_until == Some(OffUntil::Used)
            || Self::can_reach(machine)
    }

    /// Whether agents on it can be told to go on after a usage limit. One that is off for the limit
    /// is started for that.
    pub(crate) fn can_go_on(machine: &MachineStatus) -> bool {
        machine.off_until == Some(OffUntil::LimitReset) || Self::can_use(machine)
    }

    pub(crate) fn session(&self) -> Option<SessionKey> {
        Some(SessionKey {
            machine: self.selected_machine()?.key.clone(),
            session: self.selected_agent()?.id.clone(),
        })
    }

    /// What the selected agent waits for first, while it can be answered, and else what is asked about
    /// its machine, which needs nobody there.
    pub(crate) fn ask(&self) -> Option<&Ask> {
        let machine = self.selected_machine()?;
        let agent = self.selected_agent().filter(|_| Self::can_reach(machine));
        agent
            .and_then(|agent| agent.asks.first())
            .or_else(|| machine.asks.first())
    }

    /// Who asks that. A question about a machine has no session.
    pub(crate) fn asker(&self) -> Option<SessionKey> {
        let machine = self.selected_machine()?;
        let ask = self.ask()?;
        if machine.asks.iter().any(|its| its.id == ask.id) {
            return Some(SessionKey {
                machine: machine.key.clone(),
                session: String::new(),
            });
        }
        self.session()
    }

    /// How many questions there are for what is selected.
    pub(crate) fn asks(&self) -> usize {
        let machine = self.selected_machine();
        let agent = self.selected_agent();
        machine.map_or(0, |one| one.asks.len()) + agent.map_or(0, |one| one.asks.len())
    }

    /// The question that is asked now, whether or not it can be read already.
    fn asking(&self) -> Option<Asked> {
        self.ask()
            .map(|ask| (ask.id.clone(), self.draft.position()))
    }

    /// Whether the question can be read, and long enough for an answer to be meant for it.
    pub(crate) fn is_read(&self, now: Instant) -> bool {
        self.asked.as_ref().is_some_and(|(asked, since)| {
            Some(asked) == self.asking().as_ref() && now.saturating_duration_since(*since) >= PAUSE
        })
    }

    /// Whether the request has the place of everything below it.
    pub(crate) fn shows_whole(&self) -> bool {
        self.whole.is_some() && self.whole.as_ref() == self.ask().map(|ask| &ask.id)
    }

    /// Whether something is selected or aimed at that the user did not choose, and cannot have seen
    /// yet.
    fn was_moved(&self, now: Instant) -> bool {
        self.moved
            .is_some_and(|since| now.saturating_duration_since(since) < PAUSE)
    }

    /// Whether the open dialog could be seen before now.
    fn is_seen(&self, now: Instant) -> bool {
        self.opened
            .is_some_and(|since| now.saturating_duration_since(since) >= PAUSE)
    }

    pub(crate) fn show(&mut self, modal: Modal) {
        self.opened = None;
        self.by_enter = false;
        self.modal = Some(modal);
    }

    /// Whether the last frame only told that it needs more room.
    const fn too_small(&self) -> bool {
        view::is_too_small(self.retained.size)
    }

    /// Whether the selection stays also when its row is gone. A dialog and a text are for that one.
    fn holds(&self) -> bool {
        self.modal.is_some() || self.focus == Focus::Composer
    }

    /// The machines that an action is for: the marked ones, or else the selected one.
    pub(crate) fn aimed(&self) -> Vec<&MachineStatus> {
        if self.marked.is_empty() || self.alone {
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

    /// Collect what the host brought. Returns whether to draw a frame, which takes it in.
    pub fn poll(&mut self, now: Instant) -> bool {
        let machines = self.live.poll();
        let conversation = self.talks.poll(now);
        let choices = self.choices_feed.poll();
        self.arrived.extend(self.completions.1.try_iter());
        machines
            || conversation
            || choices
            || !self.arrived.is_empty()
            || self.toast.as_ref().is_some_and(|toast| toast.until <= now)
            || self.host.theme_generation() != self.theme_generation
    }

    /// Bring everything that a frame shows up to date with what the host brought.
    fn take_in(&mut self, now: Instant) {
        self.poll(now);
        let before = self.shown_before();
        // Both in one go: an open form shows machines and choices.
        let choices = self.take_choices();
        let machines = self.live.take();
        if machines {
            self.take_fleet(now);
        }
        if choices || machines {
            self.renew_work();
        }
        if let Some(notice) = self.talks.take() {
            self.say(notice, Tone::Note, now);
        }
        for completion in std::mem::take(&mut self.arrived) {
            self.complete(completion, now);
        }
        self.finish_listed(now);
        if self.toast.as_ref().is_some_and(|toast| toast.until <= now) {
            self.toast = None;
        }
        if !self.holds() {
            if self.position().is_none() {
                self.arrange();
            } else {
                self.selection_changed();
            }
            if self.led.take().is_some() {
                // The next keys may be meant for the agent that was shown before.
                self.moved = Some(now);
            } else {
                self.tell_moved(&before, now);
            }
        }
    }

    /// Take in what can be chosen now. Returns whether anything came.
    fn take_choices(&mut self) -> bool {
        let fresh = self.choices_feed.take();
        if fresh {
            self.choices = self.choices_feed.snapshot().cloned().map(Ok);
        } else if let crate::live::Phase::Failed(why) = self.choices_feed.phase()
            && !matches!(&self.choices, Some(Err(before)) if before == why)
        {
            self.choices = Some(Err(why.to_owned()));
            return true;
        }
        fresh
    }

    /// What is selected now. One that went away while a dialog or a text kept the selection is still
    /// called as it was.
    fn shown_before(&mut self) -> Before {
        let mut before = Before {
            selected: self.selected.clone(),
            followed: self.followed.clone(),
            name: self.selected_name(),
            agent: self.selected_agent().map(|agent| agent.title.clone()),
        };
        if let Some(last) = (self.before.take()).filter(|last| last.selected == before.selected) {
            if before.name.is_empty() {
                before.name = last.name;
            }
            if before.agent.is_none() && last.followed == before.followed {
                before.agent = last.agent;
            }
        }
        self.before = Some(before.clone());
        before
    }

    /// What is selected, in a word.
    fn selected_name(&self) -> String {
        if let Some(Target::New(id)) = &self.selected {
            let operation = self.operations.iter().find(|one| one.id == *id);
            return operation.map_or_else(String::new, |one| one.name.clone());
        }
        self.selected_machine()
            .map_or_else(String::new, |machine| machine.name.clone())
    }

    /// Tell when something else is selected than before, and let the next keys not act on it. They
    /// may be meant for what was there.
    fn tell_moved(&mut self, before: &Before, now: Instant) {
        let same = self.selected == before.selected
            || matches!(
                (&before.selected, &self.selected),
                (Some(Target::Agent(was, _)), Some(Target::Machine(is))) if was == is
            );
        if same && (before.followed.is_none() || self.followed == before.followed) {
            return;
        }
        self.moved = Some(now);
        // Why something failed matters more.
        if (self.toast.as_ref()).is_some_and(|toast| toast.tone == Tone::Failed) {
            return;
        }
        let (was, gone, is) = match &before.selected {
            None | Some(Target::New(_)) => return,
            Some(_) if same => (
                before.agent.clone().unwrap_or_default(),
                true,
                self.selected_agent().map(|agent| agent.title.clone()),
            ),
            Some(Target::Machine(key) | Target::Agent(key, _)) => (
                before.name.clone(),
                self.fleet.machine(key).is_none(),
                self.selected.is_some().then(|| self.selected_name()),
            ),
        };
        let what = if gone {
            "is gone"
        } else {
            "does not fit the filter any more"
        };
        let is = is.map_or_else(String::new, |is| format!(". Now at {is}"));
        self.say(format!("{was} {what}{is}"), Tone::Note, now);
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
    fn take_fleet(&mut self, now: Instant) {
        let Some(snapshot) = self.live.snapshot() else {
            return;
        };
        let fleet = snapshot.clone();
        // What can be chosen depends on which providers are ready.
        let ready = |fleet: &Fleet| -> Vec<_> {
            let ready = fleet.providers.iter();
            ready
                .map(|one| (one.id.clone(), one.state == ProviderState::Ready))
                .collect()
        };
        if ready(&fleet) != ready(&self.fleet) {
            self.look_up_choices();
        }
        let asked: BTreeSet<_> = fleet
            .machines
            .iter()
            .flat_map(|machine| {
                let agents = machine.agents.iter().flat_map(|agent| &agent.asks);
                machine.asks.iter().chain(agents)
            })
            .map(|ask| ask.id.clone())
            .collect();
        self.answered.retain(|ask| asked.contains(ask));
        let gone: Vec<_> = (self.marked.iter())
            .filter(|key| fleet.machine(key).is_none())
            .cloned()
            .collect();
        if !gone.is_empty() {
            // Without them the rest would be meant, or the selected one.
            let names: Vec<_> = gone.iter().map(|key| self.name_at(key)).collect();
            let text = format!("Marked, and gone now: {}", names.join(", "));
            self.marked.retain(|key| !gone.contains(key));
            self.moved = Some(now);
            self.say(text, Tone::Note, now);
        }
        self.fleet = fleet;
        self.leave_out_answered();
        self.drop_gone_panels();
        self.arrange();
    }

    fn name_at(&self, key: &MachineKey) -> String {
        let machine = self.fleet.machine(key);
        machine.map_or_else(|| key.id.clone(), |machine| machine.name.clone())
    }

    /// Do not ask again what was answered here.
    fn leave_out_answered(&mut self) {
        for machine in &mut self.fleet.machines {
            (machine.asks).retain(|ask| !self.answered.contains(&ask.id));
        }
        let agents = (self.fleet.machines.iter_mut()).flat_map(|machine| &mut machine.agents);
        for agent in agents {
            let before = agent.asks.len();
            agent.asks.retain(|ask| !self.answered.contains(&ask.id));
            if agent.asks.is_empty() && before > 0 && agent.doing == Doing::NeedsAnswer {
                agent.doing = Doing::Working;
                agent.relevance = Relevance::Works;
                agent.activity = Some("goes on with the answer".to_owned());
            }
        }
    }

    /// Bring the rows up to date and keep the selection on what it was on.
    pub(crate) fn arrange(&mut self) {
        self.rows = rows::rows(
            &self.fleet,
            &self.operations,
            self.grouping,
            &self.filter_now(),
            self.selected.as_ref(),
        );
        if self.position().is_none() && !self.holds() {
            self.selected = self.successor();
            self.reveal.set(true);
        }
        self.row = self.position().unwrap_or(self.row);
        self.selection_changed();
    }

    /// What is selected in place of something without a row.
    fn successor(&mut self) -> Option<Target> {
        let targets: Vec<_> = self
            .rows
            .iter()
            .map(|row| row.target(&self.fleet))
            .collect();
        let shown = |target: Target| targets.contains(&Some(target.clone())).then_some(target);
        let same =
            match &self.selected {
                // Its machine has one row for all of its agents now.
                Some(Target::Agent(key, session)) => {
                    self.lead = Some((key.clone(), session.clone()));
                    shown(Target::Machine(key.clone()))
                }
                // The machine that was made takes the place of its operation.
                Some(Target::New(id)) => (self.operations.iter())
                    .find(|one| one.id == *id)
                    .and_then(|one| {
                        let made = self.fleet.machines.iter().find(|made| one.is_about(made));
                        shown(Target::Machine(made?.key.clone()))
                    }),
                _ => None,
            };
        // Otherwise the one that is now where the selection was, or before it.
        let start = self.row.min(targets.len());
        let after = targets[start..].iter().flatten().next();
        let before = || targets[..start].iter().flatten().next_back();
        same.or_else(|| after.or_else(before).cloned())
    }

    /// The row of the selection.
    pub(crate) fn position(&self) -> Option<usize> {
        let selected = self.selected.as_ref()?;
        self.rows
            .iter()
            .position(|row| row.target(&self.fleet).as_ref() == Some(selected))
    }

    /// Take the text, the request and the pages of what is selected or used now.
    pub(crate) fn selection_changed(&mut self) {
        self.follow_lead();
        let shown = self.session_of(&Pane::Conversation);
        if shown != self.shown && !(shown.is_none() && self.holds()) {
            self.shown = shown;
            self.begin_pages();
        }
        let session = self.session();
        // A text for an agent that is gone stays where it is written, until the user leaves it.
        if session != self.followed && !(session.is_none() && self.holds()) {
            if let Some(before) = self.followed.take() {
                let text = typed(&self.composer);
                if text.trim().is_empty() {
                    self.drafts.remove(&before);
                } else {
                    self.drafts.insert(before, text);
                }
            }
            let begun = session.as_ref().and_then(|key| self.drafts.get(key));
            self.composer = text_state(begun.map_or("", |text| text));
            self.ask_scroll.set(ScrollViewState::default());
            self.followed = session;
            self.lay_out_texts();
        }
        let ask = self.ask().cloned();
        self.draft.follow(ask.as_ref());
    }

    /// Show in every conversation what was begun to be written there.
    fn lay_out_texts(&self) {
        for (pane, page) in &self.pages {
            if pane.is_conversation() {
                let session = self.session_of(pane);
                let begun = session.and_then(|session| self.drafts.get(&session));
                let text = text_state(begun.map_or("", |text| text));
                page.text.swap(&text);
            }
        }
    }

    /// Choose the agent to show for a selected machine, unless that was done already.
    fn follow_lead(&mut self) {
        let Some(Target::Machine(key)) = &self.selected else {
            self.lead = None;
            return;
        };
        let machine = self.fleet.machine(key);
        let known = (self.lead.as_ref()).filter(|(of, _)| of == key);
        if let Some((_, session)) = known
            && (self.holds() || machine.is_some_and(|one| one.agent(session).is_some()))
        {
            return;
        }
        let tasked = self.tasked.remove(key);
        let tasked = tasked.and_then(|session| machine?.agent(&session));
        let shown = tasked.or_else(|| machine.and_then(MachineStatus::leading_agent));
        self.lead = shown.map(|agent| (key.clone(), agent.id.clone()));
    }

    /// Read everything about the selection from its beginning, and its conversation from the end.
    fn begin_pages(&self) {
        for (pane, page) in &self.pages {
            if !matches!(pane, Pane::Own(_)) {
                page.begin(pane);
            }
        }
    }

    /// Have a page for every panel, and none for those that are gone.
    pub(super) fn keep_pages(&mut self) {
        let panes = self.panels.layout.borrow().keys();
        self.pages.retain(|pane, _| panes.contains(pane));
        for pane in panes {
            if pane != Pane::Machines && !self.pages.contains_key(&pane) {
                let page = PageState::default();
                page.begin(&pane);
                self.pages.insert(pane, page);
            }
        }
        self.lay_out_texts();
    }

    pub(crate) fn say(&mut self, text: impl Into<String>, tone: Tone, now: Instant) {
        self.toast = Some(Toast {
            text: text.into(),
            tone,
            until: now + TOAST,
        });
    }

    /// Whether something on the screen moves.
    fn moves(&self) -> bool {
        self.operations.iter().any(Operation::runs)
            || matches!(self.live.phase(), crate::live::Phase::Loading)
            || self.talks.is_reading()
    }

    /// When the next frame is due without any event.
    pub fn advance(&mut self, now: Instant) -> Option<Instant> {
        let tick = now + if self.moves() { ANIMATION } else { TICK };
        // Then its buttons can be used.
        let read = (self.asked.as_ref())
            .map(|(_, since)| *since + PAUSE)
            .filter(|at| *at > now);
        let ends = self.toast.as_ref().map(|toast| toast.until.max(now));
        let transcript = self.talks.next_deadline().map(|at| at.max(now));
        let due = [read, ends, transcript].into_iter().flatten();
        due.chain([tick]).min()
    }

    /// Bring the state of the panels and lists in line with that of the whole, and follow the
    /// conversations that this frame shows.
    fn prepare(&mut self, size: Size, now: Instant) {
        let row = self.position();
        self.table.borrow_mut().set_selected(row);
        self.table
            .borrow_mut()
            .set_focused(self.focus == Focus::List);
        let mut list = self.list.get();
        list.set_selected(row);
        list.set_focused(row);
        self.list.set(list);
        self.show_chosen();
        let pane = self.pane();
        self.panels.fit(self.is_single(size), &self.page);
        self.panels.show(&pane);
        self.follow_panels(now);
        let body = view::body_area(self, size);
        let placed = self.panels.layout.borrow_mut().arrange_in(body).clone();
        let tabs = self.panels.open();
        let tab = tabs.iter().position(|pane| *pane == self.page);
        self.first_tab = view::first_tab(self, tab.unwrap_or_default(), size.width);
        self.body = body;
        let tab = tab.map(|tab| tab - self.first_tab);
        self.tabs.borrow_mut().set_selected(tab);
        let visible = placed
            .panels
            .iter()
            .filter(|one| one.key.is_conversation() && !one.shape.minimized())
            .filter(|_| !view::is_too_small(size))
            .filter_map(|one| Some((one.key.clone(), self.session_of(&one.key)?)))
            .collect();
        let own = self.panels.own().into_iter();
        let shown = self.shown.iter().cloned();
        let belongs = (shown.map(|session| (Pane::Conversation, session)))
            .chain(own.map(|session| (Pane::Own(session.clone()), session)))
            .collect();
        self.talks.follow(&visible, &belongs, &*self.host);
        self.talks.poll(now);
        if let Some(notice) = self.talks.take() {
            self.say(notice, Tone::Note, now);
        }
        self.leave_out_said(now);
        self.offer_returned();
        self.placed = Some(placed);
    }

    /// Whether only one panel has room.
    pub(crate) fn is_single(&self, size: Size) -> bool {
        // Without a machine there is nothing to tell beside the list.
        Arrangement::of(size.width, size.height) == Arrangement::Single
            || (self.fleet.machines.is_empty()
                && self.operations.is_empty()
                && self.panels.own().is_empty())
    }

    /// The same at the last frame.
    pub(crate) fn was_single(&self) -> bool {
        self.placed.as_ref().is_some_and(|placed| placed.focus_only)
    }

    /// The panel that has the keyboard.
    pub(crate) fn pane(&self) -> Pane {
        match self.focus {
            Focus::List | Focus::Filter => Pane::Machines,
            Focus::Detail | Focus::Composer => self.page.clone(),
        }
    }

    /// The panel that shows how the selection is and what it asks: its conversation where that is
    /// in front, and otherwise the first other one about it.
    pub(crate) fn bearer(&self) -> Option<&Pane> {
        let placed = self.placed.as_ref()?;
        let about = |pane: &Pane| !matches!(pane, Pane::Machines | Pane::Own(_));
        let shown = placed.panels.iter().filter(|one| !one.shape.minimized());
        let mut shown = shown.map(|one| &one.key).filter(|pane| about(pane));
        let first = shown.next()?;
        let mut others = std::iter::once(first).chain(shown);
        others
            .find(|pane| **pane == Pane::Conversation)
            .or(Some(first))
    }

    /// Draw the panel into the whole area of `cx`. Pointer events must come in its coordinates.
    pub fn paint(&mut self, cx: &mut PaintCx<'_, '_>, now: Instant) {
        self.take_in(now);
        let area = cx.area();
        let size = Size::new(area.width, area.height);
        if size.width == 0 || size.height == 0 {
            self.retained = Retained::default();
            self.asked = None;
            return;
        }
        self.follow_theme();
        self.prepare(size, now);
        self.ask_extent.set(ScrollExtent::default());
        let clip = cx.clip();
        self.origin = (i32::from(clip.x) - area.x, i64::from(clip.y) - area.y);
        let (retained, dialog, asked) = {
            let frame = Frame::new(self, size, now);
            let root = view::tree(self, &frame);
            let layout = root.layout(Constraints::tight(size), &mut LayoutCx::default());
            root.paint(&layout, cx);
            let placed = EventCx::new(&layout);
            let find = |id: &str| placed.find_visible_rect(&LayoutId::new(id.to_owned()));
            let is_shown = |id: &str| find(id).is_some_and(|rect| !rect.is_empty());
            let clicks = frame
                .clicks()
                .filter_map(|(id, click)| Some((find(id)?, click.clone())))
                .filter(|(rect, _)| !rect.is_empty())
                .collect();
            let list = [view::TABLE, view::LIST].iter().find_map(|id| find(id));
            let (dialog, asked) = (is_shown(view::DIALOG), is_shown(view::ASK));
            let panes = self.pages.keys().filter(|pane| pane.is_conversation());
            let transcripts = panes
                .filter_map(|pane| Some((pane.clone(), find(&view::transcript_id(pane))?)))
                .filter(|(_, area)| !area.is_empty())
                .collect();
            let retained = Retained {
                size,
                clicks,
                list: list.unwrap_or_default(),
                transcripts,
                layout: Some(layout),
            };
            (retained, dialog, asked)
        };
        self.reveal.set(false);
        if let Some(Modal::Palette(palette)) = &self.modal {
            palette.reveal.set(false);
        }
        self.retained = retained;
        self.unpainted = false;
        if dialog {
            self.opened = self.opened.or(Some(now));
        }
        // Behind a dialog it can still be read.
        let asking = self.asking().filter(|_| asked);
        if self.asked.as_ref().map(|(asked, _)| asked) != asking.as_ref() {
            self.asked = asking.map(|asking| (asking, now));
        }
    }
}

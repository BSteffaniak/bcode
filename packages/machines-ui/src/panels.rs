//! The panels of the screen: which there are, where they begin, and how they are remembered.
//!
//! BMUX's [`PanelLayout`] owns where they are, how large, and which are closed, minimized or
//! maximized. This gives it its panels, the rules for small terminals, and a file.
use std::{collections::BTreeSet, path::PathBuf};

use bcode_config_layers::state_file::StateFile;
use bcode_machines_ui_models::SessionKey;
use bmux_tui::geometry::Rect;
use bmux_tui_components::{
    panel_group::PanelGroupAxis,
    panel_layout::{
        CloseBehavior, Direction, PanelCommand, PanelLayout, PanelLayoutOptions, PanelRefusal,
        PanelSave, PanelSpec, Relocation, Size, Target, panel, row, stack,
    },
};
use serde::{Deserialize, Serialize};

use crate::{keymap::Action, view::Arrangement};

/// Version of the file.
const VERSION: u32 = 1;
/// So many conversations can have a panel of their own. With the one of the selected agent, no more
/// than one more is ever followed.
pub const OWN_CONVERSATIONS: usize = 4;
/// Fewest columns and rows of a panel about a machine.
const LEAST: (u16, u16) = (34, 8);
/// Columns that two conversations beside each other need.
const TWO_BESIDE: u16 = 80;
/// Rows that two conversations one above the other need.
const TWO_BELOW: u16 = 24;
/// A screen on which every panel has room, for before anything was drawn.
pub const FULL: Rect = Rect::new(0, 0, 400, 200);
/// Columns and rows that one step of a key moves a side.
const STEP: (u16, u16) = (2, 1);

/// A panel.
#[derive(Clone, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Pane {
    /// The machines with their agents.
    #[default]
    Machines,
    /// What the selected agent and the user said.
    Conversation,
    /// Checkouts and pull requests, with what is only there.
    Work,
    /// Processor, memory and disk over time.
    Load,
    /// What the selected machine is.
    Machine,
    /// What is left at its provider, and how long that lasts.
    Costs,
    /// The conversation of one agent, whatever is selected.
    Own(SessionKey),
}

impl Pane {
    /// Those that are always there, in order.
    pub const ALL: [Self; 6] = [
        Self::Machines,
        Self::Conversation,
        Self::Work,
        Self::Load,
        Self::Machine,
        Self::Costs,
    ];

    /// Its name.
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Machines => "Machines",
            Self::Conversation | Self::Own(_) => "Conversation",
            Self::Work => "Work",
            Self::Load => "Load",
            Self::Machine => "Machine",
            Self::Costs => "Costs",
        }
    }

    /// Whether what somebody said is shown there.
    #[must_use]
    pub const fn is_conversation(&self) -> bool {
        matches!(self, Self::Conversation | Self::Own(_))
    }

    /// The panel that this action goes to.
    #[must_use]
    pub const fn shown_by(action: Action) -> Option<Self> {
        Some(match action {
            Action::ShowMachines => Self::Machines,
            Action::ShowConversation => Self::Conversation,
            Action::ShowWork => Self::Work,
            Action::ShowLoad => Self::Load,
            Action::ShowMachine => Self::Machine,
            Action::ShowCosts => Self::Costs,
            _ => return None,
        })
    }

    /// The action that goes to it.
    #[must_use]
    pub fn action(&self) -> Option<Action> {
        let mut actions = Action::ALL.iter().copied();
        actions.find(|action| Self::shown_by(*action).as_ref() == Some(self))
    }
}

/// Where to an action moves a panel.
pub const fn moves(action: Action) -> Option<Direction> {
    Some(match action {
        Action::MoveLeft => Direction::Left,
        Action::MoveDown => Direction::Down,
        Action::MoveUp => Direction::Up,
        Action::MoveRight => Direction::Right,
        _ => return None,
    })
}

/// What BMUX does for an action.
pub const fn command(action: Action) -> Option<PanelCommand> {
    const ACROSS: Option<PanelGroupAxis> = Some(PanelGroupAxis::Horizontal);
    const DOWN: Option<PanelGroupAxis> = Some(PanelGroupAxis::Vertical);
    Some(match action {
        Action::FocusLeft => PanelCommand::Focus(Direction::Left),
        Action::FocusDown => PanelCommand::Focus(Direction::Down),
        Action::FocusUp => PanelCommand::Focus(Direction::Up),
        Action::FocusRight => PanelCommand::Focus(Direction::Right),
        Action::Wider => PanelCommand::Grow(ACROSS, STEP.0),
        Action::Narrower => PanelCommand::Shrink(ACROSS, STEP.0),
        Action::Taller => PanelCommand::Grow(DOWN, STEP.1),
        Action::Shorter => PanelCommand::Shrink(DOWN, STEP.1),
        Action::UsualSize => PanelCommand::ResetSize,
        Action::Maximize => PanelCommand::ToggleMaximize,
        Action::Minimize => PanelCommand::ToggleMinimize,
        Action::Close => PanelCommand::Close,
        Action::NextStacked => PanelCommand::NextTab,
        Action::PreviousStacked => PanelCommand::PreviousTab,
        _ => return None,
    })
}

/// A panel in the file. These names stay.
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "kebab-case")]
enum SavedPane {
    Machines,
    Conversation,
    Work,
    Load,
    Machine,
    Costs,
    Session(SessionKey),
}

impl From<Pane> for SavedPane {
    fn from(pane: Pane) -> Self {
        match pane {
            Pane::Machines => Self::Machines,
            Pane::Conversation => Self::Conversation,
            Pane::Work => Self::Work,
            Pane::Load => Self::Load,
            Pane::Machine => Self::Machine,
            Pane::Costs => Self::Costs,
            Pane::Own(session) => Self::Session(session),
        }
    }
}

impl From<SavedPane> for Pane {
    fn from(pane: SavedPane) -> Self {
        match pane {
            SavedPane::Machines => Self::Machines,
            SavedPane::Conversation => Self::Conversation,
            SavedPane::Work => Self::Work,
            SavedPane::Load => Self::Load,
            SavedPane::Machine => Self::Machine,
            SavedPane::Costs => Self::Costs,
            SavedPane::Session(session) => Self::Own(session),
        }
    }
}

#[derive(Deserialize, Serialize)]
struct Saved {
    version: u32,
    /// The conversations that have a panel of their own.
    #[serde(default)]
    conversations: Vec<SessionKey>,
    layout: PanelSave<SavedPane>,
}

fn spec(pane: &Pane) -> PanelSpec {
    // Where not all of them fit, those that are not in use give way.
    let about = PanelSpec::new().min(LEAST.0, LEAST.1).priority(1);
    match pane {
        // Everything begins there, so it is always to be found, and never behind a tab.
        Pane::Machines => PanelSpec::new().min(30, 6).closable(false).stackable(false),
        Pane::Own(_) => about.on_close(CloseBehavior::Request),
        _ => about,
    }
}

/// The machines beside one stack of everything about the selected one.
fn at_first() -> PanelLayout<Pane> {
    let [machines, about @ ..] = Pane::ALL;
    let mut layout = PanelLayout::new(row([
        // From the width at which they are beside each other, the names of all tabs have room.
        panel(machines),
        stack(about),
    ]));
    for pane in &Pane::ALL {
        layout = layout.with_spec(pane, spec(pane));
    }
    let above = Relocation::new(Arrangement::SIDE_BY_SIDE, Target::Root(Direction::Up));
    layout.set_relocation(&Pane::Machines, Some(above.size(Size::percent(55))));
    let _ = layout.focus(&Pane::Machines);
    let _ = layout.drain_events();
    layout
}

/// The layout with where it is remembered.
#[derive(Debug)]
pub struct Panels {
    pub layout: std::cell::RefCell<PanelLayout<Pane>>,
    file: Option<StateFile>,
    /// Something is to be saved once no side or panel is being dragged.
    changed: bool,
}

impl Panels {
    /// The panels as they were left, or as they are at first.
    pub fn new(file: Option<PathBuf>) -> Self {
        let mut file = file.map(|path| StateFile::new(path, &[VERSION]));
        let mut layout = at_first();
        if let Some(saved) = file.as_mut().and_then(StateFile::load::<Saved>) {
            restore(&mut layout, saved);
        }
        Self {
            layout: layout.into(),
            file,
            changed: false,
        }
    }

    /// The conversations that have a panel of their own.
    pub fn own(&self) -> Vec<SessionKey> {
        let keys = self.layout.borrow().keys().into_iter();
        keys.filter_map(|pane| match pane {
            Pane::Own(session) => Some(session),
            _ => None,
        })
        .collect()
    }

    /// The panels about machines and agents that are open, in the order of the layout.
    pub fn open(&self) -> Vec<Pane> {
        let layout = self.layout.borrow();
        let keys = layout.keys().into_iter();
        keys.filter(|pane| *pane != Pane::Machines && layout.is_open(pane))
            .collect()
    }

    /// The panels that share a place with others.
    pub fn stacked(&self) -> BTreeSet<Pane> {
        let layout = self.layout.borrow();
        let mut keys = layout.keys();
        keys.retain(|pane| layout.stack_of(pane).len() > 1);
        keys.into_iter().collect()
    }

    /// Give a conversation a panel of its own, beside that of the selected agent where both have
    /// room.
    pub fn add(&mut self, session: SessionKey) {
        let layout = self.layout.get_mut();
        let pane = Pane::Own(session);
        let beside = |of: &Pane| layout.is_open(of);
        let open = std::iter::once(Pane::Conversation).chain(layout.keys());
        let of = open
            .filter(|of| *of != Pane::Machines)
            .find(beside)
            .unwrap_or(Pane::Machines);
        let room = layout.arrangement().and_then(|placed| {
            let place = placed.panel(&of)?;
            (!placed.focus_only && placed.maximized.is_none()).then_some(place.rect)
        });
        let edge = |side| Target::Edge {
            of: of.clone(),
            side,
        };
        let target = match room {
            Some(room) if room.width >= TWO_BESIDE => edge(Direction::Right),
            Some(room) if room.height < TWO_BELOW && of != Pane::Machines => {
                Target::Stack(of.clone())
            }
            _ => edge(Direction::Down),
        };
        layout.insert(pane.clone(), spec(&pane), Some(target));
        self.changed = true;
    }

    /// Take the panel of a conversation away.
    pub fn remove(&mut self, session: &SessionKey) {
        let pane = Pane::Own(session.clone());
        self.layout.get_mut().remove(&pane);
        self.changed = true;
    }

    /// Let a panel have the keyboard, and bring it to the front for that.
    pub fn show(&mut self, pane: &Pane) {
        let layout = self.layout.get_mut();
        if layout.focused() != Some(pane) || !layout.is_open(pane) {
            self.reveal(pane);
        }
    }

    /// Bring a panel back, however it is hidden, and let it have the keyboard. One that hides it as
    /// it is maximized makes room, or hands that on inside its stack.
    pub fn reveal(&mut self, pane: &Pane) {
        let layout = self.layout.get_mut();
        let same_stack =
            (layout.maximized()).is_some_and(|one| layout.stack_of(one).contains(pane));
        if !(same_stack && layout.is_open(pane) && layout.set_maximized(Some(pane)).is_ok()) {
            let _ = layout.reveal(pane);
        }
    }

    /// Move a panel that way: out of its stack as a drag to that side does, and otherwise to the
    /// other side of its neighbor there.
    ///
    /// BMUX's own command exchanges the two instead. With a stack that does nothing for a tab beside
    /// which there is no other panel, and puts the neighbor behind a tab.
    ///
    /// # Errors
    ///
    /// * Why the panel stays where it is.
    pub fn move_out(&mut self, pane: &Pane, direction: Direction) -> Result<(), PanelRefusal> {
        let layout = self.layout.get_mut();
        let edge = |of: Pane| Target::Edge {
            of,
            side: direction,
        };
        let stacked = layout.stack_of(pane);
        let beside = (stacked.iter()).find(|other| *other != pane && layout.is_open(other));
        let target = if let Some(other) = beside {
            edge(other.clone())
        } else {
            let neighbor = layout.neighbor(pane, direction)?;
            if stacked.len() > 1 || layout.stack_of(&neighbor).len() > 1 {
                edge(neighbor)
            } else {
                Target::Swap(neighbor)
            }
        };
        layout.move_panel(pane, &target)
    }

    /// Note that something is to be remembered.
    pub const fn note_change(&mut self) {
        self.changed = true;
    }

    /// Remember the panels, unless the user is still moving one.
    ///
    /// # Errors
    ///
    /// * Why the file cannot be written. It is not tried again until something else changes.
    pub fn save(&mut self) -> Result<(), String> {
        let conversations = self.own();
        let layout = self.layout.get_mut();
        let Some(file) = self.file.as_mut() else {
            return Ok(());
        };
        if let Some(failure) = file.take_failure() {
            return Err(failure.to_string());
        }
        if !self.changed {
            return Ok(());
        }
        if layout.gesture_active() {
            return Ok(());
        }
        self.changed = false;
        let mut save = layout.save();
        // Whoever starts wants to see the machines.
        save.snapshot.maximized = None;
        save.snapshot.focus = None;
        let saved = Saved {
            version: VERSION,
            conversations,
            layout: save.map_keys(SavedPane::from),
        };
        file.save(&saved)
            .map(drop)
            .map_err(|error| error.to_string())
    }

    /// Everything as at first, also the next time.
    pub fn reset(&mut self) {
        if let Some(file) = &mut self.file {
            let _ = file.remove();
        }
        self.layout = at_first().into();
        self.changed = false;
    }

    /// Follow the size: whether only one panel has room, and which gives way last.
    pub fn fit(&mut self, alone: bool, used: &Pane) {
        let layout = self.layout.get_mut();
        let options = PanelLayoutOptions {
            focus_only_below: alone.then_some(u16::MAX),
            // Tabs of the panel tell what else there is.
            bare_when_alone: true,
            ..PanelLayoutOptions::default()
        };
        if *layout.options() != options {
            layout.set_options(options);
        }
        for pane in layout.keys() {
            let mut spec = layout.spec(&pane).clone();
            if spec.priority.is_some() {
                let priority = Some(if pane == *used { 2 } else { 1 });
                if spec.priority != priority {
                    spec.priority = priority;
                    layout.set_spec(&pane, spec);
                }
            }
        }
    }

    /// The panels about machines and agents that are in front, before anything was drawn.
    pub fn in_front(&self) -> Vec<Pane> {
        let placed = self.layout.borrow().arrange(FULL);
        let panes = placed.panels.into_iter().map(|placed| placed.key);
        panes.filter(|pane| *pane != Pane::Machines).collect()
    }
}

fn restore(layout: &mut PanelLayout<Pane>, saved: Saved) {
    let own: BTreeSet<_> = saved.conversations.into_iter().collect();
    for session in own.into_iter().take(OWN_CONVERSATIONS) {
        let pane = Pane::Own(session);
        layout.insert(pane.clone(), spec(&pane), Some(Target::Stack(Pane::Costs)));
    }
    let mut save = saved.layout.map_keys(Pane::from);
    let closed = &mut save.snapshot.closed;
    closed.retain(|pane| !matches!(pane, Pane::Machines | Pane::Own(_)));
    save.snapshot.maximized = None;
    layout.load(save);
    let _ = layout.focus(&Pane::Machines);
    let _ = layout.drain_events();
}

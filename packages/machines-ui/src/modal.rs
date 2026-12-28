//! Dialogs over the panel.
use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

use bcode_machines_ui_models::{Ability, Command, Credential, MachineKey, Notes, OwnAction};
use bmux_tui_components::{
    scroll_view::ScrollViewState, selectable_list::SelectableListState, text_input::TextInputState,
};

use crate::{
    form::{Form, text_state},
    keymap::Action,
};

#[derive(Debug)]
pub enum Modal {
    Palette(Box<Palette>),
    Help(Cell<ScrollViewState>),
    Form(Box<Form<Purpose>>, Cell<ScrollViewState>),
    Confirm(Confirm),
    Notes(NotesView),
    Told(Told),
}

/// A result that is too long for one line.
#[derive(Debug)]
pub struct Told {
    pub title: String,
    pub text: String,
    pub failed: bool,
    pub scroll: Cell<ScrollViewState>,
}

/// What is known about the past of a machine.
#[derive(Debug)]
pub struct NotesView {
    pub machine: MachineKey,
    pub name: String,
    /// Nothing while it is looked up, and otherwise that or why it is not known.
    pub notes: Option<Result<Notes, String>>,
    pub scroll: Cell<ScrollViewState>,
}

/// What a form is for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Purpose {
    /// Start work somewhere.
    Work,
    Task(Vec<MachineKey>),
    Extend(Vec<MachineKey>),
    Start(Vec<MachineKey>),
    Apply(Vec<MachineKey>),
    Rename(MachineKey),
    Files(Vec<MachineKey>),
    SaveSnapshot(MachineKey),
    DeleteSnapshot,
    Credentials(Vec<Credential>),
    Own(Box<Own>),
}

/// An action that a provider declares, and the machines to do it with. Without any it is about the
/// provider as a whole.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Own {
    pub provider: String,
    pub action: OwnAction,
    pub machines: Vec<MachineKey>,
}

/// Which actions a list has.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Menu {
    /// All, also with why something cannot be done now.
    All,
    /// What can be done now with the machine under the pointer.
    Possible,
    /// What can be done now with the panels.
    Panels,
}

/// Every action, to be found by typing.
#[derive(Debug)]
pub struct Palette {
    pub query: RefCell<TextInputState>,
    /// The identifier of the chosen action, which stays chosen wherever its row moves.
    pub chosen: Option<String>,
    /// The machines that it was opened for.
    pub aimed: Vec<MachineKey>,
    pub list: Cell<SelectableListState>,
    /// The selection moved with the keyboard since the last frame.
    pub reveal: Cell<bool>,
    pub menu: Menu,
    /// For the machine under the pointer, whatever is marked.
    pub alone: bool,
}

impl Palette {
    pub fn new(aimed: Vec<MachineKey>, menu: Menu, alone: bool) -> Self {
        Self {
            query: text_state(""),
            chosen: None,
            aimed,
            list: Cell::new(SelectableListState::new(None)),
            reveal: Cell::new(true),
            menu,
            alone,
        }
    }

    /// Show this row as the chosen one.
    pub fn select(&self, row: Option<usize>) {
        let mut list = self.list.get();
        list.set_selected(row);
        list.set_focused(row);
        self.list.set(list);
    }
}

/// A key or a press this soon after something appeared was meant for what was there before, as
/// the second press of a double click is.
pub const PAUSE: Duration = Duration::from_millis(500);

/// A question before something that cannot be undone.
#[derive(Debug)]
pub struct Confirm {
    /// Tells it from every other question.
    pub id: u64,
    pub title: String,
    pub text: String,
    pub items: Vec<ConfirmItem>,
    pub button: String,
    /// Whether the button that does it has the keyboard, and not the one that leaves.
    pub agreed: bool,
    pub commands: Vec<Command>,
    /// Whether it is about leaving the panel while operations run.
    pub leaves: bool,
    /// Whether it is about what exists already and is replaced, and not about what ends.
    pub replaces: bool,
    pub scroll: Cell<ScrollViewState>,
    /// Since when it tells all that is lost.
    known_since: Option<Instant>,
}

impl Confirm {
    /// A question whose safe answer has the keyboard.
    pub fn new(
        id: u64,
        title: String,
        text: &str,
        items: Vec<ConfirmItem>,
        button: &str,
        commands: Vec<Command>,
    ) -> Self {
        Self {
            id,
            title,
            text: text.to_owned(),
            items,
            button: button.to_owned(),
            agreed: false,
            commands,
            leaves: false,
            replaces: false,
            scroll: Cell::default(),
            known_since: None,
        }
    }

    /// Remember when nothing was left to look up.
    pub fn note_known(&mut self, now: Instant) {
        let looks = |item: &ConfirmItem| matches!(item.losses, Losses::Looking);
        if self.known_since.is_none() && !self.items.iter().any(looks) {
            self.known_since = Some(now);
        }
    }

    /// Whether it tells what is lost. Nobody can agree before.
    pub const fn is_known(&self) -> bool {
        self.known_since.is_some()
    }

    /// Whether it could be read before now.
    pub fn was_readable(&self, now: Instant) -> bool {
        self.known_since
            .is_some_and(|since| now.saturating_duration_since(since) >= PAUSE)
    }

    /// The commands after somebody agreed, who knows what is lost by them.
    pub fn agreed_commands(self) -> Vec<Command> {
        let loses = |key: &MachineKey| {
            let mut items = self.items.iter();
            items.any(|item| item.machine.as_ref() == Some(key) && !item.losses.is_nothing())
        };
        let agreed = |command| match command {
            Command::Stop { machine, .. } => Command::Stop {
                agreed: loses(&machine),
                machine,
            },
            command @ (Command::Copy { .. } | Command::Sync { .. }) => {
                let mut items = self.items.iter();
                match items.find(|item| item.machine.as_ref() == command.machine()) {
                    Some(item) if item.losses.is_nothing() => command,
                    // Nobody could tell which, so that they agreed to any.
                    Some(item) if matches!(item.losses, Losses::Unknown(_)) => command.agreed(),
                    Some(item) => command.agreed_to(item.paths.clone()),
                    None => command,
                }
            }
            command => command,
        };
        self.commands.into_iter().map(agreed).collect()
    }
}

/// One machine, or something else, that a question is about.
#[derive(Debug)]
pub struct ConfirmItem {
    /// The machine whose losses are looked up.
    pub machine: Option<MachineKey>,
    pub name: String,
    pub losses: Losses,
    /// The files that are replaced, all of them, where it is about files.
    pub paths: Vec<String>,
}

impl ConfirmItem {
    /// Something that is no machine, or loses what its provider declares.
    pub fn other(name: String, loses: String) -> Self {
        Self {
            machine: None,
            name,
            losses: Losses::Known(vec![loses]),
            paths: Vec::new(),
        }
    }
}

/// What would be lost.
#[derive(Debug)]
pub enum Losses {
    /// This is being looked up.
    Looking,
    /// It is known.
    Known(Vec<String>),
    /// It could not be looked up.
    Unknown(String),
}

impl Losses {
    /// Whether it is known that nothing is lost.
    pub const fn is_nothing(&self) -> bool {
        matches!(self, Self::Known(lines) if lines.is_empty())
    }
}

/// What the palette can do.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Deed {
    Usual(Action),
    /// Something with the account at the provider of this identifier.
    Account(Ability, String),
    Own(Own),
}

/// An action as the palette shows it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Offer {
    pub id: String,
    pub title: String,
    pub deed: Deed,
    /// Why it cannot be done now.
    pub refusal: Option<String>,
}

//! Dialogs over the panel.
use std::cell::{Cell, RefCell};

use bcode_machines_ui_models::{Command, MachineKey, OwnAction};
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
}

/// What a form is for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Purpose {
    Create,
    Task(Vec<MachineKey>),
    Extend(Vec<MachineKey>),
    Start(Vec<MachineKey>),
    Apply(Vec<MachineKey>),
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

/// Every action, to be found by typing.
#[derive(Debug)]
pub struct Palette {
    pub query: RefCell<TextInputState>,
    pub list: Cell<SelectableListState>,
    /// The selection moved with the keyboard since the last frame.
    pub reveal: Cell<bool>,
    /// Only what can be done now, as for a menu at a machine.
    pub possible_only: bool,
}

impl Palette {
    pub fn new(possible_only: bool) -> Self {
        Self {
            query: text_state(""),
            list: Cell::new(SelectableListState::new(Some(0))),
            reveal: Cell::new(true),
            possible_only,
        }
    }

    /// Choose this row.
    pub fn select(&self, row: Option<usize>) {
        let mut list = self.list.get();
        list.set_selected(row);
        list.set_focused(row);
        self.list.set(list);
    }
}

/// A question before something that cannot be undone.
#[derive(Debug)]
pub struct Confirm {
    pub title: String,
    pub text: String,
    pub items: Vec<ConfirmItem>,
    pub button: String,
    /// Whether the button that does it has the keyboard, and not the one that leaves.
    pub agreed: bool,
    pub commands: Vec<Command>,
    pub scroll: Cell<ScrollViewState>,
}

/// One machine that a question is about.
#[derive(Debug)]
pub struct ConfirmItem {
    pub machine: MachineKey,
    pub name: String,
    pub losses: Losses,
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

/// What the palette can do.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Deed {
    Usual(Action),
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

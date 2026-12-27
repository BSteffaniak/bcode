//! Fields to fill in.
use std::{
    cell::{Cell, RefCell},
    collections::BTreeSet,
};

use bcode_machines_ui_models::{Choice, Configured, MachineKey};
use bmux_text_edit::TextEditBuffer;
use bmux_tui_components::{
    selectable_list::SelectableListState,
    tab_bar::TabBarState,
    text_input::{TextInputPolicy, TextInputState},
};

/// How text is entered everywhere in the panel.
pub const TEXT: TextInputPolicy = TextInputPolicy::chat_composer();

/// A text that can be edited.
pub fn text_state(text: &str) -> RefCell<TextInputState> {
    RefCell::new(TextInputState::new(TextEditBuffer::from_text(text)))
}

/// What was typed.
pub fn typed(input: &RefCell<TextInputState>) -> String {
    input.borrow().buffer().text().to_owned()
}

/// Where work can go.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Place {
    /// To a new machine, of the usual size unless one is named.
    New {
        provider: String,
        size: Option<String>,
    },
    /// To a machine that is there.
    On(MachineKey),
}

/// A place with what there is to know before it is chosen.
#[derive(Clone, Debug)]
pub struct Spot {
    pub place: Place,
    /// What stands above the first of its kind.
    pub group: &'static str,
    /// What it is called in a few words.
    pub name: String,
    pub label: String,
    /// How much is left there.
    pub room: Option<String>,
    /// Why it cannot be chosen.
    pub refusal: Option<String>,
    /// What it costs and when it ends, as far as that does not depend on the other fields.
    pub terms: String,
    /// What the settings say about a new machine there, for each kind of machine.
    pub configured: Vec<Configured>,
}

/// How a field is filled in.
#[derive(Debug)]
pub enum Control {
    Text {
        input: Box<RefCell<TextInputState>>,
        /// Rows it may grow to.
        rows: u16,
    },
    /// One of several.
    Pick {
        options: Vec<Choice>,
        state: RefCell<TabBarState>,
    },
    /// Any of several.
    Many {
        options: Vec<Choice>,
        chosen: RefCell<BTreeSet<usize>>,
        cursor: RefCell<SelectableListState>,
    },
    /// One place of a list below each other.
    Places {
        spots: Vec<Spot>,
        chosen: Cell<Option<usize>>,
        /// Another one was chosen since this was asked last.
        changed: Cell<bool>,
    },
    /// Shows the fields after it, or not.
    Fold(Cell<bool>),
}

#[derive(Debug)]
pub struct Field {
    pub id: String,
    pub label: String,
    pub help: String,
    pub required: bool,
    pub control: Control,
    pub error: Option<String>,
    /// It is not shown and cannot be reached.
    pub hidden: bool,
}

impl Field {
    fn new(id: impl Into<String>, label: impl Into<String>, control: Control) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            help: String::new(),
            required: false,
            control,
            error: None,
            hidden: false,
        }
    }

    /// One of these places.
    pub fn places(id: &str, label: &str, spots: Vec<Spot>, chosen: Option<usize>) -> Self {
        let control = Control::Places {
            spots,
            chosen: Cell::new(chosen),
            changed: Cell::new(false),
        };
        Self::new(id, label, control)
    }

    /// What shows the fields after it.
    pub fn fold(id: &str, label: &str) -> Self {
        Self::new(id, label, Control::Fold(Cell::new(false)))
    }

    /// The place that is chosen, with what is known of it.
    pub fn spot(&self) -> Option<&Spot> {
        match &self.control {
            Control::Places { spots, chosen, .. } => spots.get(chosen.get()?),
            _ => None,
        }
    }

    /// The place that is chosen.
    pub fn place(&self) -> Option<&Place> {
        Some(&self.spot()?.place)
    }

    /// Take over what was typed and chosen in an earlier one, whose options may have been others.
    /// Places are not taken over.
    pub fn take_over(&mut self, before: Self) {
        self.error = before.error;
        match (&mut self.control, before.control) {
            (Control::Text { input, .. }, Control::Text { input: typed, .. }) => *input = typed,
            (Control::Fold(open), Control::Fold(was)) => *open = was,
            (
                Control::Pick { options, state },
                Control::Pick {
                    options: old,
                    state: chosen,
                },
            ) => {
                let at = chosen.borrow().selected();
                let Some(chosen) = at.and_then(|at| old.into_iter().nth(at)) else {
                    return;
                };
                // One that is gone stays chosen, so that nothing else is taken in its place.
                let same = options.iter().position(|one| one.value == chosen.value);
                let at = same.unwrap_or_else(|| {
                    options.push(chosen);
                    options.len() - 1
                });
                state.borrow_mut().set_selected(Some(at));
            }
            _ => {}
        }
    }

    /// Choose this place, if it can be.
    pub fn choose(&self, at: usize) {
        if let Control::Places {
            spots,
            chosen,
            changed,
        } = &self.control
            && spots.get(at).is_some_and(|spot| spot.refusal.is_none())
            && chosen.replace(Some(at)) != Some(at)
        {
            changed.set(true);
        }
    }

    /// Forget what was wrong with the place that was chosen, once another one is.
    pub fn forget_other_place(&mut self) {
        if let Control::Places { changed, .. } = &self.control
            && changed.take()
        {
            self.error = None;
        }
    }

    /// Choose the next place that can be, or the one before, if there is any.
    fn step_place(&self, forward: bool) {
        let Control::Places { spots, chosen, .. } = &self.control else {
            return;
        };
        let can = |at: &usize| spots[*at].refusal.is_none();
        let next = match (chosen.get(), forward) {
            (None, _) => (0..spots.len()).find(can),
            (Some(at), true) => (at + 1..spots.len()).find(can),
            (Some(at), false) => (0..at).rev().find(can),
        };
        if let Some(next) = next {
            self.choose(next);
        }
    }

    /// Whether the fields after it are shown.
    pub const fn is_open(&self) -> bool {
        matches!(&self.control, Control::Fold(open) if open.get())
    }

    /// Whether it hides the fields after it.
    pub const fn is_closed(&self) -> bool {
        matches!(&self.control, Control::Fold(open) if !open.get())
    }

    /// What is chosen or typed, as it is shown.
    pub fn shown(&self) -> Option<String> {
        if let Control::Pick { options, state } = &self.control {
            return Some(options.get(state.borrow().selected()?)?.label.clone());
        }
        self.value()
    }

    pub fn text(id: impl Into<String>, label: impl Into<String>, text: &str, rows: u16) -> Self {
        Self::new(
            id,
            label,
            Control::Text {
                input: Box::new(text_state(text)),
                rows,
            },
        )
    }

    /// One of the options, at first the one with this value or else the first.
    pub fn pick(
        id: impl Into<String>,
        label: impl Into<String>,
        options: Vec<Choice>,
        value: Option<&str>,
    ) -> Self {
        let selected = options
            .iter()
            .position(|option| Some(&*option.value) == value)
            .unwrap_or(0);
        Self::new(
            id,
            label,
            Control::Pick {
                options,
                state: RefCell::new(TabBarState::new(Some(selected))),
            },
        )
    }

    pub fn many(id: impl Into<String>, label: impl Into<String>, options: Vec<Choice>) -> Self {
        Self::new(
            id,
            label,
            Control::Many {
                options,
                chosen: RefCell::default(),
                cursor: RefCell::new(SelectableListState::new(Some(0))),
            },
        )
    }

    pub fn help(mut self, help: impl Into<String>) -> Self {
        self.help = help.into();
        self
    }

    pub const fn required(mut self) -> Self {
        self.required = true;
        self
    }

    /// What is chosen or typed, unless it is empty.
    pub fn value(&self) -> Option<String> {
        let value = match &self.control {
            Control::Text { input, .. } => typed(input).trim().to_owned(),
            Control::Pick { options, state } => {
                options.get(state.borrow().selected()?)?.value.clone()
            }
            Control::Many { .. } | Control::Places { .. } | Control::Fold(_) => return None,
        };
        (!value.is_empty()).then_some(value)
    }

    /// What the option that is chosen means, or else the field.
    pub fn about(&self) -> Option<&str> {
        let chosen = match &self.control {
            Control::Pick { options, state } => {
                let at = state.borrow().selected();
                at.and_then(|at| options.get(at)?.about.as_deref())
            }
            _ => None,
        };
        chosen.or_else(|| (!self.help.is_empty()).then_some(&*self.help))
    }

    /// Everything that is chosen.
    pub fn values(&self) -> Vec<String> {
        match &self.control {
            Control::Many {
                options, chosen, ..
            } => chosen
                .borrow()
                .iter()
                .filter_map(|index| options.get(*index))
                .map(|option| option.value.clone())
                .collect(),
            _ => self.value().into_iter().collect(),
        }
    }

    /// Choose the next or previous option.
    pub fn step(&self, forward: bool) {
        match &self.control {
            Control::Text { .. } => {}
            Control::Places { .. } => self.step_place(forward),
            Control::Fold(open) => open.set(forward),
            Control::Pick { options, state } => {
                let mut state = state.borrow_mut();
                let next = moved(state.selected(), options.len(), forward);
                state.set_selected(next);
            }
            Control::Many {
                options, cursor, ..
            } => {
                let mut cursor = cursor.borrow_mut();
                let next = moved(cursor.selected(), options.len(), forward);
                cursor.set_selected(next);
            }
        }
    }

    /// Choose the option at the cursor or do not any more. Where one is chosen, the next one.
    pub fn toggle(&self) {
        if matches!(self.control, Control::Pick { .. }) {
            self.step(true);
        }
        if let Control::Fold(open) = &self.control {
            open.set(!open.get());
        }
        if let Control::Many { chosen, cursor, .. } = &self.control
            && let Some(index) = cursor.borrow().selected()
        {
            let mut chosen = chosen.borrow_mut();
            if !chosen.remove(&index) {
                chosen.insert(index);
            }
        }
    }
}

fn moved(from: Option<usize>, len: usize, forward: bool) -> Option<usize> {
    let last = len.checked_sub(1)?;
    let from = from.unwrap_or(0).min(last);
    Some(match (forward, from) {
        (true, from) if from == last => 0,
        (true, from) => from + 1,
        (false, 0) => last,
        (false, from) => from - 1,
    })
}

#[derive(Debug)]
pub struct Form<P> {
    pub title: String,
    /// What the fields are for.
    pub purpose: P,
    pub fields: Vec<Field>,
    /// The field with the keyboard. After the last one comes the button.
    pub focus: usize,
    pub button: String,
}

impl<P> Form<P> {
    pub fn focused(&self) -> Option<&Field> {
        self.fields.get(self.focus)
    }

    pub fn move_focus(&mut self, forward: bool) {
        for _ in 0..=self.fields.len() {
            self.focus = moved(Some(self.focus), self.fields.len() + 1, forward).unwrap_or(0);
            if self.focused().is_none_or(|field| !field.hidden) {
                return;
            }
        }
    }

    pub fn field(&self, id: &str) -> Option<&Field> {
        self.fields.iter().find(|field| field.id == id)
    }

    pub fn value(&self, id: &str) -> Option<String> {
        self.field(id).and_then(Field::value)
    }

    /// A positive number of hours, if one was typed.
    pub fn hours(&self, id: &str) -> Result<Option<f64>, String> {
        let Some(text) = self.value(id) else {
            return Ok(None);
        };
        text.trim_end_matches('h')
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|hours| hours.is_finite() && *hours > 0.0)
            .map(Some)
            .ok_or_else(|| "a number of hours, such as 4 or 1.5".to_owned())
    }

    /// Put the error at its field and go there.
    pub fn refuse(&mut self, id: &str, error: impl Into<String>) {
        if let Some(index) = self.fields.iter().position(|field| field.id == id) {
            self.fields[index].error = Some(error.into());
            self.focus = index;
            // It may be behind this one.
            for field in &self.fields[..index] {
                if let Control::Fold(open) = &field.control {
                    open.set(true);
                }
            }
        }
    }

    /// Whether every required field has something. The first that has not is told and focused.
    pub fn check(&mut self) -> bool {
        for field in &mut self.fields {
            field.error = None;
        }
        let missing = self
            .fields
            .iter()
            .find(|field| field.required && field.values().is_empty())
            .map(|field| field.id.clone());
        if let Some(id) = missing {
            self.refuse(&id, "needed");
            return false;
        }
        true
    }
}

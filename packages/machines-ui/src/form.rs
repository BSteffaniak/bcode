//! Fields to fill in.
use std::{cell::RefCell, collections::BTreeSet};

use bcode_machines_ui_models::Choice;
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
}

#[derive(Debug)]
pub struct Field {
    pub id: String,
    pub label: String,
    pub help: String,
    pub required: bool,
    pub control: Control,
    pub error: Option<String>,
}

impl Field {
    pub fn text(id: impl Into<String>, label: impl Into<String>, text: &str, rows: u16) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            help: String::new(),
            required: false,
            control: Control::Text {
                input: Box::new(text_state(text)),
                rows,
            },
            error: None,
        }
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
        Self {
            id: id.into(),
            label: label.into(),
            help: String::new(),
            required: false,
            control: Control::Pick {
                options,
                state: RefCell::new(TabBarState::new(Some(selected))),
            },
            error: None,
        }
    }

    pub fn many(id: impl Into<String>, label: impl Into<String>, options: Vec<Choice>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            help: String::new(),
            required: false,
            control: Control::Many {
                options,
                chosen: RefCell::default(),
                cursor: RefCell::new(SelectableListState::new(Some(0))),
            },
            error: None,
        }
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
            Control::Many { .. } => return None,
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
        self.focus = moved(Some(self.focus), self.fields.len() + 1, forward).unwrap_or(0);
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

//! The sections of the panel: each has a list, with actions of its own.
//!
//! Everything else is the same for all of them: the header, messages, the keys of
//! [`Scope::Global`], the palette, dialogs and forms, and operations, which are any
//! [`Command`](bcode_machines_ui_models::Command) of the host. Another section takes
//!
//! * a variant here with its scopes, and its actions in [`keymap`](crate::keymap),
//! * its state beside that of the panel, and its feed and commands at the host,
//! * an arm where the compiler asks for one: its keys, its hints and what it draws,
//! * a way to switch, which one section does not need.
//!
//! Sections do not know each other, so none of them changes with another one.
//! What cannot be undone or ends running work asks in the one way of `app/ask.rs`.
use crate::keymap::Scope;

/// A section.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Section {
    /// The machines and the agents on them.
    #[default]
    Machines,
}

impl Section {
    /// The section whose keys these are. Nothing when they are those of all.
    pub const fn of(scope: Scope) -> Option<Self> {
        match scope {
            Scope::Answer
            | Scope::Machine
            | Scope::List
            | Scope::Detail
            | Scope::View
            | Scope::Panels => Some(Self::Machines),
            Scope::Global | Scope::Form => None,
        }
    }

    /// Whether these keys are of use here.
    pub fn has(self, scope: Scope) -> bool {
        Self::of(scope).is_none_or(|section| section == self)
    }
}

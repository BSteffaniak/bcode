//! What a provider declares that can be done with it.
//!
//! An interface shows and offers what is declared here. It knows no provider and has no condition
//! on one: whatever is special about a provider is in these values.
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::Choice;

/// Something that not every provider can do.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Ability {
    /// Make a machine.
    Create,
    /// Turn a stopped machine on.
    Start,
    /// Turn a machine off and keep it.
    Stop,
    /// Set when a machine stops by itself.
    Extend,
    /// Give a machine another name.
    Rename,
    /// Bring back a machine that does not answer.
    Recover,
    /// Make a machine with the disk of another one.
    Copy,
    /// Keep copies of disks apart from their machines.
    Snapshots,
    /// Tell until when the disk of a stopped machine is kept.
    Kept,
    /// Tell what a machine used up.
    Usage,
    /// Tell what was written down about a machine.
    Logs,
    /// Ask whether everything works there.
    Check,
    /// Sign in.
    SignIn,
    /// End the sign-in.
    SignOut,
}

/// What a provider can do, and within which limits. The default can do everything.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Abilities {
    /// What it cannot do, with the reason for people.
    pub missing: BTreeMap<Ability, String>,
    /// Limits of what it can do, for people, such as "stopped machines are kept for 14 days".
    pub limits: BTreeMap<Ability, String>,
    /// What is lost by it besides what is on the machine, for people.
    pub loses: BTreeMap<Ability, String>,
    /// How many hours from now a machine can stay on at most when this is done.
    pub longest_hours: BTreeMap<Ability, f64>,
    /// Sizes to choose from. When there are none, it makes machines of its usual size.
    pub sizes: Vec<Choice>,
    /// Places to choose from, such as regions or projects.
    pub places: Vec<Choice>,
    /// What only this provider has.
    pub actions: Vec<OwnAction>,
}

impl Abilities {
    /// Why this cannot be done. Nothing when it can.
    #[must_use]
    pub fn refusal(&self, ability: Ability) -> Option<&str> {
        self.missing.get(&ability).map(String::as_str)
    }

    /// The action with this identifier.
    #[must_use]
    pub fn action(&self, id: &str) -> Option<&OwnAction> {
        self.actions.iter().find(|action| action.id == id)
    }
}

/// An action that one provider has and declares itself.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct OwnAction {
    /// Stable identifier, unique within the provider.
    pub id: String,
    /// A few words, as in a menu.
    pub title: String,
    /// One sentence on what it does.
    pub about: String,
    /// What it needs to know.
    pub parameters: Vec<Parameter>,
    /// What may be lost by it, so that it is asked for first.
    pub loses: Option<String>,
    /// Whether it is done with one machine, and not with the provider as a whole.
    pub of_machine: bool,
}

/// What an [`OwnAction`] needs to know.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Parameter {
    /// Stable identifier, unique within the action.
    pub id: String,
    /// Its name for people.
    pub title: String,
    /// What to enter, in a few words.
    pub about: String,
    /// What can be chosen. When there is nothing, any text can be entered.
    pub options: Vec<Choice>,
    /// Whether it must be given.
    pub required: bool,
}

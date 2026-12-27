//! What can be done with keys, and with which.
//!
//! Every action is registered with a [`KeymapRegistry`], so that users change its keys under
//! `[tui.keybindings.scopes."machines.<scope>"]` as those of any other Bcode action. The
//! palette, the help and the hints show the keys that are really bound.

use std::collections::BTreeMap;

use bcode_keymap::{KeymapAction, KeymapError, KeymapRegistry, SequenceMatch};
use bmux_keyboard::{KeyCode, KeyStroke};

/// Where keys apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Scope {
    /// While an agent asks something.
    Answer,
    /// Everything that is done with a machine or its agent.
    Machine,
    /// The list of machines.
    List,
    /// The details beside it.
    Detail,
    /// What is shown of the machines, in the list and the details.
    View,
    /// Everywhere outside text entry, whatever is shown.
    Global,
    /// Text entry and dialogs.
    Form,
}

impl Scope {
    /// Every scope, in help order.
    pub const ALL: [Self; 7] = [
        Self::Answer,
        Self::Machine,
        Self::List,
        Self::Detail,
        Self::View,
        Self::Global,
        Self::Form,
    ];

    /// Its name in the configuration.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Answer => "machines.answer",
            Self::Machine => "machines.machine",
            Self::List => "machines.list",
            Self::Detail => "machines.detail",
            Self::View => "machines.view",
            Self::Global => "machines.global",
            Self::Form => "machines.form",
        }
    }

    /// Its name in the help.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Answer => "Answer an agent",
            Self::Machine => "Machines and agents",
            Self::List => "The list",
            Self::Detail => "The details",
            Self::View => "What is shown",
            Self::Global => "Everywhere",
            Self::Form => "Text and dialogs",
        }
    }
}

macro_rules! actions {
    ($($variant:ident => $scope:ident, $name:literal, $description:literal, [$($key:literal),*];)*) => {
        /// A bindable command.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum Action {
            $(
                #[doc = $description]
                $variant,
            )*
        }

        impl Action {
            /// Every action, in help order.
            pub const ALL: &'static [Self] = &[$(Self::$variant),*];

            /// Scope the action belongs to.
            #[must_use]
            pub const fn scope(self) -> Scope {
                match self {
                    $(Self::$variant => Scope::$scope,)*
                }
            }

            /// Short name, unique within the scope.
            #[must_use]
            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)*
                }
            }

            /// Help description.
            #[must_use]
            pub const fn description(self) -> &'static str {
                match self {
                    $(Self::$variant => $description,)*
                }
            }

            /// Default key spellings.
            #[must_use]
            pub const fn defaults(self) -> &'static [&'static str] {
                match self {
                    $(Self::$variant => &[$($key),*],)*
                }
            }
        }
    };
}

actions! {
    Allow => Answer, "allow", "Allow what the agent asks for", ["a"];
    AllowAlways => Answer, "allow-always", "Allow it, now and from now on", ["shift+a"];
    Deny => Answer, "deny", "Deny it", ["d"];
    WholeRequest => Answer, "whole-request", "Show the whole request, or less of it", ["v"];

    Message => Machine, "message", "Write to the agent", ["m"];
    Open => Machine, "open", "Open the whole session", ["o"];
    Interrupt => Machine, "interrupt", "Interrupt the agent", ["i"];
    Task => Machine, "task", "Give a new task…", ["t"];
    Shell => Machine, "shell", "Open a shell", ["s"];
    Create => Machine, "create", "Start work on a new machine…", ["c"];
    Extend => Machine, "extend", "Extend the time left…", ["e"];
    Stop => Machine, "stop", "Stop", ["x"];
    Start => Machine, "start", "Start…", ["shift+s"];
    GoOn => Machine, "go-on", "Let agents go on that a usage limit stopped", ["shift+u"];
    Sync => Machine, "sync", "Send settings and sign-ins again", ["u"];
    Apply => Machine, "apply", "Add layers…", ["l"];
    Files => Machine, "files", "Copy files to it or from it…", ["f"];
    Rename => Machine, "rename", "Rename…", ["shift+r"];
    Recover => Machine, "recover", "Bring back one that does not answer", ["shift+b"];
    Notes => Machine, "notes", "What it used, and what was written down about it", ["shift+l"];
    SaveSnapshot => Machine, "save-snapshot", "Keep a snapshot of its disk…", ["shift+c"];
    DeleteSnapshot => Machine, "delete-snapshot", "Delete a snapshot…", ["shift+x"];
    Credentials => Machine, "credentials", "See, replace or revoke the credentials of machines…", ["shift+t"];
    Delete => Machine, "delete", "Delete…", ["shift+d", "delete"];
    CancelOperation => Machine, "cancel-operation", "Cancel what is being done, or dismiss its failure", ["shift+k"];

    Up => List, "up", "Previous", ["k", "up"];
    Down => List, "down", "Next", ["j", "down"];
    PageUp => List, "page-up", "Ten up", ["pageup"];
    PageDown => List, "page-down", "Ten down", ["pagedown"];
    Top => List, "top", "First", ["home", "g g"];
    Bottom => List, "bottom", "Last", ["end", "shift+g"];
    Details => List, "details", "Go to the details", ["enter", "right"];
    Mark => List, "mark", "Mark for an action on several machines", ["space"];
    MarkAll => List, "mark-all", "Mark all shown, or none", ["*"];

    ScrollUp => Detail, "scroll-up", "Scroll up", ["k", "up"];
    ScrollDown => Detail, "scroll-down", "Scroll down", ["j", "down"];
    ScrollPageUp => Detail, "scroll-page-up", "Scroll a page up", ["pageup"];
    ScrollPageDown => Detail, "scroll-page-down", "Scroll a page down", ["pagedown"];
    ScrollEnd => Detail, "scroll-end", "Follow the end", ["end", "shift+g"];
    Write => Detail, "write", "Write to the agent", ["enter"];
    List => Detail, "list", "Back to the list", ["left"];

    Filter => View, "filter", "Filter by typing", ["/"];
    Group => View, "group", "Group by state, provider, profile or repository", ["b"];
    NextWaiting => View, "next-waiting", "Next one that needs somebody", ["n"];
    BackFromSearch => View, "back-from-search", "Back to where that search began", ["p"];
    NextTab => View, "next-tab", "Next tab of the details", ["]"];
    PreviousTab => View, "previous-tab", "Previous tab of the details", ["["];
    NextPane => View, "next-pane", "Other side", ["tab", "shift+tab"];
    Back => View, "back", "Back, or clear marks and filter", ["escape"];

    Palette => Global, "palette", "Everything there is to do", [":", "ctrl+p"];
    Help => Global, "help", "Keys and symbols", ["?"];
    Refresh => Global, "refresh", "Look again now", ["r"];
    Quit => Global, "quit", "Quit", ["q", "ctrl+c"];

    Submit => Form, "submit", "Send or confirm", ["enter"];
    Cancel => Form, "cancel", "Leave", ["escape", "ctrl+c"];
    NextField => Form, "next-field", "Next field", ["tab"];
    PreviousField => Form, "previous-field", "Previous field", ["shift+tab"];
}

impl Action {
    /// Stable action identity.
    #[must_use]
    pub fn id(self) -> String {
        format!("bcode.{}.{}", self.scope().name(), self.name())
    }

    /// Registry declaration.
    #[must_use]
    pub fn definition(self) -> KeymapAction {
        KeymapAction {
            id: self.id(),
            scope: self.scope().name().to_owned(),
            description: self.description().to_owned(),
            defaults: self
                .defaults()
                .iter()
                .map(|key| (*key).to_owned())
                .collect(),
        }
    }

    /// Resolve an identity produced by [`Self::id`].
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|action| action.id() == id)
    }
}

/// Outcome of resolving input in a stack of scopes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    /// A registered action.
    Action(Action),
    /// More strokes are required.
    Pending,
    /// No binding matched.
    Unmatched,
}

/// Resolved bindings of the panel.
#[derive(Debug, Clone)]
pub struct Keymap {
    registry: KeymapRegistry,
}

impl Keymap {
    /// The effective keymap from the defaults and `overrides` (scope → key → action id).
    /// Binding an action replaces all its default keys. An id that is not an action of that
    /// scope binds nothing, without an error, but still takes the key from its default.
    ///
    /// # Errors
    ///
    /// * [`KeymapError`] for malformed or conflicting bindings.
    pub fn new(overrides: BTreeMap<String, BTreeMap<String, String>>) -> Result<Self, KeymapError> {
        let registry = bcode_keymap::resolve_registry(
            Action::ALL.iter().map(|action| action.definition()),
            overrides,
        )?;
        Ok(Self { registry })
    }

    /// The keymap with every default binding.
    ///
    /// # Panics
    ///
    /// Never: the defaults are checked by tests to register without conflicts.
    #[must_use]
    pub fn defaults() -> Self {
        Self::new(BTreeMap::new()).expect("default bindings register")
    }

    /// The underlying registry.
    #[must_use]
    pub const fn registry(&self) -> &KeymapRegistry {
        &self.registry
    }

    /// Resolve strokes typed so far against `scopes`, in priority order.
    #[must_use]
    pub fn resolve(&self, scopes: &[Scope], strokes: &[KeyStroke]) -> Resolution {
        let strokes: Vec<KeyStroke> = strokes.iter().copied().map(terminal_stroke).collect();
        let mut pending = false;
        for scope in scopes {
            match self.registry.resolve_sequence(scope.name(), &strokes) {
                SequenceMatch::Complete(id) => {
                    if let Some(action) = Action::from_id(id) {
                        return Resolution::Action(action);
                    }
                }
                SequenceMatch::Pending => pending = true,
                SequenceMatch::NoMatch => {}
            }
        }
        if pending {
            Resolution::Pending
        } else {
            Resolution::Unmatched
        }
    }

    /// The key a hint shows for `action`: its first default that is still bound, else its
    /// first configured key.
    #[must_use]
    pub fn key(&self, action: Action) -> Option<String> {
        let keys = self
            .registry
            .keys_for_action(action.scope().name(), &action.id());
        action
            .defaults()
            .iter()
            .find(|default| keys.contains(default))
            .or_else(|| keys.first())
            .map(|key| display_key(key))
    }
}

/// Terminals report the space bar as `' '`, while the spelling `space` parses to
/// [`KeyCode::Space`]; treat both as the same binding.
#[must_use]
pub const fn terminal_stroke(mut stroke: KeyStroke) -> KeyStroke {
    if matches!(stroke.key, KeyCode::Char(' ')) {
        stroke.key = KeyCode::Space;
    }
    stroke
}

/// A configured key spelling as a hint shows it (`shift+x` → `X`).
#[must_use]
pub fn display_key(key: &str) -> String {
    key.split_whitespace()
        .map(|stroke| {
            if let Some(letter) = stroke.strip_prefix("shift+")
                && letter.len() == 1
                && letter.chars().all(|ch| ch.is_ascii_lowercase())
            {
                return letter.to_ascii_uppercase();
            }
            match stroke {
                "escape" => "esc".to_owned(),
                "space" => "␣".to_owned(),
                "enter" => "⏎".to_owned(),
                "up" => "↑".to_owned(),
                "down" => "↓".to_owned(),
                "left" => "←".to_owned(),
                "right" => "→".to_owned(),
                other => other.replace("ctrl+", "^"),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_do_not_conflict_and_each_is_found_by_its_key() {
        let keymap = Keymap::defaults();
        for action in Action::ALL {
            assert_eq!(Action::from_id(&action.id()), Some(*action));
            for key in action.defaults() {
                let strokes: Vec<_> = key
                    .split_whitespace()
                    .map(|key| bmux_keyboard::parse_key_stroke(key).expect("key"))
                    .collect();
                assert_eq!(
                    keymap.resolve(&[action.scope()], &strokes),
                    Resolution::Action(*action),
                    "{key}"
                );
            }
        }
    }

    #[test]
    fn a_key_of_the_list_or_an_answer_hides_no_action() {
        // These scopes come before the others, so what they share would never be reached.
        for scope in [Scope::Answer, Scope::List, Scope::Detail] {
            for action in Action::ALL.iter().filter(|action| action.scope() == scope) {
                for other in Action::ALL.iter().filter(|other| {
                    matches!(other.scope(), Scope::Machine | Scope::View | Scope::Global)
                }) {
                    for key in action.defaults() {
                        assert!(
                            !other.defaults().contains(key),
                            "{key}: {action:?} {other:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_key_can_be_changed() {
        let overrides = BTreeMap::from([(
            Scope::Machine.name().to_owned(),
            BTreeMap::from([("z".to_owned(), Action::Stop.id())]),
        )]);
        let keymap = Keymap::new(overrides).expect("keymap");
        assert_eq!(keymap.key(Action::Stop).as_deref(), Some("z"));
    }
}

//! Bindable actions and their defaults.
//!
//! Every action is a [`KeymapAction`] registered in a [`KeymapRegistry`], so users rebind or
//! unbind them under `[tui.keybindings.scopes."workflows.<scope>"]` like any other bcode
//! action. Dispatch and the key hints both read the same resolved registry.

use std::collections::BTreeMap;

use bcode_keymap::{KeymapAction, KeymapError, KeymapRegistry, SequenceMatch};
use bmux_keyboard::{KeyCode, KeyStroke};

/// Input scope. Each focus resolves its own scopes first, then [`Scope::Global`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Scope {
    /// Everywhere outside text entry.
    Global,
    /// Lists: the catalog, the run list and the editor's steps.
    List,
    /// The plane: selection, folding and the camera.
    Plane,
    /// The inspector beside the plane.
    Inspector,
    /// Discover: the catalog's actions.
    Discover,
    /// A run's control actions.
    Run,
    /// The definition editor.
    Author,
    /// Text entry: the search box and form fields.
    Form,
    /// The question whether to leave unsaved changes; any other key keeps them.
    Leave,
}

impl Scope {
    /// Configuration scope name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Global => "workflows.global",
            Self::List => "workflows.list",
            Self::Plane => "workflows.plane",
            Self::Inspector => "workflows.inspector",
            Self::Discover => "workflows.discover",
            Self::Run => "workflows.run",
            Self::Author => "workflows.author",
            Self::Form => "workflows.form",
            Self::Leave => "workflows.leave",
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
    Quit => Global, "quit", "Quit", ["q", "ctrl+c"];
    Back => Global, "back", "Back / close", ["escape"];
    NextArea => Global, "next-area", "Next area", ["]"];
    PreviousArea => Global, "previous-area", "Previous area", ["["];
    Discover => Global, "discover", "Discover: the catalog", ["1"];
    Runs => Global, "runs", "Runs", ["2"];
    Author => Global, "author", "Author: the definition editor", ["3"];
    NextPane => Global, "next-pane", "Focus the next pane", ["tab"];
    PreviousPane => Global, "previous-pane", "Focus the previous pane", ["shift+tab"];
    Copy => Global, "copy", "Copy the selection's id", ["y"];

    Up => List, "up", "Previous item", ["k", "up"];
    Down => List, "down", "Next item", ["j", "down"];
    Top => List, "top", "First item", ["home", "g g"];
    Bottom => List, "bottom", "Last item", ["end", "shift+g"];
    Open => List, "open", "Open the selection", ["enter"];
    Search => List, "search", "Search", ["/"];
    FilterReadiness => List, "filter-readiness", "Cycle the readiness filter", ["f"];
    FilterSource => List, "filter-source", "Cycle the source filter", ["s"];

    SelectLeft => Plane, "select-left", "Select the node to the left", ["h", "left"];
    SelectRight => Plane, "select-right", "Select the node to the right", ["l", "right"];
    SelectUp => Plane, "select-up", "Select the node above", ["k", "up"];
    SelectDown => Plane, "select-down", "Select the node below", ["j", "down"];
    ZoomIn => Plane, "zoom-in", "Zoom in", ["+", "="];
    ZoomOut => Plane, "zoom-out", "Zoom out", ["-"];
    Overview => Plane, "overview", "Fit the whole graph", ["0"];
    FocusNode => Plane, "focus", "Zoom to the selection", ["z"];
    Fold => Plane, "fold", "Fold or unfold the selected cluster", ["space"];
    Inspect => Plane, "inspect", "Inspect the selection", ["enter"];
    Lineage => Plane, "lineage", "Dim everything outside the selection's lineage", ["t"];

    TabNext => Inspector, "tab-next", "Next inspector tab", ["l", "right"];
    TabPrevious => Inspector, "tab-previous", "Previous inspector tab", ["h", "left"];
    RowUp => Inspector, "up", "Previous row", ["k", "up"];
    RowDown => Inspector, "down", "Next row", ["j", "down"];
    Activate => Inspector, "activate", "Run the selected row's action", ["enter"];

    Launch => Discover, "launch", "Start a run…", ["r"];
    Edit => Discover, "edit", "Edit the definition", ["e"];

    Approve => Run, "approve", "Approve the selected gate, or the selected step's permission", ["a"];
    ApproveRemember => Run, "approve-remember", "Approve the selected step's permission and remember it", ["m"];
    Deny => Run, "deny", "Deny the selected gate, or the selected step's permission", ["d"];
    ProvideInput => Run, "input", "Answer the selected gate…", ["i"];
    AbortTask => Run, "abort-task", "Abort the selected task", ["x"];
    AbortRun => Run, "abort-run", "Abort the run", ["shift+x"];
    Retry => Run, "retry", "Retry the run", ["shift+r"];
    Detach => Run, "detach", "Detach the run from its session", ["shift+d"];
    OpenSession => Run, "open-session", "Open the selected step's session", ["o"];
    OpenInbox => Run, "open-inbox", "Open the inbox", ["shift+i"];

    AddStep => Author, "add-step", "Add a step", ["a"];
    RemoveStep => Author, "remove-step", "Remove the selected step", ["x", "delete"];
    EditStep => Author, "edit-step", "Edit the selected step…", ["e"];
    Unpin => Author, "unpin", "Let the layout place the selected step", ["u"];
    Save => Author, "save", "Save the definition", ["ctrl+s"];

    Submit => Form, "submit", "Submit", ["ctrl+s", "enter"];
    Cancel => Form, "cancel", "Cancel", ["escape"];
    NextField => Form, "next-field", "Next field", ["tab"];
    PreviousField => Form, "previous-field", "Previous field", ["shift+tab"];

    Discard => Leave, "discard", "Discard the unsaved changes", ["d"];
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

/// Resolved bindings for the workflow UI.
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
        Self::new(BTreeMap::new()).expect("default workflow bindings register")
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

    fn stroke(key: &str) -> KeyStroke {
        bmux_keyboard::parse_key_stroke(key).unwrap()
    }

    #[test]
    fn defaults_register_without_conflicts_and_ids_round_trip() {
        let keymap = Keymap::defaults();
        for action in Action::ALL {
            assert_eq!(Action::from_id(&action.id()), Some(*action));
        }
        assert_eq!(keymap.key(Action::Quit).as_deref(), Some("q"));
    }

    #[test]
    fn focused_scopes_win_over_global_and_sequences_resolve() {
        let keymap = Keymap::defaults();
        let list = [Scope::List, Scope::Global];
        assert_eq!(keymap.resolve(&list, &[stroke("g")]), Resolution::Pending);
        assert_eq!(
            keymap.resolve(&list, &[stroke("g"), stroke("g")]),
            Resolution::Action(Action::Top)
        );
        assert_eq!(
            keymap.resolve(
                &[Scope::Plane, Scope::Global],
                &[KeyStroke::simple(KeyCode::Char(' '))]
            ),
            Resolution::Action(Action::Fold)
        );
    }

    #[test]
    fn overrides_rebind_and_unbind() {
        let overrides = BTreeMap::from([(
            Scope::Plane.name().to_owned(),
            BTreeMap::from([
                ("ctrl+f".to_owned(), Action::Fold.id()),
                ("space".to_owned(), String::new()),
            ]),
        )]);
        let keymap = Keymap::new(overrides).unwrap();
        let scopes = [Scope::Plane, Scope::Global];
        assert_eq!(
            keymap.resolve(&scopes, &[stroke("ctrl+f")]),
            Resolution::Action(Action::Fold)
        );
        assert_eq!(
            keymap.resolve(&scopes, &[stroke("space")]),
            Resolution::Unmatched
        );
    }
}

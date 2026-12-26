//! Atlas actions and their default keys, resolved through the shared keymap registry.
//!
//! Users rebind them under `[tui.keybindings.scopes."atlas.<scope>"]`.

use std::collections::BTreeMap;

use bcode_keymap::{KeymapAction, KeymapError, KeymapRegistry};
use bmux_keyboard::KeyStroke;
use bmux_tui_components::plane::Heading;

/// Scope active while the composer has the keyboard.
pub const PANEL_SCOPE: &str = "atlas.panel";
/// Scope active while the dock (a pending permission or question) has the keyboard.
pub const DOCK_SCOPE: &str = "atlas.dock";
/// Scope of plane navigation chords, checked before the composer's.
///
/// Only keys bound here leave the composer. An unmodified character still types into a non-empty composer, and a
/// focused dock keeps the key for [`Action::Parent`].
pub const PLANE_SCOPE: &str = "atlas.plane";
/// Prefix of every Atlas scope.
pub const SCOPE_PREFIX: &str = "atlas.";

/// What a key does in Atlas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Leave Atlas.
    Quit,
    /// Clear the composer, or cancel the running turn when it is empty.
    Interrupt,
    /// Insert a line break into the composer.
    Newline,
    /// Scroll the transcript one page up.
    PageUp,
    /// Scroll the transcript one page down.
    PageDown,
    /// Jump to the start of the loaded transcript.
    Top,
    /// Jump to the tail and follow it.
    Bottom,
    /// Expand or collapse every tool call.
    ToggleTools,
    /// Move the keyboard between the composer and the dock.
    SwitchFocus,
    /// Approve the pending permission once.
    Approve,
    /// Approve the pending permission and remember it.
    ApproveAlways,
    /// Deny the pending permission.
    Deny,
    /// Highlight the previous choice.
    ChoicePrevious,
    /// Highlight the next choice.
    ChoiceNext,
    /// Select the highlighted choice.
    ChoiceToggle,
    /// Send the answer.
    Submit,
    /// Dismiss the pending question.
    Dismiss,
    /// Type an answer in the composer.
    TypeAnswer,
    /// Leave the optional question blank.
    Skip,
    /// Select the nearest panel toward a heading.
    Navigate(Heading),
    /// Zoom in around the selection.
    ZoomIn,
    /// Zoom out around the selection.
    ZoomOut,
    /// Fit every session in view.
    FitAll,
    /// Fly to the selection and open it.
    Snap,
    /// Open the parent (Esc), recursively; at the top, its zone, then everything.
    Parent,
    /// Search sessions and fly to one.
    Search,
    /// The view settings.
    Settings,
    /// Copy the transcript selection, or else the composer's selected text.
    Copy,
    /// Copy the whole message or tool output the selection ends in (else the last one shown).
    CopyItem,
}

const ACTIONS: &[(&str, &str, Action, &str, &[&str])] = &[
    (
        "atlas.quit",
        PANEL_SCOPE,
        Action::Quit,
        "Quit Atlas",
        &["ctrl+d"],
    ),
    (
        "atlas.interrupt",
        PANEL_SCOPE,
        Action::Interrupt,
        "Clear the composer, or cancel the running turn",
        &["ctrl+c"],
    ),
    (
        "atlas.composer.newline",
        PANEL_SCOPE,
        Action::Newline,
        "Insert a line break",
        &["ctrl+j"],
    ),
    (
        "atlas.transcript.pageUp",
        PANEL_SCOPE,
        Action::PageUp,
        "Scroll up a page",
        &["pageup"],
    ),
    (
        "atlas.transcript.pageDown",
        PANEL_SCOPE,
        Action::PageDown,
        "Scroll down a page",
        &["pagedown"],
    ),
    (
        "atlas.transcript.top",
        PANEL_SCOPE,
        Action::Top,
        "Jump to the top",
        &["ctrl+home"],
    ),
    (
        "atlas.transcript.bottom",
        PANEL_SCOPE,
        Action::Bottom,
        "Jump to the latest and follow it",
        &["ctrl+end"],
    ),
    (
        "atlas.transcript.toggleTools",
        PANEL_SCOPE,
        Action::ToggleTools,
        "Expand or collapse tool calls",
        &["ctrl+o"],
    ),
    (
        "atlas.dock.focus",
        PANEL_SCOPE,
        Action::SwitchFocus,
        "Answer the pending request",
        &["tab"],
    ),
    (
        "atlas.quit",
        DOCK_SCOPE,
        Action::Quit,
        "Quit Atlas",
        &["ctrl+d"],
    ),
    (
        "atlas.interrupt",
        DOCK_SCOPE,
        Action::Interrupt,
        "Cancel the running turn",
        &["ctrl+c"],
    ),
    (
        "atlas.dock.focus",
        DOCK_SCOPE,
        Action::SwitchFocus,
        "Back to the composer",
        &["tab", "esc"],
    ),
    (
        "atlas.dock.approve",
        DOCK_SCOPE,
        Action::Approve,
        "Approve once",
        &["y"],
    ),
    (
        "atlas.dock.approveAlways",
        DOCK_SCOPE,
        Action::ApproveAlways,
        "Approve and remember",
        &["a"],
    ),
    ("atlas.dock.deny", DOCK_SCOPE, Action::Deny, "Deny", &["n"]),
    (
        "atlas.dock.previous",
        DOCK_SCOPE,
        Action::ChoicePrevious,
        "Previous choice",
        &["up", "k"],
    ),
    (
        "atlas.dock.next",
        DOCK_SCOPE,
        Action::ChoiceNext,
        "Next choice",
        &["down", "j"],
    ),
    (
        "atlas.dock.toggle",
        DOCK_SCOPE,
        Action::ChoiceToggle,
        "Select the choice",
        &["space"],
    ),
    (
        "atlas.dock.submit",
        DOCK_SCOPE,
        Action::Submit,
        "Send the answer",
        &["enter"],
    ),
    (
        "atlas.dock.dismiss",
        DOCK_SCOPE,
        Action::Dismiss,
        "Dismiss the question",
        &["d"],
    ),
    (
        "atlas.dock.type",
        DOCK_SCOPE,
        Action::TypeAnswer,
        "Type an answer",
        &["c"],
    ),
    (
        "atlas.dock.skip",
        DOCK_SCOPE,
        Action::Skip,
        "Leave an optional question blank",
        &["s"],
    ),
    (
        "atlas.transcript.pageUp",
        DOCK_SCOPE,
        Action::PageUp,
        "Scroll up a page",
        &["pageup"],
    ),
    (
        "atlas.transcript.pageDown",
        DOCK_SCOPE,
        Action::PageDown,
        "Scroll down a page",
        &["pagedown"],
    ),
    (
        "atlas.quit",
        PLANE_SCOPE,
        Action::Quit,
        "Quit Atlas",
        &["ctrl+d"],
    ),
    (
        "atlas.plane.left",
        PLANE_SCOPE,
        Action::Navigate(Heading::Left),
        "Select the panel to the left",
        &["alt+left"],
    ),
    (
        "atlas.plane.right",
        PLANE_SCOPE,
        Action::Navigate(Heading::Right),
        "Select the panel to the right",
        &["alt+right"],
    ),
    (
        "atlas.plane.up",
        PLANE_SCOPE,
        Action::Navigate(Heading::Up),
        "Select the panel above",
        &["alt+up"],
    ),
    (
        "atlas.plane.down",
        PLANE_SCOPE,
        Action::Navigate(Heading::Down),
        "Select the panel below",
        &["alt+down"],
    ),
    (
        "atlas.plane.zoomIn",
        PLANE_SCOPE,
        Action::ZoomIn,
        "Zoom in",
        &["alt+="],
    ),
    (
        "atlas.plane.zoomOut",
        PLANE_SCOPE,
        Action::ZoomOut,
        "Zoom out",
        &["alt+-"],
    ),
    (
        "atlas.plane.fit",
        PLANE_SCOPE,
        Action::FitAll,
        "Fit everything",
        &["alt+0"],
    ),
    (
        "atlas.plane.snap",
        PLANE_SCOPE,
        Action::Snap,
        "Fly to the selection and open it",
        &["alt+enter"],
    ),
    (
        "atlas.plane.parent",
        PLANE_SCOPE,
        Action::Parent,
        "Open the parent",
        &["esc"],
    ),
    (
        "atlas.plane.search",
        PLANE_SCOPE,
        Action::Search,
        "Search sessions",
        &["/", "alt+/"],
    ),
    (
        "atlas.plane.settings",
        PLANE_SCOPE,
        Action::Settings,
        "View settings",
        &["alt+v"],
    ),
    (
        "atlas.copy",
        PLANE_SCOPE,
        Action::Copy,
        "Copy the selected text",
        &["alt+c"],
    ),
    (
        "atlas.copy-item",
        PLANE_SCOPE,
        Action::CopyItem,
        "Copy the whole message or tool output",
        &["alt+y"],
    ),
];

/// The Atlas keymap: the shared registry plus the mapping of its action ids to [`Action`]s.
#[derive(Debug, Clone)]
pub struct AtlasKeymap {
    registry: KeymapRegistry,
}

impl AtlasKeymap {
    /// The defaults with `overrides` (scope → key → action id) applied.
    ///
    /// Overriding an action replaces all its default keys in that scope, and an empty action id
    /// unbinds a key. An action the scope does not have, and a sequence of several keys, are
    /// accepted but never fire.
    ///
    /// # Errors
    /// * A malformed key or conflicting override.
    pub fn new(overrides: BTreeMap<String, BTreeMap<String, String>>) -> Result<Self, KeymapError> {
        let mut registry = KeymapRegistry::default();
        registry.replace(
            ACTIONS
                .iter()
                .map(|(id, scope, _, description, keys)| KeymapAction {
                    id: (*id).to_owned(),
                    scope: (*scope).to_owned(),
                    description: (*description).to_owned(),
                    defaults: keys.iter().map(|key| (*key).to_owned()).collect(),
                }),
            overrides,
        )?;
        Ok(Self { registry })
    }

    /// The action `stroke` triggers in `scope`.
    #[must_use]
    pub fn action(&self, scope: &str, stroke: KeyStroke) -> Option<Action> {
        let id = self.registry.action_for_key(scope, stroke)?;
        ACTIONS
            .iter()
            .find(|(action_id, action_scope, ..)| *action_id == id && *action_scope == scope)
            .map(|(_, _, action, ..)| *action)
    }

    /// The first key bound to action `id` in `scope`, for hints.
    #[must_use]
    pub fn key(&self, scope: &str, id: &str) -> Option<&str> {
        self.registry.keys_for_action(scope, id).first().copied()
    }
}

impl Default for AtlasKeymap {
    fn default() -> Self {
        Self::new(BTreeMap::new()).expect("default Atlas keymap is valid")
    }
}

/// `[tui.keybindings.scopes."atlas.*"]` from Bcode's configuration; empty when the
/// configuration cannot be loaded.
#[must_use]
pub fn configured_overrides() -> BTreeMap<String, BTreeMap<String, String>> {
    bcode_config::load_config().map_or_default(|config| {
        config
            .tui
            .keybindings
            .scopes
            .into_iter()
            .filter(|(scope, _)| scope.starts_with(SCOPE_PREFIX))
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_keyboard::{KeyCode, Modifiers};

    fn ctrl(key: char) -> KeyStroke {
        KeyStroke::with_modifiers(
            KeyCode::Char(key),
            Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            },
        )
    }

    #[test]
    fn ctrl_d_quits_from_every_scope() {
        let keymap = AtlasKeymap::default();
        assert_eq!(keymap.action(PANEL_SCOPE, ctrl('d')), Some(Action::Quit));
        assert_eq!(keymap.action(DOCK_SCOPE, ctrl('d')), Some(Action::Quit));
    }

    #[test]
    fn overrides_rebind_actions() {
        let keymap = AtlasKeymap::new(BTreeMap::from([(
            PANEL_SCOPE.to_owned(),
            BTreeMap::from([("ctrl+q".to_owned(), "atlas.quit".to_owned())]),
        )]))
        .expect("keymap");
        assert_eq!(keymap.action(PANEL_SCOPE, ctrl('q')), Some(Action::Quit));
        assert_eq!(keymap.action(PANEL_SCOPE, ctrl('d')), None);
        assert_eq!(keymap.key(PANEL_SCOPE, "atlas.quit"), Some("ctrl+q"));
    }

    #[test]
    fn plane_chords_resolve_and_rebind() {
        let alt = |key| {
            KeyStroke::with_modifiers(
                key,
                Modifiers {
                    alt: true,
                    ..Modifiers::NONE
                },
            )
        };
        let keymap = AtlasKeymap::default();
        assert_eq!(
            keymap.action(PLANE_SCOPE, alt(KeyCode::Left)),
            Some(Action::Navigate(Heading::Left))
        );
        assert_eq!(
            keymap.action(PLANE_SCOPE, alt(KeyCode::Char('0'))),
            Some(Action::FitAll)
        );
        assert_eq!(
            keymap.action(PLANE_SCOPE, KeyStroke::simple(KeyCode::Escape)),
            Some(Action::Parent)
        );
        let rebound = AtlasKeymap::new(BTreeMap::from([(
            PLANE_SCOPE.to_owned(),
            BTreeMap::from([("ctrl+g".to_owned(), "atlas.plane.fit".to_owned())]),
        )]))
        .expect("keymap");
        assert_eq!(rebound.action(PLANE_SCOPE, ctrl('g')), Some(Action::FitAll));
        assert_eq!(rebound.action(PLANE_SCOPE, alt(KeyCode::Char('0'))), None);
    }

    #[test]
    fn dock_letters_do_not_reach_the_composer_scope() {
        let keymap = AtlasKeymap::default();
        let y = KeyStroke::simple(KeyCode::Char('y'));
        assert_eq!(keymap.action(DOCK_SCOPE, y), Some(Action::Approve));
        assert_eq!(keymap.action(PANEL_SCOPE, y), None);
    }
}

//! Configured key bindings that can have no effect, and what to tell the user about them.

use std::collections::{BTreeMap, BTreeSet};

use bcode_plugin_sdk::tui::keymap::KeymapRegistry;
use bcode_tui_theme::roles::edit_distance;
use bmux_keyboard::KeyStroke;

use super::{BmuxKeyMap, PLUGIN_COMMAND_SCOPES, parse_key_sequence};

/// Most bindings one message lists.
const MAX_LISTED: usize = 10;

/// Most scopes one binding's line names.
const MAX_SCOPES: usize = 3;

/// The host scope whose screen acts on plugin actions itself instead of running commands.
const PLUGIN_ACTION_SCOPE: &str = "composer_interaction";

/// Configured key-to-action bindings by scope; an empty action unbinds the key.
pub(super) type Overrides = BTreeMap<String, BTreeMap<String, String>>;

/// Split `overrides` into those the registry accepts and a line for each one it would refuse:
/// malformed keys, and keys that repeat or shadow another one of their scope.
pub(super) fn applicable_overrides(overrides: Overrides) -> (Overrides, Vec<String>) {
    let mut issues = Vec::new();
    let mut applicable = Overrides::new();
    for (scope, bindings) in overrides {
        if scope.trim().is_empty() {
            issues.push("a scope without a name holds key bindings".to_owned());
            continue;
        }
        let mut kept: Vec<(String, Vec<KeyStroke>)> = Vec::new();
        let mut accepted = BTreeMap::new();
        for (key, action) in bindings {
            let Some(strokes) = parse_key_sequence(&key) else {
                issues.push(format!(
                    "{scope}: {key:?} is not a key, so it cannot trigger {action:?}"
                ));
                continue;
            };
            let strokes: Vec<_> = strokes.into_iter().map(KeyStroke::binding).collect();
            if let Some((other, _)) = kept.iter().find(|(_, other)| {
                other.starts_with(&strokes) || strokes.starts_with(other.as_slice())
            }) {
                issues.push(format!(
                    "{scope}: {key:?} cannot trigger {action:?}, because {other:?} is bound too"
                ));
                continue;
            }
            kept.push((key.clone(), strokes));
            accepted.insert(key, action);
        }
        applicable.insert(scope, accepted);
    }
    (applicable, issues)
}

/// A line for each entry of the former action-to-keys form, which binds nothing.
pub(super) fn unused_legacy_entries(entries: &BTreeMap<String, Vec<String>>) -> Vec<String> {
    entries
        .keys()
        .map(|action| {
            format!(
                "{action:?} is set in the old form; write key = {action:?} in the section of a \
                 scope, such as [tui.keybindings.chat]"
            )
        })
        .collect()
}

/// The name closest to a mistyped one, if one is close enough to be meant.
fn nearest<'a>(name: &str, known: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let limit = (name.chars().count() / 3).min(3);
    let typed = name.to_lowercase();
    known
        .map(|candidate| (edit_distance(&typed, &candidate.to_lowercase()), candidate))
        .filter(|(distance, _)| *distance <= limit)
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, candidate)| candidate)
}

fn suggestion(nearest: Option<&str>) -> String {
    nearest.map_or_else(String::new, |name| format!("; did you mean {name:?}?"))
}

/// Split `configured` into the bindings that `registry` can act on and a line for each other one.
/// `registry` holds every action, and `host_actions` names the host's own.
///
/// A scope that nothing here declares can belong to another program that reads the same
/// configuration, such as `git.files`. It is only refused if it looks like a mistake: its name is
/// close to a known one, or it binds an action that has its one place here.
pub(super) fn usable_overrides(
    registry: &KeymapRegistry,
    host_actions: &BTreeSet<(String, String)>,
    configured: &Overrides,
) -> (Overrides, Vec<String>) {
    let mut issues = Vec::new();
    let mut usable = Overrides::new();
    let mut scopes: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for action in registry.actions() {
        scopes
            .entry(&action.scope)
            .or_default()
            .insert(action.id.as_str());
    }
    let host_scopes: BTreeSet<&str> = host_actions
        .iter()
        .map(|(scope, _)| scope.as_str())
        .collect();
    for (scope, bindings) in configured {
        if !scopes.contains_key(scope.as_str())
            && let Some(near) = nearest(scope, scopes.keys().copied())
        {
            issues.push(format!(
                "{scope:?} is not a known scope; did you mean {near:?}?"
            ));
            continue;
        }
        let is_host = host_scopes.contains(scope.as_str());
        let mut kept = BTreeMap::new();
        for (key, action) in bindings {
            let is_sequence = key.split_whitespace().count() > 1;
            let problem = if action.is_empty() {
                (is_host && is_sequence).then(|| {
                    "cannot be unbound, because this scope takes no key sequences".to_owned()
                })
            } else if !scopes
                .get(scope.as_str())
                .is_some_and(|known| known.contains(action.as_str()))
            {
                misplaced(&scopes, scope, action)
                    .map(|reason| format!("is bound to {action:?}, which {reason}"))
            } else if is_host && is_sequence {
                // The host's own screens act on single keys.
                Some(format!(
                    "cannot trigger {action:?}, because this scope takes no key sequences"
                ))
            } else if is_host
                && scope != PLUGIN_ACTION_SCOPE
                && !PLUGIN_COMMAND_SCOPES.contains(&scope.as_str())
                && !host_actions.contains(&(scope.clone(), action.clone()))
            {
                Some(format!(
                    "cannot trigger {action:?}, because this scope runs no plugin commands"
                ))
            } else {
                None
            };
            if let Some(problem) = problem {
                issues.push(format!("{scope}: {key:?} {problem}"));
            } else {
                kept.insert(key.clone(), action.clone());
            }
        }
        usable.insert(scope.clone(), kept);
    }
    (usable, issues)
}

/// Why `action`, which `scope` does not have, cannot work there; `None` if `scope` may belong to
/// another program.
fn misplaced(scopes: &BTreeMap<&str, BTreeSet<&str>>, scope: &str, action: &str) -> Option<String> {
    let known = scopes.get(scope);
    let elsewhere: Vec<&str> = scopes
        .iter()
        .filter(|(_, known)| known.contains(action))
        .map(|(scope, _)| *scope)
        .collect();
    if known.is_none() && elsewhere.len() != 1 {
        return None;
    }
    Some(if elsewhere.is_empty() {
        format!(
            "is no action of Bcode or an enabled plugin{}",
            suggestion(nearest(action, known.into_iter().flatten().copied()))
        )
    } else {
        let more = if elsewhere.len() > MAX_SCOPES {
            " and others"
        } else {
            ""
        };
        let places = elsewhere[..elsewhere.len().min(MAX_SCOPES)].join(", ");
        format!("only works in {places}{more}")
    })
}

impl BmuxKeyMap {
    /// One line for each configured binding that was left out because it can have no effect. Only
    /// complete once the enabled plugins are integrated, because their actions can be bound too.
    #[must_use]
    pub fn binding_issues(&self) -> Vec<String> {
        [self.rejected.as_slice(), self.unusable.as_slice()].concat()
    }

    /// The message about bindings without effect and a keymap that failed as a whole.
    #[must_use]
    pub fn binding_issues_message(&self) -> Option<String> {
        use std::fmt::Write as _;
        if let Some(error) = self.error() {
            return Some(format!("No key bindings work: {error}"));
        }
        let issues = self.binding_issues();
        if issues.is_empty() {
            return None;
        }
        let mut message =
            "These key bindings in your configuration cannot work and were left out:".to_owned();
        for issue in issues.iter().take(MAX_LISTED) {
            let _ = write!(message, "\n* {issue}");
        }
        if issues.len() > MAX_LISTED {
            let _ = write!(message, "\n* and {} more", issues.len() - MAX_LISTED);
        }
        Some(message)
    }
}

#[cfg(test)]
mod tests {
    use bcode_plugin_sdk::tui::keymap::KeymapAction;

    use super::*;

    /// The keymap for `toml` with a plugin that declares `vox.toggle` in each of `scopes`.
    fn keymap_with(toml: &str, scopes: &[&str]) -> BmuxKeyMap {
        let config: bcode_config::TuiConfig = toml::from_str(toml).unwrap();
        let mut keymap = BmuxKeyMap::from_config(&config);
        keymap.integrate_contributors(Ok(scopes
            .iter()
            .map(|scope| KeymapAction {
                id: "vox.toggle".into(),
                scope: (*scope).into(),
                description: "Vox: toggle".into(),
                defaults: Vec::new(),
            })
            .collect()));
        assert_eq!(keymap.error(), None);
        keymap
    }

    fn issues(toml: &str) -> Vec<String> {
        keymap_with(toml, &["chat"]).binding_issues()
    }

    #[test]
    fn a_reported_binding_takes_no_key_from_anything_else() {
        use bcode_tui_components::session_ui::bindings::{SessionKeyBinding, SessionKeyBindings};
        let configured = keymap_with(
            r#"
            [keybindings.chat]
            "ctrl+d" = "app.exti"
            "g g" = "vox.toggle"
            "z z" = "app.interrupt"
            "y" = "tui.permission.approve"
            "#,
            &["chat"],
        );
        assert_eq!(configured.binding_issues().len(), 4);
        let default = keymap_with("", &["chat"]);
        for key in ["ctrl+d", "escape", "g", "z", "y"] {
            let stroke = bmux_keyboard::parse_key_stroke(key).unwrap();
            assert_eq!(
                configured.binding_for_key(super::super::BmuxScope::Chat, stroke),
                default.binding_for_key(super::super::BmuxScope::Chat, stroke),
                "{key}"
            );
            assert!(!configured.registry().is_overridden_key("chat", stroke));
        }
        for key in ["g", "z", "y"] {
            let stroke = bmux_keyboard::parse_key_stroke(key).unwrap();
            assert!(
                matches!(configured.resolve(stroke), SessionKeyBinding::Literal(_)),
                "{key} can be typed"
            );
        }
    }

    #[test]
    fn a_plugin_action_is_reported_in_a_host_scope_that_runs_no_plugin_commands() {
        let scopes = ["setup", "slash_palette", "composer_interaction"];
        let toml = scopes
            .map(|scope| format!("[keybindings.scopes.{scope}]\n'ctrl+r' = 'vox.toggle'"))
            .join("\n");
        let keymap = keymap_with(&toml, &scopes);
        assert_eq!(
            keymap.binding_issues(),
            [
                "setup: \"ctrl+r\" cannot trigger \"vox.toggle\", because this scope runs no \
              plugin commands"
            ]
        );
        let stroke = bmux_keyboard::parse_key_stroke("ctrl+r").unwrap();
        assert_eq!(
            scopes.map(|scope| keymap.contributed_action(scope, stroke)),
            [None, Some("vox.toggle"), None]
        );
    }

    #[test]
    fn every_scope_for_plugin_commands_is_one_of_the_host() {
        let keymap = keymap_with("", &[]);
        let known: BTreeSet<&str> = keymap
            .host_actions
            .iter()
            .map(|(scope, _)| scope.as_str())
            .collect();
        for scope in PLUGIN_COMMAND_SCOPES {
            assert!(known.contains(scope), "{scope}");
        }
    }

    #[test]
    fn working_and_removed_bindings_are_no_issue() {
        let none: [&str; 0] = [];
        assert_eq!(issues(""), none);
        assert_eq!(
            issues(
                r#"
                [keybindings.chat]
                "ctrl+r" = "vox.toggle"
                "alt+x" = "tui.diff_viewer.layout_cycle"
                "alt+z" = "tui.input.submit"
                "ctrl+d" = ""
                "ctrl+p" = "none"
                "ctrl+y" = "unbind"
                [keybindings.scopes.theme_picker]
                "ctrl+n" = "tui.control.down"
                [keybindings.scopes."git.files"]
                "x" = "bcode.git.files.discard"
                "g g" = "tui.control.up"
                "#
            ),
            none
        );
    }

    #[test]
    fn an_unknown_action_is_named_with_its_nearest() {
        assert_eq!(
            issues("[keybindings.chat]\n'ctrl+r' = 'vox.togle'\n'alt+x' = 'something.else'"),
            [
                "chat: \"alt+x\" is bound to \"something.else\", which is no action of Bcode or \
                 an enabled plugin",
                "chat: \"ctrl+r\" is bound to \"vox.togle\", which is no action of Bcode or an \
                 enabled plugin; did you mean \"vox.toggle\"?",
            ]
        );
    }

    #[test]
    fn an_action_of_another_scope_is_named_with_that_scope() {
        assert_eq!(
            issues("[keybindings.permission]\n'v' = 'vox.toggle'"),
            ["permission: \"v\" is bound to \"vox.toggle\", which only works in chat"]
        );
        assert_eq!(
            issues("[keybindings.scopes.elsewhere]\n'v' = 'app.exit'"),
            ["elsewhere: \"v\" is bound to \"app.exit\", which only works in chat"]
        );
    }

    #[test]
    fn a_mistyped_scope_is_named_once_with_its_nearest() {
        assert_eq!(
            issues("[keybindings.scopes.monitr]\n'v' = 'tui.monitor.pin'\n'w' = 'x.y'"),
            ["\"monitr\" is not a known scope; did you mean \"monitor\"?"]
        );
    }

    #[test]
    fn impossible_keys_are_named_and_the_first_of_two_equal_ones_works() {
        assert_eq!(
            issues(
                r#"
                [keybindings]
                "app.exit" = ["ctrl+q"]
                [keybindings.chat]
                "Ctrl+R" = "vox.toggle"
                "ctrl+r" = "app.exit"
                "ctrl+nope" = "vox.toggle"
                "g g" = "vox.toggle"
                "x x" = "none"
                "#
            ),
            [
                "chat: \"ctrl+nope\" is not a key, so it cannot trigger \"vox.toggle\"",
                "chat: \"ctrl+r\" cannot trigger \"app.exit\", because \"Ctrl+R\" is bound too",
                "\"app.exit\" is set in the old form; write key = \"app.exit\" in the section of \
                 a scope, such as [tui.keybindings.chat]",
                "chat: \"g g\" cannot trigger \"vox.toggle\", because this scope takes no key \
                 sequences",
                "chat: \"x x\" cannot be unbound, because this scope takes no key sequences",
            ]
        );
    }

    #[test]
    fn a_message_lists_a_bounded_number_of_bindings() {
        let mut config = bcode_config::TuiConfig::default();
        for letter in 'a'..='z' {
            config
                .keybindings
                .chat
                .insert(format!("ctrl+alt+{letter}"), "no.such.action".into());
        }
        let message = BmuxKeyMap::from_config(&config)
            .binding_issues_message()
            .unwrap();
        assert_eq!(message.lines().count(), MAX_LISTED + 2);
        assert!(message.ends_with("and 16 more"));
    }
}

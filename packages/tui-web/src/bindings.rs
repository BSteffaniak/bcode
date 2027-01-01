//! Explicit browser keymap policy admitted through the shared native binding seam.
use bcode_tui_components::session_ui::{
    bindings::{SessionKeyBinding, SessionKeyBindings, apply_editor_binding},
    composer_policy,
};
use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_tui_components::text_input::{TextInputControl, TextInputState};
use bmux_web_renderer::input::BrowserInput;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

use crate::input_context::InputOwner;
use crate::policy::{BrowserResolvedBinding, BrowserStroke};
use bcode_tui_components::permission::decision::PermissionAction as Action;

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Command {
    Submit,
    SubmitFollowUp,
    Newline,
    PageUp,
    PageDown,
    Top,
    Latest,
    LineUp,
    LineDown,
    Copy,
    ClearSelection,
    CancelTurn,
    FocusInteraction,
    CycleAgent,
    CycleEffort,
    RenameSession,
    PermissionApprove,
    PermissionDeny,
    SelectUp,
    SelectDown,
    SelectConfirm,
    SelectCancel,
    Ignore,
}

/// Resolution of one key in the chat scope, distinguishing unsupported host actions from explicit
/// `Ignored` bindings so the surface can show a short hint instead of dropping them silently.
pub enum ChatKeyResolution {
    Command(Command),
    UnsupportedHost(String),
    None,
}

pub struct Bindings {
    pub effective: crate::policy::PolicyBindings,
    overrides: BTreeMap<String, Command>,
}
impl Bindings {
    pub fn new() -> Self {
        Self {
            effective: crate::policy::PolicyBindings::default(),
            overrides: BTreeMap::new(),
        }
    }
    pub fn configure(&mut self, json: &str) -> Result<(), &'static str> {
        if json.len() > 16 * 1024 {
            return Err("keymap too large");
        }
        let overrides: BTreeMap<String, Command> =
            serde_json::from_str(json).map_err(|_| "invalid keymap")?;
        if overrides.len() > 128 || overrides.keys().any(|key| key.len() > 64) {
            return Err("keymap too large");
        }
        self.overrides = overrides;
        Ok(())
    }
    pub fn resolve_chat(&self, key: KeyStroke) -> ChatKeyResolution {
        if self.effective.policy.is_some() {
            return match self.effective.resolve("chat", key) {
                Some(BrowserResolvedBinding::Host { action }) => host_command(&action).map_or(
                    ChatKeyResolution::UnsupportedHost(action),
                    ChatKeyResolution::Command,
                ),
                Some(BrowserResolvedBinding::Ignored) => {
                    ChatKeyResolution::Command(Command::Ignore)
                }
                _ => ChatKeyResolution::None,
            };
        }
        unconfigured_command(&self.overrides, key)
            .map_or(ChatKeyResolution::None, ChatKeyResolution::Command)
    }
    pub fn command(&self, key: KeyStroke) -> Option<Command> {
        match self.resolve_chat(key) {
            ChatKeyResolution::Command(command) => Some(command),
            ChatKeyResolution::UnsupportedHost(_) => Some(Command::Ignore),
            ChatKeyResolution::None => None,
        }
    }
    /// The keys to take from the browser under the effective keymap.
    pub fn captured(&self) -> CapturedKeys {
        let unsupported_chat = self.effective.policy.as_ref().map_or_default(|policy| {
            policy
                .bindings
                .iter()
                .filter(|binding| {
                    binding.scope == "chat"
                        && binding.chord.len() == 1
                        && matches!(
                            &binding.binding,
                            BrowserResolvedBinding::Host { action }
                                if host_command(action).is_none()
                        )
                })
                .filter_map(|binding| binding.chord.first())
                .filter(|stroke| !is_browser_reserved_shortcut(stroke))
                .cloned()
                .collect()
        });
        CapturedKeys {
            bound: self.effective.policy.as_ref().map(|policy| {
                policy
                    .bindings
                    .iter()
                    .filter(|binding| supported(&binding.scope, &binding.binding))
                    .flat_map(|binding| {
                        binding
                            .chord
                            .iter()
                            .map(|stroke| (binding.scope.clone(), stroke.clone()))
                    })
                    .collect()
            }),
            unsupported_chat,
            overrides: self.overrides.clone(),
        }
    }
    pub fn permission_action(&self, key: KeyStroke) -> Action {
        if self.effective.policy.is_some() {
            return match self.effective.resolve("permission", key) {
                Some(BrowserResolvedBinding::Host { action }) => {
                    host_permission_action(&action).unwrap_or(Action::Other)
                }
                _ => Action::Other,
            };
        }
        match self.overrides.get(&key_name(key)) {
            Some(Command::PermissionApprove) => Action::PermissionApprove,
            Some(Command::PermissionDeny) => Action::PermissionDeny,
            Some(Command::SelectUp) => Action::SelectUp,
            Some(Command::SelectDown) => Action::SelectDown,
            Some(Command::SelectConfirm) => Action::SelectConfirm,
            Some(Command::SelectCancel) => Action::SelectCancel,
            _ => Action::Other,
        }
    }
    pub fn edit(&self, state: &mut TextInputState, key: KeyStroke) {
        let binding = self.resolve(key);
        match binding {
            SessionKeyBinding::Literal(key) => {
                TextInputControl::new(&composer_policy())
                    .handle_key_with_history_action(state, key, None);
            }
            SessionKeyBinding::Selection(motion) => {
                state
                    .buffer_mut()
                    .move_cursor_with_selection(motion, bmux_text_edit::SelectionMode::Extend);
            }
            binding => {
                apply_editor_binding(state, binding);
            }
        }
    }
}
impl SessionKeyBindings for Bindings {
    fn resolve(&self, key: KeyStroke) -> SessionKeyBinding {
        if self.effective.policy.is_some() {
            return self
                .effective
                .resolve("chat", key)
                .map_or(SessionKeyBinding::Ignored, |binding| binding.session());
        }
        if self.command(key).is_some() {
            return SessionKeyBinding::Host;
        }
        // The real native editor handles visual movement/selection/history. Admit
        // only keys recognized by its effective policy, never arbitrary shortcuts.
        let policy = composer_policy();
        if policy.keyboard.keymap.command_for_key(key).is_some() || key.modifiers.shift {
            SessionKeyBinding::Literal(key)
        } else {
            SessionKeyBinding::Ignored
        }
    }
}

/// The keys Bcode takes from the browser. Every other combination keeps its meaning in a page:
/// paste, copy, reload, the address bar.
#[derive(Default)]
pub struct CapturedKeys {
    /// Scope and stroke of every binding the browser surface supports; `None` without a policy.
    bound: Option<BTreeSet<(String, BrowserStroke)>>,
    /// Non-browser-reserved chat-scope host bindings that have no browser equivalent, captured
    /// only while the composer owns input so the surface can show a short hint instead of being silent.
    unsupported_chat: BTreeSet<BrowserStroke>,
    overrides: BTreeMap<String, Command>,
}
impl CapturedKeys {
    /// [`Self::captures`] of a bridge key event; anything else stays with the browser.
    pub fn captures_event(&self, json: &str, owner: &InputOwner) -> bool {
        BrowserInput::decode(json, 1024)
            .and_then(|input| input.normalize(0, |_, _| None))
            .is_ok_and(|input| {
                matches!(input.events.as_slice(),
                    [bmux_tui::event::Event::Key(key)] if self.captures(*key, owner))
            })
    }

    /// Whether `key` is taken from the browser while `owner` receives the input.
    pub fn captures(&self, key: KeyStroke, owner: &InputOwner) -> bool {
        // The browser would edit its hidden input element with these, whatever the modifiers, and
        // the bridge would read that as a plain key: Ctrl+Enter must not become a submission.
        if matches!(
            key.key,
            KeyCode::Enter | KeyCode::Backspace | KeyCode::Delete
        ) {
            return true;
        }
        let modifiers = key.modifiers;
        if !modifiers.ctrl
            && !modifiers.alt
            && !modifiers.super_key
            && matches!(
                key.key,
                KeyCode::Tab
                    | KeyCode::Escape
                    | KeyCode::Up
                    | KeyCode::Down
                    | KeyCode::Left
                    | KeyCode::Right
                    | KeyCode::Home
                    | KeyCode::End
                    | KeyCode::PageUp
                    | KeyCode::PageDown
            )
        {
            return true;
        }
        let Some(bound) = &self.bound else {
            return unconfigured_command(&self.overrides, key).map_or_else(
                || {
                    composer_policy()
                        .keyboard
                        .keymap
                        .command_for_key(key)
                        .is_some()
                },
                |command| !matches!(command, Command::Ignore),
            );
        };
        let stroke = BrowserStroke::from_key(key);
        if matches!(owner, InputOwner::Composer) && self.unsupported_chat.contains(&stroke) {
            return true;
        }
        let scopes: &[&str] = match owner {
            InputOwner::Composer => &["chat"],
            // Editing keys do nothing in the dialog, but they are still pressed as it appears:
            // Alt+Left must not leave the page then.
            InputOwner::Permission { .. } => &["permission", "chat"],
            // The chat keymap can move the focus to the question.
            InputOwner::Question { .. } => &["question", "question.text", "chat"],
        };
        scopes
            .iter()
            .any(|scope| bound.contains(&((*scope).to_owned(), stroke.clone())))
    }
}

/// Browser shortcuts that an unsupported terminal-only binding must never steal from the page.
fn is_browser_reserved_shortcut(stroke: &BrowserStroke) -> bool {
    let key = stroke.key.as_str();
    let ctrl_or_meta = stroke.ctrl || stroke.meta;
    if key.len() >= 2 && key.starts_with('F') && key[1..].bytes().all(|byte| byte.is_ascii_digit())
    {
        return true;
    }
    if key.eq_ignore_ascii_case("Insert") && (stroke.shift || stroke.ctrl) {
        return true;
    }
    if stroke.alt && !ctrl_or_meta && matches!(key, "ArrowLeft" | "ArrowRight") {
        return true;
    }
    if ctrl_or_meta && !stroke.alt {
        // In BMUX typed notation, Shift+letter produces an uppercase `key` with `shift: false`.
        let is_shifted_letter =
            stroke.shift || (key.len() == 1 && key.bytes().all(|byte| byte.is_ascii_uppercase()));
        let lower = key.to_ascii_lowercase();
        if !is_shifted_letter
            && matches!(
                lower.as_str(),
                "c" | "v"
                    | "x"
                    | "a"
                    | "z"
                    | "y"
                    | "r"
                    | "l"
                    | "t"
                    | "w"
                    | "n"
                    | "f"
                    | "p"
                    | "s"
                    | "q"
                    | "h"
                    | "j"
                    | "u"
                    | "0"
                    | "+"
                    | "-"
                    | "="
            )
        {
            return true;
        }
        if is_shifted_letter
            && matches!(
                lower.as_str(),
                "i" | "j" | "c" | "v" | "r" | "t" | "n" | "w"
            )
        {
            return true;
        }
    }
    false
}

/// Whether the browser surface does something for `binding` of `scope`.
fn supported(scope: &str, binding: &BrowserResolvedBinding) -> bool {
    match (scope, binding) {
        (_, BrowserResolvedBinding::Ignored) => false,
        ("chat", BrowserResolvedBinding::Host { action }) => host_command(action).is_some(),
        ("chat", _) => true,
        ("permission", BrowserResolvedBinding::Host { action }) => {
            host_permission_action(action).is_some()
        }
        ("question" | "question.text", BrowserResolvedBinding::Host { action }) => {
            action.starts_with("question.") || action.starts_with("tui.control.")
        }
        _ => false,
    }
}

/// The composer command of a host action; `None` when the browser has no such capability.
fn host_command(action: &str) -> Option<Command> {
    Some(match action {
        "tui.input.submitSteering" => Command::Submit,
        "tui.input.submitFollowUp" => Command::SubmitFollowUp,
        "tui.input.newline" => Command::Newline,
        "transcript.pageUp" => Command::PageUp,
        "transcript.pageDown" => Command::PageDown,
        "transcript.top" => Command::Top,
        "transcript.bottom" => Command::Latest,
        "transcript.lineUp" => Command::LineUp,
        "transcript.lineDown" => Command::LineDown,
        "tui.transcript.copySelection" => Command::Copy,
        "tui.transcript.clearSelection" => Command::ClearSelection,
        "app.interrupt" => Command::CancelTurn,
        "tui.interaction.focusActive" => Command::FocusInteraction,
        "tui.agent.cycle" => Command::CycleAgent,
        "tui.thinking.effort.cycle" => Command::CycleEffort,
        "tui.session.rename" => Command::RenameSession,
        _ => return None,
    })
}

/// Short user-facing hint when a bound key resolves to a host action that has no effect here.
#[must_use]
pub fn unsupported_action_hint(action: &str) -> String {
    match action {
        "app.command_palette" => {
            "Command palette is not available here; type / to see web commands.".to_owned()
        }
        "app.exit" => "Use the Sessions link or close this tab to leave the session.".to_owned(),
        "tui.session.search" | "tui.session.new" | "tui.session.delete" => {
            "Use the Sessions link to switch or start sessions in the browser.".to_owned()
        }
        "app.clipboard.pasteImage" | "clipboard.pasteImage" => {
            "Pasting images from the clipboard is only available in the terminal.".to_owned()
        }
        "tui.tools.expandAll" | "tui.tools.collapseAll" | "tui.tools.resetDisclosure" => {
            "Click individual tool items in the transcript to expand or collapse them here."
                .to_owned()
        }
        "tui.diff_viewer.layout_cycle" => {
            "Diff layout cycling is only available in the terminal.".to_owned()
        }
        "tui.skill.invoke" | "tui.skill.activate" | "tui.skill.deactivate" | "tui.skill.help" => {
            "Skill shortcuts are not available here; type /skill <id> instead.".to_owned()
        }
        "tui.input.historyPrevious" | "tui.input.historyNext" => {
            "Prompt history navigation is only available in the terminal.".to_owned()
        }
        "tui.markdown.focusNext"
        | "tui.markdown.focusPrevious"
        | "tui.markdown.activate"
        | "tui.markdown.copyDestination" => {
            "Click links and details directly in the transcript.".to_owned()
        }
        other => format!("Shortcut `{other}` is only available in the terminal."),
    }
}

fn host_permission_action(action: &str) -> Option<Action> {
    Some(match action {
        "app.permission.approve" => Action::PermissionApprove,
        "app.permission.deny" => Action::PermissionDeny,
        "tui.select.previous" => Action::SelectUp,
        "tui.select.next" => Action::SelectDown,
        "tui.select.confirm" => Action::SelectConfirm,
        "tui.select.cancel" => Action::SelectCancel,
        _ => return None,
    })
}

/// The command of a key while no presentation policy is installed.
fn unconfigured_command(overrides: &BTreeMap<String, Command>, key: KeyStroke) -> Option<Command> {
    if let Some(command) = overrides.get(&key_name(key)) {
        return Some(*command);
    }
    match key.key {
        KeyCode::Enter if key.modifiers.shift => Some(Command::Newline),
        KeyCode::Enter if !key.modifiers.ctrl && !key.modifiers.alt && !key.modifiers.super_key => {
            Some(Command::Submit)
        }
        KeyCode::PageUp => Some(Command::PageUp),
        KeyCode::PageDown => Some(Command::PageDown),
        KeyCode::Char('c' | 'C') if key.modifiers.ctrl && key.modifiers.shift => {
            Some(Command::Copy)
        }
        _ => None,
    }
}

fn key_name(key: KeyStroke) -> String {
    let mut result = String::new();
    if key.modifiers.ctrl {
        result.push_str("ctrl+");
    }
    if key.modifiers.alt {
        result.push_str("alt+");
    }
    if key.modifiers.shift {
        result.push_str("shift+");
    }
    if key.modifiers.super_key {
        result.push_str("meta+");
    }
    result.push_str(&match key.key {
        KeyCode::Enter => "enter".into(),
        KeyCode::PageUp => "page_up".into(),
        KeyCode::PageDown => "page_down".into(),
        KeyCode::Char(value) => value.to_lowercase().collect(),
        _ => format!("{:?}", key.key).to_lowercase(),
    });
    result
}

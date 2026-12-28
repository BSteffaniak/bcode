//! TUI keymap adapter.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use bcode_config::TuiConfig;
use bmux_keyboard::{KeyStroke, parse_key_stroke};

mod issues;

/// Scopes of the host in which a key can run a plugin's command. A plugin action that is declared
/// in another host scope is never run and is reported when it is bound, except in
/// `composer_interaction`, whose screen acts on plugin actions itself.
pub const PLUGIN_COMMAND_SCOPES: [&str; 22] = [
    "appearance_picker",
    "auth_pool_picker",
    "chat",
    "child_follow_up",
    "command_palette",
    "jobs",
    "model_switcher",
    "monitor",
    "permission",
    "session_delete",
    "session_picker",
    "session_rename",
    "session_search",
    "skill_picker",
    "slash_palette",
    "streaming_configurator",
    "thinking_dialog",
    "timeline",
    "transcript_focus",
    "visual",
    "working_directory",
    "worktree_create",
];

/// Key handling scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum BmuxScope {
    /// Chat view.
    Chat,
    /// Permission dialog.
    Permission,
    /// Session picker.
    SessionPicker,
    /// Skill picker.
    SkillPicker,
}

impl BmuxScope {
    /// Registry input context.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Permission => "permission",
            Self::SessionPicker => "session_picker",
            Self::SkillPicker => "skill_picker",
        }
    }
}

/// Actions used by the TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum BmuxAction {
    InputSubmitSteering,
    InputSubmitFollowUp,
    InputHistoryPrevious,
    InputHistoryNext,
    AppExit,
    AppInterrupt,
    ClipboardPasteImage,
    TranscriptCopySelection,
    /// Explicitly clear transcript selection without copying.
    TranscriptClearSelection,
    CommandPaletteOpen,
    SessionSearchOpen,
    AgentCycle,
    ThinkingEffortCycle,
    DiffViewerLayoutCycle,
    MarkdownFocusNext,
    MarkdownFocusPrevious,
    MarkdownActivate,
    MarkdownCopyDestination,
    /// Expand every tool in the transcript.
    ToolsExpandAll,
    /// Collapse every tool in the transcript.
    ToolsCollapseAll,
    /// Drop manual tool toggles and return to theme/configured defaults.
    ToolsResetDisclosure,
    TranscriptPageUp,
    TranscriptPageDown,
    TranscriptTop,
    TranscriptBottom,
    TranscriptLineUp,
    TranscriptLineDown,
    InteractionFocusActive,
    PermissionApprove,
    PermissionDeny,
    SelectUp,
    SelectDown,
    SelectConfirm,
    SelectCancel,
    SessionNew,
    SessionRename,
    SessionDelete,
    InputNewLine,
    EditorMoveLeft,
    EditorMoveRight,
    EditorMoveWordLeft,
    EditorMoveWordRight,
    EditorMoveStart,
    EditorMoveEnd,
    EditorSelectLeft,
    EditorSelectRight,
    EditorSelectWordLeft,
    EditorSelectWordRight,
    EditorSelectUp,
    EditorSelectDown,
    EditorDeleteBackward,
    EditorDeleteForward,
    EditorDeleteWordBackward,
    EditorDeleteWordForward,
    EditorDeleteToStart,
    EditorDeleteToEnd,
    /// Undo the most recent composer edit.
    EditorUndo,
    /// Redo the most recently undone composer edit.
    EditorRedo,
    SkillInvoke,
    SkillActivate,
    SkillDeactivate,
    SkillHelp,
}

impl BmuxAction {
    /// The transcript command-palette route a tool-disclosure action runs (`tools.*`): a key
    /// bound to the action does exactly what the palette command does. `None` for every other
    /// action.
    #[must_use]
    pub const fn tools_route(self) -> Option<&'static str> {
        match self {
            Self::ToolsExpandAll => Some("tools.expandAll"),
            Self::ToolsCollapseAll => Some("tools.collapseAll"),
            Self::ToolsResetDisclosure => Some("tools.resetDisclosure"),
            _ => None,
        }
    }

    /// Stable registry identity for this built-in action.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::InputSubmitSteering => "tui.input.submitSteering",
            Self::InputSubmitFollowUp => "tui.input.submitFollowUp",
            Self::InputHistoryPrevious => "tui.input.historyPrevious",
            Self::InputHistoryNext => "tui.input.historyNext",
            Self::AppExit => "app.exit",
            Self::AppInterrupt => "app.interrupt",
            Self::ClipboardPasteImage => "app.clipboard.pasteImage",
            Self::TranscriptCopySelection => "tui.transcript.copySelection",
            Self::TranscriptClearSelection => "tui.transcript.clearSelection",
            Self::CommandPaletteOpen => "app.command_palette",
            Self::SessionSearchOpen => "tui.session.search",
            Self::AgentCycle => "tui.agent.cycle",
            Self::ThinkingEffortCycle => "tui.thinking.effort.cycle",
            Self::DiffViewerLayoutCycle => "tui.diff_viewer.layout_cycle",
            Self::MarkdownFocusNext => "tui.markdown.focusNext",
            Self::MarkdownFocusPrevious => "tui.markdown.focusPrevious",
            Self::MarkdownActivate => "tui.markdown.activate",
            Self::MarkdownCopyDestination => "tui.markdown.copyDestination",
            Self::ToolsExpandAll => "tui.tools.expandAll",
            Self::ToolsCollapseAll => "tui.tools.collapseAll",
            Self::ToolsResetDisclosure => "tui.tools.resetDisclosure",
            Self::TranscriptPageUp => "transcript.pageUp",
            Self::TranscriptPageDown => "transcript.pageDown",
            Self::TranscriptTop => "transcript.top",
            Self::TranscriptBottom => "transcript.bottom",
            Self::TranscriptLineUp => "transcript.lineUp",
            Self::TranscriptLineDown => "transcript.lineDown",
            Self::InteractionFocusActive => "tui.interaction.focusActive",
            Self::PermissionApprove => "app.permission.approve",
            Self::PermissionDeny => "app.permission.deny",
            Self::SelectUp => "tui.select.previous",
            Self::SelectDown => "tui.select.next",
            Self::SelectConfirm => "tui.select.confirm",
            Self::SelectCancel => "tui.select.cancel",
            Self::SessionNew => "tui.session.new",
            Self::SessionRename => "tui.session.rename",
            Self::SessionDelete => "tui.session.delete",
            Self::InputNewLine => "tui.input.newline",
            Self::EditorMoveLeft => "tui.editor.moveCursorLeft",
            Self::EditorMoveRight => "tui.editor.moveCursorRight",
            Self::EditorMoveWordLeft => "tui.editor.moveCursorWordLeft",
            Self::EditorMoveWordRight => "tui.editor.moveCursorWordRight",
            Self::EditorMoveStart => "tui.editor.moveCursorStart",
            Self::EditorMoveEnd => "tui.editor.moveCursorEnd",
            Self::EditorSelectLeft => "tui.editor.selectCursorLeft",
            Self::EditorSelectRight => "tui.editor.selectCursorRight",
            Self::EditorSelectWordLeft => "tui.editor.selectCursorWordLeft",
            Self::EditorSelectWordRight => "tui.editor.selectCursorWordRight",
            Self::EditorSelectUp => "tui.editor.selectCursorUp",
            Self::EditorSelectDown => "tui.editor.selectCursorDown",
            Self::EditorDeleteBackward => "tui.editor.deleteCharBackward",
            Self::EditorDeleteForward => "tui.editor.deleteCharForward",
            Self::EditorDeleteWordBackward => "tui.editor.deleteWordBackward",
            Self::EditorDeleteWordForward => "tui.editor.deleteWordForward",
            Self::EditorDeleteToStart => "tui.editor.deleteToStart",
            Self::EditorDeleteToEnd => "tui.editor.deleteToEnd",
            Self::EditorUndo => "tui.editor.undo",
            Self::EditorRedo => "tui.editor.redo",
            Self::SkillInvoke => "tui.skill.invoke",
            Self::SkillActivate => "tui.skill.activate",
            Self::SkillDeactivate => "tui.skill.deactivate",
            Self::SkillHelp => "tui.skill.help",
        }
    }

    /// User-facing action description, independent of its shortcut.
    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::InputSubmitSteering => "Input Submit Steering",
            Self::InputSubmitFollowUp => "Input Submit Follow Up",
            Self::InputHistoryPrevious => "Input History Previous",
            Self::InputHistoryNext => "Input History Next",
            Self::AppExit => "App Exit",
            Self::AppInterrupt => "App Interrupt",
            Self::ClipboardPasteImage => "Clipboard Paste Image",
            Self::TranscriptCopySelection => "Transcript Copy Selection",
            Self::TranscriptClearSelection => "Transcript Clear Selection",
            Self::CommandPaletteOpen => "Command Palette Open",
            Self::SessionSearchOpen => "Session Search Open",
            Self::AgentCycle => "Agent Cycle",
            Self::ThinkingEffortCycle => "Thinking Effort Cycle",
            Self::DiffViewerLayoutCycle => "Diff Viewer Layout Cycle",
            Self::MarkdownFocusNext => "Markdown Focus Next",
            Self::MarkdownFocusPrevious => "Markdown Focus Previous",
            Self::MarkdownActivate => "Markdown Activate",
            Self::MarkdownCopyDestination => "Markdown Copy Destination",
            Self::ToolsExpandAll => "Expand All Tools",
            Self::ToolsCollapseAll => "Collapse All Tools",
            Self::ToolsResetDisclosure => "Reset Tool Disclosure",
            Self::TranscriptPageUp => "Transcript Page Up",
            Self::TranscriptPageDown => "Transcript Page Down",
            Self::TranscriptTop => "Transcript Top",
            Self::TranscriptBottom => "Transcript Bottom",
            Self::TranscriptLineUp => "Transcript Line Up",
            Self::TranscriptLineDown => "Transcript Line Down",
            Self::InteractionFocusActive => "Interaction Focus Active",
            Self::PermissionApprove => "Permission Approve",
            Self::PermissionDeny => "Permission Deny",
            Self::SelectUp => "Select Up",
            Self::SelectDown => "Select Down",
            Self::SelectConfirm => "Select Confirm",
            Self::SelectCancel => "Select Cancel",
            Self::SessionNew => "Session New",
            Self::SessionRename => "Session Rename",
            Self::SessionDelete => "Session Delete",
            Self::InputNewLine => "Input New Line",
            Self::EditorMoveLeft => "Editor Move Left",
            Self::EditorMoveRight => "Editor Move Right",
            Self::EditorMoveWordLeft => "Editor Move Word Left",
            Self::EditorMoveWordRight => "Editor Move Word Right",
            Self::EditorMoveStart => "Editor Move Start",
            Self::EditorMoveEnd => "Editor Move End",
            Self::EditorSelectLeft => "Editor Select Left",
            Self::EditorSelectRight => "Editor Select Right",
            Self::EditorSelectWordLeft => "Editor Select Word Left",
            Self::EditorSelectWordRight => "Editor Select Word Right",
            Self::EditorSelectUp => "Editor Select Up",
            Self::EditorSelectDown => "Editor Select Down",
            Self::EditorDeleteBackward => "Editor Delete Backward",
            Self::EditorDeleteForward => "Editor Delete Forward",
            Self::EditorDeleteWordBackward => "Editor Delete Word Backward",
            Self::EditorDeleteWordForward => "Editor Delete Word Forward",
            Self::EditorDeleteToStart => "Editor Delete To Start",
            Self::EditorDeleteToEnd => "Editor Delete To End",
            Self::EditorUndo => "Editor Undo",
            Self::EditorRedo => "Editor Redo",
            Self::SkillInvoke => "Skill Invoke",
            Self::SkillActivate => "Skill Activate",
            Self::SkillDeactivate => "Skill Deactivate",
            Self::SkillHelp => "Skill Help",
        }
    }

    fn from_id(id: &str) -> Option<Self> {
        Some(match id {
            "tui.input.submit" | "tui.input.submitSteering" => Self::InputSubmitSteering,
            "tui.input.submitFollowUp" => Self::InputSubmitFollowUp,
            "tui.input.historyPrevious" => Self::InputHistoryPrevious,
            "tui.input.historyNext" => Self::InputHistoryNext,
            "app.exit" => Self::AppExit,
            "app.interrupt" => Self::AppInterrupt,
            "app.clipboard.pasteImage" => Self::ClipboardPasteImage,
            "tui.transcript.copySelection" => Self::TranscriptCopySelection,
            "tui.transcript.clearSelection" => Self::TranscriptClearSelection,
            "app.command_palette" => Self::CommandPaletteOpen,
            "tui.session.search" => Self::SessionSearchOpen,
            "tui.agent.cycle" => Self::AgentCycle,
            "tui.thinking.effort.cycle" => Self::ThinkingEffortCycle,
            "tui.diff_viewer.layout_cycle" => Self::DiffViewerLayoutCycle,
            "tui.markdown.focusNext" => Self::MarkdownFocusNext,
            "tui.markdown.focusPrevious" => Self::MarkdownFocusPrevious,
            "tui.markdown.activate" => Self::MarkdownActivate,
            "tui.markdown.copyDestination" => Self::MarkdownCopyDestination,
            "tui.tools.expandAll" => Self::ToolsExpandAll,
            "tui.tools.collapseAll" => Self::ToolsCollapseAll,
            "tui.tools.resetDisclosure" => Self::ToolsResetDisclosure,
            "transcript.pageUp" => Self::TranscriptPageUp,
            "transcript.pageDown" => Self::TranscriptPageDown,
            "transcript.top" => Self::TranscriptTop,
            "transcript.bottom" => Self::TranscriptBottom,
            "transcript.lineUp" => Self::TranscriptLineUp,
            "transcript.lineDown" => Self::TranscriptLineDown,
            "tui.interaction.focusActive" => Self::InteractionFocusActive,
            "app.permission.approve" => Self::PermissionApprove,
            "app.permission.deny" => Self::PermissionDeny,
            "tui.select.up" | "tui.select.previous" => Self::SelectUp,
            "tui.select.down" | "tui.select.next" => Self::SelectDown,
            "tui.select.confirm" => Self::SelectConfirm,
            "tui.select.cancel" => Self::SelectCancel,
            "tui.session.new" => Self::SessionNew,
            "tui.session.rename" => Self::SessionRename,
            "tui.session.delete" => Self::SessionDelete,
            "tui.input.newLine" | "tui.input.newline" => Self::InputNewLine,
            "tui.editor.moveCursorLeft" => Self::EditorMoveLeft,
            "tui.editor.moveCursorRight" => Self::EditorMoveRight,
            "tui.editor.moveCursorWordLeft" => Self::EditorMoveWordLeft,
            "tui.editor.moveCursorWordRight" => Self::EditorMoveWordRight,
            "tui.editor.moveCursorStart" => Self::EditorMoveStart,
            "tui.editor.moveCursorEnd" => Self::EditorMoveEnd,
            "tui.editor.selectCursorLeft" => Self::EditorSelectLeft,
            "tui.editor.selectCursorRight" => Self::EditorSelectRight,
            "tui.editor.selectCursorWordLeft" => Self::EditorSelectWordLeft,
            "tui.editor.selectCursorWordRight" => Self::EditorSelectWordRight,
            "tui.editor.selectCursorUp" => Self::EditorSelectUp,
            "tui.editor.selectCursorDown" => Self::EditorSelectDown,
            "tui.editor.deleteCharBackward" => Self::EditorDeleteBackward,
            "tui.editor.deleteCharForward" => Self::EditorDeleteForward,
            "tui.editor.deleteWordBackward" => Self::EditorDeleteWordBackward,
            "tui.editor.deleteWordForward" => Self::EditorDeleteWordForward,
            "tui.editor.deleteToStart" => Self::EditorDeleteToStart,
            "tui.editor.deleteToEnd" => Self::EditorDeleteToEnd,
            "tui.editor.undo" => Self::EditorUndo,
            "tui.editor.redo" => Self::EditorRedo,
            "tui.skill.invoke" => Self::SkillInvoke,
            "tui.skill.activate" => Self::SkillActivate,
            "tui.skill.deactivate" => Self::SkillDeactivate,
            "tui.skill.help" => Self::SkillHelp,
            _ => return None,
        })
    }
}

/// Key binding activation behavior.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BmuxKeyActivation {
    /// Run the action on the first matching key stroke.
    Immediate,
    /// Run the action only after repeated taps within a bounded window.
    MultiTap {
        /// Number of taps required before the action runs.
        required_taps: u8,
        /// Time window, in milliseconds, between taps.
        window_ms: u64,
        /// Status prompt to show while waiting for more taps.
        prompt: String,
    },
}

impl BmuxKeyActivation {
    const fn immediate() -> Self {
        Self::Immediate
    }
}

/// A resolved TUI key binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BmuxKeyBinding {
    key: String,
    stroke: KeyStroke,
    action: BmuxAction,
    activation: BmuxKeyActivation,
}

impl BmuxKeyBinding {
    /// Create a key binding.
    #[must_use]
    pub const fn new(stroke: KeyStroke, action: BmuxAction, activation: BmuxKeyActivation) -> Self {
        Self {
            key: String::new(),
            stroke,
            action,
            activation,
        }
    }

    /// Return the key stroke that triggers this binding.
    #[must_use]
    pub const fn stroke(&self) -> KeyStroke {
        self.stroke
    }

    /// Return the action this binding invokes.
    #[must_use]
    pub const fn action(&self) -> BmuxAction {
        self.action
    }

    /// Return the activation behavior for this binding.
    #[must_use]
    pub const fn activation(&self) -> &BmuxKeyActivation {
        &self.activation
    }
}

/// Register host-owned dialog actions. Defaults are declarations, never dispatch fallbacks.
fn register_host_actions(
    registry: &mut bcode_plugin_sdk::tui::keymap::KeymapRegistry,
) -> Result<(), bcode_plugin_sdk::tui::keymap::KeymapError> {
    register_control_actions(registry)?;
    register_model_actions(registry)?;
    register_picker_actions(registry)?;
    register_streaming_actions(registry)?;
    register_form_editor_actions(registry)?;
    register_onboarding_actions(registry)?;
    super::transcript_v2_host::focus::register_actions(registry)?;
    register_tool_disclosure_actions(registry)?;
    Ok(())
}

/// Register the chat-scope tool-disclosure actions (`tui.tools.*`) without default keys, so a
/// user binding resolves to them; the transcript runs each as its palette route.
fn register_tool_disclosure_actions(
    registry: &mut bcode_plugin_sdk::tui::keymap::KeymapRegistry,
) -> Result<(), bcode_plugin_sdk::tui::keymap::KeymapError> {
    for action in [
        BmuxAction::ToolsExpandAll,
        BmuxAction::ToolsCollapseAll,
        BmuxAction::ToolsResetDisclosure,
    ] {
        registry.register(bcode_plugin_sdk::tui::keymap::KeymapAction {
            id: action.id().into(),
            scope: BmuxScope::Chat.id().into(),
            description: action.description().into(),
            defaults: Vec::new(),
        })?;
    }
    Ok(())
}

/// The configured overrides by scope, with action aliases and former scopes resolved.
fn configured_overrides(config: &TuiConfig) -> issues::Overrides {
    fold_legacy_picker_scopes(config.keybindings.scoped_overrides_with(|id| {
        BmuxAction::from_id(id).map_or_else(|| id.to_owned(), |action| action.id().into())
    }))
}

/// How the keys of the host's own actions trigger: as their defaults say, but at once if the
/// action has a configured key.
fn activations(
    overrides: &issues::Overrides,
) -> BTreeMap<(BmuxScope, BmuxAction), BmuxKeyActivation> {
    let mut activations = BTreeMap::new();
    for (scope, bindings) in default_bindings() {
        for binding in bindings {
            activations.insert((scope, binding.action), binding.activation);
        }
    }
    for scope in [
        BmuxScope::Chat,
        BmuxScope::Permission,
        BmuxScope::SessionPicker,
        BmuxScope::SkillPicker,
    ] {
        for id in overrides
            .get(scope.id())
            .into_iter()
            .flat_map(BTreeMap::values)
        {
            if let Some(action) = BmuxAction::from_id(id) {
                activations.insert((scope, action), BmuxKeyActivation::Immediate);
            }
        }
    }
    activations
}

fn control_defaults<'a>(scope: &str, id: &str, defaults: Vec<&'a str>) -> Option<Vec<&'a str>> {
    if scope == "composer_interaction"
        && !matches!(
            id,
            "tui.control.cancel"
                | "tui.control.submit"
                | "tui.control.up"
                | "tui.control.down"
                | "tui.control.focus_next"
        )
    {
        return None;
    }
    if id == "tui.control.toggle"
        && matches!(
            scope,
            "setup_connection"
                | "setup_settings"
                | "setup_auth"
                | "setup_auth_terminal"
                | "model_switcher"
                | "monitor"
                | "command_palette"
                | "child_follow_up"
                | "working_directory"
                | "worktree_create"
                | "session_rename"
                | "session_search"
                | "slash_palette"
        )
    {
        return None;
    }
    // Tab switches the model switcher between its list and comparison views.
    if scope == "model_switcher"
        && matches!(id, "tui.control.focus_next" | "tui.control.focus_previous")
    {
        return None;
    }
    if scope == "session_picker" && id == "tui.control.focus_next" {
        return None;
    }
    let mut defaults = defaults;
    if scope == "setup" && id == "tui.control.focus_next" {
        defaults.push("n");
    }
    if scope == "setup" && id == "tui.control.focus_previous" {
        defaults.push("p");
    }

    if matches!(scope, "onboarding" | "quick_onboarding") && id == "tui.control.cancel" {
        defaults.push("q");
    }
    if scope == "onboarding" && id == "tui.control.up" {
        defaults.push("k");
    }
    if scope == "onboarding" && id == "tui.control.down" {
        defaults.push("j");
    }

    if scope == "session_delete" && id == "tui.control.cancel" {
        defaults.extend(["n", "shift+n"]);
    }
    if scope == "session_delete" && id == "tui.control.submit" {
        defaults = vec!["y", "shift+y"];
    }

    if matches!(scope, "appearance_picker" | "timeline" | "jobs") && id == "tui.control.up" {
        defaults.push("k");
    }
    if matches!(scope, "appearance_picker" | "timeline" | "jobs") && id == "tui.control.down" {
        defaults.push("j");
    }
    if scope == "appearance_picker" && id == "tui.control.left" {
        defaults.push("h");
    }
    if scope == "appearance_picker" && id == "tui.control.right" {
        defaults.push("l");
    }
    Some(defaults)
}

/// Fold overrides configured for the former single-axis theme and profile
/// picker scopes into the appearance picker scope that replaced them.
///
/// An explicitly configured appearance scope wins outright, so a migrated
/// configuration is never mixed with stale entries; otherwise the legacy
/// scopes are merged in [`LEGACY_PICKER_SCOPES`] order. Keys are compared as
/// parsed stroke sequences, so an earlier scope's binding wins over a later
/// one for the same keys however they are spelled (`ctrl+n`, `Control+N`),
/// and over a later binding that would be a prefix conflict (`g` against
/// `g g`). Each legacy scope was valid alone, so merging them never
/// introduces a configuration error.
///
/// [`LEGACY_PICKER_SCOPES`]: super::appearance_picker::LEGACY_PICKER_SCOPES
fn fold_legacy_picker_scopes(
    mut overrides: BTreeMap<String, BTreeMap<String, String>>,
) -> BTreeMap<String, BTreeMap<String, String>> {
    use super::appearance_picker::{APPEARANCE_PICKER_SCOPE, LEGACY_PICKER_SCOPES};
    let legacy = LEGACY_PICKER_SCOPES
        .iter()
        .filter_map(|scope| overrides.remove(*scope))
        .collect::<Vec<_>>();
    if legacy.is_empty() || overrides.contains_key(APPEARANCE_PICKER_SCOPE) {
        return overrides;
    }
    let mut merged = BTreeMap::new();
    let mut claimed: Vec<Vec<KeyStroke>> = Vec::new();
    for bindings in legacy {
        let mut scope_claims = Vec::new();
        for (key, action) in bindings {
            // Unparseable keys pass through so the registry reports them.
            let Some(strokes) = parse_key_sequence(&key) else {
                merged.entry(key).or_insert(action);
                continue;
            };
            let shadowed = claimed
                .iter()
                .any(|owned| owned.starts_with(&strokes) || strokes.starts_with(owned));
            if !shadowed {
                merged.insert(key, action);
                scope_claims.push(strokes);
            }
        }
        claimed.extend(scope_claims);
    }
    overrides.insert(APPEARANCE_PICKER_SCOPE.to_owned(), merged);
    overrides
}

/// Parse a whitespace-separated key sequence as the keymap registry does.
fn parse_key_sequence(key: &str) -> Option<Vec<KeyStroke>> {
    let strokes = key
        .split_whitespace()
        .map(parse_key)
        .collect::<Option<Vec<_>>>()?;
    (!strokes.is_empty()).then_some(strokes)
}

fn register_control_actions(
    registry: &mut bcode_plugin_sdk::tui::keymap::KeymapRegistry,
) -> Result<(), bcode_plugin_sdk::tui::keymap::KeymapError> {
    use bcode_plugin_sdk::tui::keymap::KeymapAction;

    for scope in [
        "composer_interaction",
        "model_switcher",
        "auth_pool_picker",
        "worktree_picker",
        "appearance_picker",
        "timeline",
        "jobs",
        "slash_palette",
        "command_palette",
        "thinking_dialog",
        "setup",
        "onboarding",
        "quick_onboarding",
        "child_follow_up",
        "working_directory",
        "worktree_create",
        "streaming_configurator",
        "monitor",
        "visual",
        "session_rename",
        "session_delete",
        "session_search",
        "setup_connection",
        "setup_settings",
        "setup_auth",
        "setup_auth_terminal",
        "setup_device_login",
    ] {
        for (id, description, defaults) in [
            ("tui.control.cancel", "Cancel", vec!["escape"]),
            ("tui.control.submit", "Confirm", vec!["enter"]),
            ("tui.control.up", "Previous item", vec!["up"]),
            ("tui.control.down", "Next item", vec!["down"]),
            ("tui.control.left", "Previous value", vec!["left"]),
            ("tui.control.right", "Next value", vec!["right"]),
            ("tui.control.focus_next", "Next field", vec!["tab"]),
            (
                "tui.control.focus_previous",
                "Previous field",
                vec!["shift+tab"],
            ),
            ("tui.control.toggle", "Toggle", vec!["space"]),
            ("tui.control.page_up", "Previous page", vec!["pageup"]),
            ("tui.control.page_down", "Next page", vec!["pagedown"]),
            ("tui.control.home", "First item", vec!["home"]),
            ("tui.control.end", "Last item", vec!["end"]),
        ] {
            let Some(defaults) = control_defaults(scope, id, defaults) else {
                continue;
            };
            registry.register(KeymapAction {
                id: id.into(),
                scope: scope.into(),
                description: description.into(),
                defaults: defaults.into_iter().map(str::to_owned).collect(),
            })?;
        }
    }

    for (id, description, key) in [
        ("tui.timeline.milestones", "Read milestones", "m"),
        ("tui.timeline.prompts", "Show user prompts", "p"),
        ("tui.timeline.nextMilestonePage", "Next milestone page", "n"),
    ] {
        registry.register(KeymapAction {
            id: id.into(),
            scope: "timeline".into(),
            description: description.into(),
            defaults: vec![key.into()],
        })?;
    }
    for (id, description, key) in [
        ("tui.jobs.stop", "Stop the selected background job", "s"),
        (
            "tui.jobs.leaveRunning",
            "Let the turn end while the selected job runs on",
            "l",
        ),
    ] {
        registry.register(KeymapAction {
            id: id.into(),
            scope: "jobs".into(),
            description: description.into(),
            defaults: vec![key.into()],
        })?;
    }
    Ok(())
}
fn register_model_actions(
    registry: &mut bcode_plugin_sdk::tui::keymap::KeymapRegistry,
) -> Result<(), bcode_plugin_sdk::tui::keymap::KeymapError> {
    use bcode_plugin_sdk::tui::keymap::KeymapAction;
    for (id, description, defaults) in [
        (
            "tui.model.favorite",
            "Add or remove the selected model from favorites",
            vec!["ctrl+f"],
        ),
        (
            "tui.model.remember",
            "Open Bcode with the selected model from now on, or no longer",
            vec!["f3"],
        ),
        (
            "tui.model.compare",
            "Switch between the grouped list and the comparison table",
            vec!["tab"],
        ),
        (
            "tui.model.sort",
            "Sort the comparison by the next column",
            vec!["ctrl+s"],
        ),
        (
            "tui.model.reverseSort",
            "Reverse the comparison sort",
            vec!["ctrl+r"],
        ),
        (
            "tui.model.setup",
            "Set up or sign in to native tools",
            vec!["f2"],
        ),
    ] {
        registry.register(KeymapAction {
            id: id.into(),
            scope: "model_switcher".into(),
            description: description.into(),
            defaults: defaults.into_iter().map(str::to_owned).collect(),
        })?;
    }

    Ok(())
}

fn register_monitor_keys(
    registry: &mut bcode_plugin_sdk::tui::keymap::KeymapRegistry,
) -> Result<(), bcode_plugin_sdk::tui::keymap::KeymapError> {
    use bcode_plugin_sdk::tui::keymap::KeymapAction;
    for number in 1..=9 {
        registry.register(KeymapAction {
            id: format!("tui.monitor.group{number}"),
            scope: "monitor".into(),
            description: format!("Toggle monitor group {number}"),
            defaults: vec![number.to_string()],
        })?;
    }

    for (scope, id, description, defaults) in [
        (
            "monitor",
            "tui.monitor.pin",
            "Pin or unpin monitor",
            vec!["p"],
        ),
        ("monitor", "tui.monitor.search", "Search monitor", vec!["/"]),
        (
            "monitor",
            "tui.monitor.backspace",
            "Delete search character",
            vec!["backspace"],
        ),
        ("monitor", "tui.monitor.tree", "Toggle tree view", vec!["t"]),
        (
            "monitor",
            "tui.monitor.filter",
            "Cycle monitor filter",
            vec!["c"],
        ),
        (
            "monitor",
            "tui.monitor.expand",
            "Toggle expanded monitor",
            vec!["e"],
        ),
        (
            "monitor",
            "tui.monitor.peek",
            "Preview selected session",
            vec!["space"],
        ),
        (
            "monitor",
            "tui.monitor.review",
            "Review selected request",
            vec!["a"],
        ),
        (
            "monitor",
            "tui.monitor.followUp",
            "Follow up on selected session",
            vec!["f"],
        ),
        (
            "monitor",
            "tui.monitor.nextAttention",
            "Next session needing attention",
            vec!["n"],
        ),
        (
            "monitor",
            "tui.monitor.refresh",
            "Refresh monitor",
            vec!["r"],
        ),
        (
            "monitor",
            "tui.monitor.nextPage",
            "Load next child page",
            vec!["alt+n"],
        ),
    ] {
        registry.register(KeymapAction {
            id: id.into(),
            scope: scope.into(),
            description: description.into(),
            defaults: defaults.into_iter().map(str::to_owned).collect(),
        })?;
    }
    Ok(())
}

fn register_monitor_actions(
    registry: &mut bcode_plugin_sdk::tui::keymap::KeymapRegistry,
) -> Result<(), bcode_plugin_sdk::tui::keymap::KeymapError> {
    use bcode_plugin_sdk::tui::keymap::KeymapAction;
    register_monitor_keys(registry)?;
    for (scope, id, description, defaults) in [
        ("chat", "tui.session.search", "Session Search Open", vec![]),
        (
            "chat",
            "tui.queue.edit",
            "Take back the newest queued message to edit it",
            vec!["alt+up"],
        ),
        (
            "chat",
            "tui.queue.cancel",
            "Withdraw the newest queued message",
            vec!["alt+x"],
        ),
        (
            "auth_pool_picker",
            "tui.auth.clear",
            "Follow configuration",
            vec!["c"],
        ),
        (
            "auth_pool_picker",
            "tui.auth.pause",
            "Pause or resume account",
            vec!["p"],
        ),
        (
            "auth_pool_picker",
            "tui.auth.rename",
            "Rename account",
            vec!["r"],
        ),
        (
            "auth_pool_picker",
            "tui.auth.details",
            "Account details",
            vec!["d"],
        ),
        (
            "chat",
            "tui.monitor.toggle",
            "Toggle session quick switcher",
            vec!["ctrl+g"],
        ),
        (
            "chat",
            "tui.monitor.toggleSidebar",
            "Toggle passive sidebar",
            vec!["ctrl+shift+g"],
        ),
        (
            "chat",
            "tui.monitor.focusSidebar",
            "Focus session sidebar",
            vec!["alt+g"],
        ),
        (
            "chat",
            "tui.session.previous",
            "Open previous session",
            vec!["alt+o"],
        ),
        (
            "chat",
            super::attention::OPEN_INBOX_ACTION,
            "Open the inbox",
            vec!["alt+i"],
        ),
    ] {
        registry.register(KeymapAction {
            id: id.into(),
            scope: scope.into(),
            description: description.into(),
            defaults: defaults.into_iter().map(str::to_owned).collect(),
        })?;
    }
    Ok(())
}

fn register_picker_actions(
    registry: &mut bcode_plugin_sdk::tui::keymap::KeymapRegistry,
) -> Result<(), bcode_plugin_sdk::tui::keymap::KeymapError> {
    use bcode_plugin_sdk::tui::keymap::KeymapAction;
    register_monitor_actions(registry)?;
    for (scope, id, description, defaults) in [
        (
            "session_picker",
            "tui.control.left",
            "Select parent",
            vec!["left"],
        ),
        (
            "session_picker",
            "tui.control.right",
            "Expand children",
            vec!["right"],
        ),
        (
            "session_search",
            "tui.search.mode",
            "Cycle search mode",
            vec!["alt+m"],
        ),
        (
            "session_search",
            "tui.search.deep",
            "Toggle deep search",
            vec!["alt+d"],
        ),
        (
            "session_search",
            "tui.search.content",
            "Cycle search content",
            vec!["alt+s"],
        ),
        (
            "session_search",
            "tui.search.nextMatch",
            "Go on searching",
            vec!["alt+n"],
        ),
        (
            "session_search",
            "tui.search.index",
            "Index search",
            vec!["alt+i"],
        ),
        (
            "session_search",
            "tui.search.migrate",
            "Migrate session",
            vec!["alt+g"],
        ),
        (
            "session_search",
            "tui.search.backfill",
            "Backfill search",
            vec!["alt+b"],
        ),
        (
            "session_search",
            "tui.search.cancelMaintenance",
            "Cancel maintenance",
            vec!["alt+x"],
        ),
        (
            "session_search",
            "tui.search.help",
            "Search syntax",
            vec!["?"],
        ),
    ] {
        registry.register(KeymapAction {
            id: id.into(),
            scope: scope.into(),
            description: description.into(),
            defaults: defaults.into_iter().map(str::to_owned).collect(),
        })?;
    }

    Ok(())
}
fn register_streaming_actions(
    registry: &mut bcode_plugin_sdk::tui::keymap::KeymapRegistry,
) -> Result<(), bcode_plugin_sdk::tui::keymap::KeymapError> {
    use bcode_plugin_sdk::tui::keymap::KeymapAction;
    for (id, description, key) in [
        ("tui.streaming.restart", "Restart preview", "r"),
        ("tui.streaming.pause", "Pause preview", "p"),
        (
            "tui.streaming.coarseLeft",
            "Decrease coarsely",
            "shift+left",
        ),
        (
            "tui.streaming.coarseRight",
            "Increase coarsely",
            "shift+right",
        ),
    ] {
        registry.register(KeymapAction {
            id: id.into(),
            scope: "streaming_configurator".into(),
            description: description.into(),
            defaults: vec![key.into()],
        })?;
    }

    Ok(())
}
fn register_form_editor_actions(
    registry: &mut bcode_plugin_sdk::tui::keymap::KeymapRegistry,
) -> Result<(), bcode_plugin_sdk::tui::keymap::KeymapError> {
    use bcode_plugin_sdk::tui::keymap::KeymapAction;
    for scope in [
        "setup_connection",
        "setup_settings",
        "setup_auth",
        "command_palette",
        "child_follow_up",
        "working_directory",
        "worktree_create",
        "session_rename",
        "session_search",
    ] {
        use bcode_plugin_sdk::tui::keymap::controls::ControlAction;
        for action in ControlAction::TEXT {
            if !matches!(
                action,
                ControlAction::Up
                    | ControlAction::Down
                    | ControlAction::Left
                    | ControlAction::Right
                    | ControlAction::Home
                    | ControlAction::End
            ) {
                let mut definition = action.definition(scope);
                // Transcript maintenance owns Alt-B in the search form.
                if scope == "session_search" && *action == ControlAction::WordLeft {
                    definition.defaults.retain(|key| key != "alt+b");
                }
                registry.register(definition)?;
            }
        }
    }
    registry.register(KeymapAction {
        id: "tui.setup.advanced".into(),
        scope: "setup_connection".into(),
        description: "Toggle advanced fields".into(),
        defaults: vec!["f2".into()],
    })?;

    Ok(())
}
fn register_onboarding_actions(
    registry: &mut bcode_plugin_sdk::tui::keymap::KeymapRegistry,
) -> Result<(), bcode_plugin_sdk::tui::keymap::KeymapError> {
    use bcode_plugin_sdk::tui::keymap::KeymapAction;
    for (id, description, defaults) in [
        ("tui.quick.connect", "Connect another account", vec!["c"]),
        ("tui.quick.advanced", "Open advanced setup", vec!["f2"]),
    ] {
        registry.register(KeymapAction {
            id: id.into(),
            scope: "quick_onboarding".into(),
            description: description.into(),
            defaults: defaults.into_iter().map(str::to_owned).collect(),
        })?;
    }
    for (action, description, key) in [
        ("provider", "Connect an account", "p"),
        ("model", "Choose the model", "m"),
        ("permissions", "Choose the permission mode", "r"),
        ("theme", "Choose the theme", "t"),
        ("import", "Import sessions", "i"),
        ("apply", "Edit the configuration", "x"),
        ("skip", "Skip this step", "s"),
        ("launch", "Check and start", "l"),
        ("accounts", "Review accounts", "shift+a"),
        ("newContext", "Create context", "shift+n"),
        ("contexts", "Select context", "o"),
        ("discover", "Discover models", "shift+m"),
    ] {
        registry.register(KeymapAction {
            id: format!("tui.onboarding.{action}"),
            scope: "onboarding".into(),
            description: description.into(),
            defaults: vec![key.into()],
        })?;
    }
    for (id, description, key) in [
        ("tui.session.scopeToggle", "Toggle directory scope", "tab"),
        ("tui.session.catalogNextPage", "Next catalog page", "alt+p"),
        ("tui.session.catalogRestart", "Restart catalog", "alt+r"),
    ] {
        registry.register(KeymapAction {
            id: id.into(),
            scope: "session_picker".into(),
            description: description.into(),
            defaults: vec![key.into()],
        })?;
    }
    registry.register(KeymapAction {
        id: "tui.session.childrenNextPage".into(),
        scope: "session_picker".into(),
        description: "Load next child page".into(),
        defaults: vec!["alt+n".into()],
    })?;
    for (id, key) in [("tui.setup.retry", "r"), ("tui.setup.back", "b")] {
        registry.register(KeymapAction {
            id: id.into(),
            scope: "setup_auth_terminal".into(),
            description: id.into(),
            defaults: vec![key.into()],
        })?;
    }
    registry.register(KeymapAction {
        id: "tui.session.search".into(),
        scope: "session_picker".into(),
        description: "Search transcripts".into(),
        defaults: vec!["ctrl+f".into()],
    })?;

    Ok(())
}

/// Compiled TUI keymap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BmuxKeyMap {
    error: Option<String>,
    /// What the user configured, without the bindings in `rejected`. `None` for a registry
    /// that was adapted as it is.
    configured: Option<std::sync::Arc<issues::Overrides>>,
    /// Lines for configured bindings that the registry refuses.
    rejected: std::sync::Arc<Vec<String>>,
    /// Lines for configured bindings that were left out because nothing here can act on them.
    unusable: std::sync::Arc<Vec<String>>,
    /// `(scope, action ID)` of the host's own actions; every other one is a contributor's.
    host_actions: std::sync::Arc<BTreeSet<(String, String)>>,
    /// Shared so per-frame and per-event consumers hold the registry without copying it.
    registry: std::sync::Arc<bcode_plugin_sdk::tui::keymap::KeymapRegistry>,
    activations: BTreeMap<(BmuxScope, BmuxAction), BmuxKeyActivation>,
}

impl BmuxKeyMap {
    /// Adapt an already effective registry for host rendering.
    #[must_use]
    pub fn from_registry(
        registry: std::sync::Arc<bcode_plugin_sdk::tui::keymap::KeymapRegistry>,
    ) -> Self {
        Self {
            registry,
            error: None,
            configured: None,
            rejected: std::sync::Arc::default(),
            unusable: std::sync::Arc::default(),
            host_actions: std::sync::Arc::default(),
            activations: BTreeMap::new(),
        }
    }

    /// Build a keymap from TUI config. Bindings that cannot work are left out, so every other
    /// key keeps working; [`Self::binding_issues`] names them.
    #[must_use]
    pub fn from_config(config: &TuiConfig) -> Self {
        let (overrides, mut rejected) = issues::applicable_overrides(configured_overrides(config));
        rejected.extend(issues::unused_legacy_entries(
            &config.keybindings.legacy_actions,
        ));
        let rejected = std::sync::Arc::new(rejected);
        match Self::compile(overrides) {
            Ok(keymap) => Self { rejected, ..keymap },
            Err(error) => Self {
                error: Some(error.to_string()),
                configured: None,
                rejected,
                unusable: std::sync::Arc::default(),
                host_actions: std::sync::Arc::default(),
                registry: std::sync::Arc::default(),
                activations: BTreeMap::new(),
            },
        }
    }

    /// Compile contributor defaults and configuration, refusing invalid keys.
    ///
    /// # Errors
    /// Returns invalid key configuration or conflicting action registration.
    pub fn try_from_config(
        config: &TuiConfig,
    ) -> Result<Self, bcode_plugin_sdk::tui::keymap::KeymapError> {
        Self::compile(configured_overrides(config))
    }

    fn compile(
        overrides: issues::Overrides,
    ) -> Result<Self, bcode_plugin_sdk::tui::keymap::KeymapError> {
        use bcode_plugin_sdk::tui::keymap::{KeymapAction, KeymapRegistry};
        let mut registry = KeymapRegistry::default();
        for (scope, bindings) in default_bindings() {
            let mut actions: BTreeMap<BmuxAction, Vec<String>> = BTreeMap::new();
            for binding in bindings {
                actions.entry(binding.action).or_default().push(binding.key);
            }
            for (action, defaults) in actions {
                registry.register(KeymapAction {
                    id: action.id().into(),
                    scope: scope.id().into(),
                    description: action.description().into(),
                    defaults,
                })?;
            }
        }
        // Chat actions without default keys: registered, so that they can be bound.
        for action in [
            BmuxAction::TranscriptClearSelection,
            BmuxAction::DiffViewerLayoutCycle,
        ] {
            registry.register(KeymapAction {
                id: action.id().into(),
                scope: BmuxScope::Chat.id().into(),
                description: action.description().into(),
                defaults: Vec::new(),
            })?;
        }
        register_host_actions(&mut registry)?;
        let host_actions = registry
            .actions()
            .map(|action| (action.scope.clone(), action.id.clone()))
            .collect();
        let mut keymap = Self {
            error: None,
            configured: Some(std::sync::Arc::new(overrides)),
            rejected: std::sync::Arc::default(),
            unusable: std::sync::Arc::default(),
            host_actions: std::sync::Arc::new(host_actions),
            registry: std::sync::Arc::default(),
            activations: BTreeMap::new(),
        };
        keymap.settle(registry, Vec::new())?;
        Ok(keymap)
    }

    /// Adopt `registry` with `actions` added, and apply the configured bindings that work with
    /// them. The others are left out as if they were not configured, so they take no key from a
    /// default or from typed text. On an error, nothing changes.
    fn settle(
        &mut self,
        mut registry: bcode_plugin_sdk::tui::keymap::KeymapRegistry,
        actions: Vec<bcode_plugin_sdk::tui::keymap::KeymapAction>,
    ) -> Result<(), bcode_plugin_sdk::tui::keymap::KeymapError> {
        let Some(configured) = self.configured.clone() else {
            registry.register_all(actions)?;
            self.registry = std::sync::Arc::new(registry);
            return Ok(());
        };
        // Everything first: a configured key can resolve a conflict between two defaults.
        registry.configure((*configured).clone())?;
        registry.register_all(actions)?;
        let (usable, unusable) =
            issues::usable_overrides(&registry, &self.host_actions, &configured);
        self.activations = activations(&usable);
        if usable != *configured {
            registry.configure(usable)?;
        }
        self.unusable = std::sync::Arc::new(unusable);
        self.registry = std::sync::Arc::new(registry);
        Ok(())
    }

    /// Configuration failures disable action dispatch rather than reverting to defaults.
    #[must_use]
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Resolve a contributor-extensible action in an arbitrary terminal scope.
    #[must_use]
    pub fn action(&self, scope: &str, stroke: KeyStroke) -> Option<&str> {
        self.registry.action_for_key(scope, stroke)
    }

    /// Resolve a key of one of the [`PLUGIN_COMMAND_SCOPES`] that is bound to a plugin's action
    /// rather than one of the host.
    #[must_use]
    pub fn contributed_action(&self, scope: &str, stroke: KeyStroke) -> Option<&str> {
        if !PLUGIN_COMMAND_SCOPES.contains(&scope) {
            return None;
        }
        let action = self.action(scope, stroke)?;
        (!self
            .host_actions
            .contains(&(scope.to_owned(), action.to_owned())))
        .then_some(action)
    }

    /// Effective shortcut presentation; explicitly identifies unbound actions.
    #[must_use]
    pub fn hint(&self, scope: &str, action: &str) -> String {
        let keys = self.registry.keys_for_action(scope, action);
        if keys.is_empty() {
            "unbound".into()
        } else {
            keys.join(" / ")
        }
    }

    /// Effective registry shared with plugin input and shortcut presentation.
    #[must_use]
    pub fn registry(&self) -> &bcode_plugin_sdk::tui::keymap::KeymapRegistry {
        &self.registry
    }

    /// The effective registry as a shared handle; cloning it never copies the bindings.
    #[must_use]
    pub fn shared_registry(&self) -> std::sync::Arc<bcode_plugin_sdk::tui::keymap::KeymapRegistry> {
        std::sync::Arc::clone(&self.registry)
    }

    /// Register a contributor-owned action without extending the built-in action enum.
    ///
    /// # Errors
    /// Returns invalid or conflicting action definitions.
    pub fn register(
        &mut self,
        action: bcode_plugin_sdk::tui::keymap::KeymapAction,
    ) -> Result<(), bcode_plugin_sdk::tui::keymap::KeymapError> {
        std::sync::Arc::make_mut(&mut self.registry).register(action)
    }

    /// Atomically integrate enabled contributors; failures disable dispatch. Configured bindings
    /// are applied anew, because contributors can bring the actions they name.
    pub fn integrate_contributors(
        &mut self,
        actions: Result<
            Vec<bcode_plugin_sdk::tui::keymap::KeymapAction>,
            bcode_plugin_sdk::tui::keymap::KeymapError,
        >,
    ) {
        if self.error.is_some() {
            return;
        }
        let registry = (*self.registry).clone();
        if let Err(error) = actions.and_then(|actions| self.settle(registry, actions)) {
            self.registry = std::sync::Arc::default();
            self.activations.clear();
            self.error = Some(error.to_string());
        }
    }

    /// Render help from registered descriptions and effective bindings, including unbound actions.
    #[must_use]
    pub fn help_markdown(&self) -> String {
        let mut help = String::from("# TUI keybindings\n\n");
        for action in self.registry.actions() {
            let keys = self.registry.keys_for_action(&action.scope, &action.id);
            let keys = if keys.is_empty() {
                "unbound".to_owned()
            } else {
                keys.join(", ")
            };
            let _ = writeln!(
                help,
                "* **{}** — {}: {} (`{}`)",
                action.scope, action.description, keys, action.id
            );
        }
        if let Some(error) = self.error() {
            let _ = writeln!(help, "\nKeymap unavailable: {error}");
        }
        help
    }

    /// Return the action for a key in `scope`.
    #[must_use]
    pub fn action_for_key(&self, scope: BmuxScope, stroke: KeyStroke) -> Option<BmuxAction> {
        self.binding_for_key(scope, stroke)
            .map(|binding| binding.action())
    }

    /// Return the binding for a key in `scope`.
    #[must_use]
    pub fn binding_for_key(&self, scope: BmuxScope, stroke: KeyStroke) -> Option<BmuxKeyBinding> {
        let action = BmuxAction::from_id(self.registry.action_for_key(scope.id(), stroke)?)?;
        let key = self
            .registry
            .keys_for_action(scope.id(), action.id())
            .into_iter()
            .find(|key| parse_key(key).map(KeyStroke::binding) == Some(stroke.binding()))?
            .to_owned();
        let mut activation = self
            .activations
            .get(&(scope, action))
            .cloned()
            .unwrap_or(BmuxKeyActivation::Immediate);
        if let BmuxKeyActivation::MultiTap { prompt, .. } = &mut activation {
            *prompt = prompt.replace("<binding>", &key);
        }
        Some(BmuxKeyBinding {
            key,
            stroke,
            action,
            activation,
        })
    }

    /// Return the configured editor command for `stroke`.
    #[must_use]
    pub fn editor_command_for_key(
        &self,
        stroke: KeyStroke,
    ) -> Option<bmux_text_edit::TextEditCommand> {
        use bmux_text_edit::{TextDelete, TextEditCommand, TextMotion};

        Some(match self.action_for_key(BmuxScope::Chat, stroke)? {
            BmuxAction::InputNewLine => TextEditCommand::Insert('\n'),
            BmuxAction::EditorMoveLeft => TextEditCommand::Move(TextMotion::Left),
            BmuxAction::EditorMoveRight => TextEditCommand::Move(TextMotion::Right),
            BmuxAction::EditorMoveWordLeft => TextEditCommand::Move(TextMotion::WordLeft),
            BmuxAction::EditorMoveWordRight => TextEditCommand::Move(TextMotion::WordRight),
            BmuxAction::EditorMoveStart => TextEditCommand::Move(TextMotion::Start),
            BmuxAction::EditorMoveEnd => TextEditCommand::Move(TextMotion::End),
            BmuxAction::EditorDeleteBackward => TextEditCommand::Delete(TextDelete::Backward),
            BmuxAction::EditorDeleteForward => TextEditCommand::Delete(TextDelete::Forward),
            BmuxAction::EditorDeleteWordBackward => {
                TextEditCommand::Delete(TextDelete::WordBackward)
            }
            BmuxAction::EditorDeleteWordForward => TextEditCommand::Delete(TextDelete::WordForward),
            BmuxAction::EditorDeleteToStart => TextEditCommand::Delete(TextDelete::ToStart),
            BmuxAction::EditorDeleteToEnd => TextEditCommand::Delete(TextDelete::ToEnd),
            BmuxAction::EditorUndo
            | BmuxAction::EditorRedo
            | BmuxAction::TranscriptClearSelection
            | BmuxAction::InputSubmitSteering
            | BmuxAction::InputSubmitFollowUp
            | BmuxAction::InputHistoryPrevious
            | BmuxAction::InputHistoryNext
            | BmuxAction::AppExit
            | BmuxAction::AppInterrupt
            | BmuxAction::ClipboardPasteImage
            | BmuxAction::TranscriptCopySelection
            | BmuxAction::CommandPaletteOpen
            | BmuxAction::SessionSearchOpen
            | BmuxAction::AgentCycle
            | BmuxAction::ThinkingEffortCycle
            | BmuxAction::DiffViewerLayoutCycle
            | BmuxAction::MarkdownFocusNext
            | BmuxAction::MarkdownFocusPrevious
            | BmuxAction::MarkdownActivate
            | BmuxAction::MarkdownCopyDestination
            | BmuxAction::ToolsExpandAll
            | BmuxAction::ToolsCollapseAll
            | BmuxAction::ToolsResetDisclosure
            | BmuxAction::TranscriptPageUp
            | BmuxAction::TranscriptPageDown
            | BmuxAction::TranscriptTop
            | BmuxAction::TranscriptBottom
            | BmuxAction::TranscriptLineUp
            | BmuxAction::TranscriptLineDown
            | BmuxAction::InteractionFocusActive
            | BmuxAction::PermissionApprove
            | BmuxAction::PermissionDeny
            | BmuxAction::SelectUp
            | BmuxAction::SelectDown
            | BmuxAction::SelectConfirm
            | BmuxAction::SelectCancel
            | BmuxAction::SessionNew
            | BmuxAction::SessionRename
            | BmuxAction::SessionDelete
            | BmuxAction::EditorSelectLeft
            | BmuxAction::EditorSelectRight
            | BmuxAction::EditorSelectWordLeft
            | BmuxAction::EditorSelectWordRight
            | BmuxAction::EditorSelectUp
            | BmuxAction::EditorSelectDown
            | BmuxAction::SkillInvoke
            | BmuxAction::SkillActivate
            | BmuxAction::SkillDeactivate
            | BmuxAction::SkillHelp => return None,
        })
    }

    /// Return the configured selection motion for `stroke`.
    #[must_use]
    pub fn editor_selection_motion_for_key(
        &self,
        stroke: KeyStroke,
    ) -> Option<bmux_text_edit::TextMotion> {
        use bmux_text_edit::TextMotion;

        Some(match self.action_for_key(BmuxScope::Chat, stroke)? {
            BmuxAction::EditorSelectLeft => TextMotion::Left,
            BmuxAction::EditorSelectRight => TextMotion::Right,
            BmuxAction::EditorSelectWordLeft => TextMotion::WordLeft,
            BmuxAction::EditorSelectWordRight => TextMotion::WordRight,
            BmuxAction::EditorSelectUp => TextMotion::VisualUp,
            BmuxAction::EditorSelectDown => TextMotion::VisualDown,
            BmuxAction::TranscriptClearSelection
            | BmuxAction::InputSubmitSteering
            | BmuxAction::InputSubmitFollowUp
            | BmuxAction::InputHistoryPrevious
            | BmuxAction::InputHistoryNext
            | BmuxAction::AppExit
            | BmuxAction::AppInterrupt
            | BmuxAction::ClipboardPasteImage
            | BmuxAction::TranscriptCopySelection
            | BmuxAction::CommandPaletteOpen
            | BmuxAction::SessionSearchOpen
            | BmuxAction::AgentCycle
            | BmuxAction::ThinkingEffortCycle
            | BmuxAction::DiffViewerLayoutCycle
            | BmuxAction::MarkdownFocusNext
            | BmuxAction::MarkdownFocusPrevious
            | BmuxAction::MarkdownActivate
            | BmuxAction::MarkdownCopyDestination
            | BmuxAction::ToolsExpandAll
            | BmuxAction::ToolsCollapseAll
            | BmuxAction::ToolsResetDisclosure
            | BmuxAction::TranscriptPageUp
            | BmuxAction::TranscriptPageDown
            | BmuxAction::TranscriptTop
            | BmuxAction::TranscriptBottom
            | BmuxAction::TranscriptLineUp
            | BmuxAction::TranscriptLineDown
            | BmuxAction::InteractionFocusActive
            | BmuxAction::PermissionApprove
            | BmuxAction::PermissionDeny
            | BmuxAction::SelectUp
            | BmuxAction::SelectDown
            | BmuxAction::SelectConfirm
            | BmuxAction::SelectCancel
            | BmuxAction::SessionNew
            | BmuxAction::SessionRename
            | BmuxAction::SessionDelete
            | BmuxAction::InputNewLine
            | BmuxAction::EditorMoveLeft
            | BmuxAction::EditorMoveRight
            | BmuxAction::EditorMoveWordLeft
            | BmuxAction::EditorMoveWordRight
            | BmuxAction::EditorMoveStart
            | BmuxAction::EditorMoveEnd
            | BmuxAction::EditorDeleteBackward
            | BmuxAction::EditorDeleteForward
            | BmuxAction::EditorDeleteWordBackward
            | BmuxAction::EditorDeleteWordForward
            | BmuxAction::EditorDeleteToStart
            | BmuxAction::EditorDeleteToEnd
            | BmuxAction::EditorUndo
            | BmuxAction::EditorRedo
            | BmuxAction::SkillInvoke
            | BmuxAction::SkillActivate
            | BmuxAction::SkillDeactivate
            | BmuxAction::SkillHelp => return None,
        })
    }
}

fn default_chat_bindings() -> Vec<BmuxKeyBinding> {
    vec![
        bind("enter", BmuxAction::InputSubmitSteering),
        bind("ctrl+shift+enter", BmuxAction::InputSubmitFollowUp),
        bind("shift+enter", BmuxAction::InputNewLine),
        bind("up", BmuxAction::InputHistoryPrevious),
        bind("down", BmuxAction::InputHistoryNext),
        bind("left", BmuxAction::EditorMoveLeft),
        bind("right", BmuxAction::EditorMoveRight),
        bind("home", BmuxAction::EditorMoveStart),
        bind("ctrl+a", BmuxAction::EditorMoveStart),
        bind("end", BmuxAction::EditorMoveEnd),
        bind("ctrl+e", BmuxAction::EditorMoveEnd),
        bind("ctrl+left", BmuxAction::EditorMoveWordLeft),
        bind("alt+left", BmuxAction::EditorMoveWordLeft),
        bind("alt+b", BmuxAction::EditorMoveWordLeft),
        bind("ctrl+right", BmuxAction::EditorMoveWordRight),
        bind("alt+right", BmuxAction::EditorMoveWordRight),
        bind("alt+f", BmuxAction::EditorMoveWordRight),
        bind("backspace", BmuxAction::EditorDeleteBackward),
        bind("delete", BmuxAction::EditorDeleteForward),
        bind("ctrl+w", BmuxAction::EditorDeleteWordBackward),
        bind("ctrl+backspace", BmuxAction::EditorDeleteWordBackward),
        bind("alt+backspace", BmuxAction::EditorDeleteWordBackward),
        bind("ctrl+delete", BmuxAction::EditorDeleteWordForward),
        bind("alt+delete", BmuxAction::EditorDeleteWordForward),
        bind("ctrl+u", BmuxAction::EditorDeleteToStart),
        bind("ctrl+k", BmuxAction::EditorDeleteToEnd),
        bind("ctrl+z", BmuxAction::EditorUndo),
        bind("super+z", BmuxAction::EditorUndo),
        bind("ctrl+shift+z", BmuxAction::EditorRedo),
        bind("super+shift+z", BmuxAction::EditorRedo),
        bind("ctrl+y", BmuxAction::EditorRedo),
        bind("shift+left", BmuxAction::EditorSelectLeft),
        bind("shift+right", BmuxAction::EditorSelectRight),
        bind("shift+alt+left", BmuxAction::EditorSelectWordLeft),
        bind("shift+alt+right", BmuxAction::EditorSelectWordRight),
        bind("shift+ctrl+left", BmuxAction::EditorSelectWordLeft),
        bind("shift+ctrl+right", BmuxAction::EditorSelectWordRight),
        bind("shift+up", BmuxAction::EditorSelectUp),
        bind("shift+down", BmuxAction::EditorSelectDown),
        bind("ctrl+d", BmuxAction::AppExit),
        multi_tap_bind(
            "escape",
            BmuxAction::AppInterrupt,
            2,
            1_500,
            "repeat <binding> to cancel",
        ),
        bind("ctrl+v", BmuxAction::ClipboardPasteImage),
        bind("ctrl+shift+c", BmuxAction::TranscriptCopySelection),
        bind("ctrl+p", BmuxAction::CommandPaletteOpen),
        bind("tab", BmuxAction::AgentCycle),
        bind("shift+tab", BmuxAction::ThinkingEffortCycle),
        bind("ctrl+tab", BmuxAction::MarkdownFocusNext),
        bind("ctrl+shift+tab", BmuxAction::MarkdownFocusPrevious),
        bind("alt+enter", BmuxAction::MarkdownActivate),
        bind("ctrl+alt+c", BmuxAction::MarkdownCopyDestination),
        bind("pageUp", BmuxAction::TranscriptPageUp),
        bind("pageDown", BmuxAction::TranscriptPageDown),
        bind("ctrl+home", BmuxAction::TranscriptTop),
        bind("ctrl+end", BmuxAction::TranscriptBottom),
        bind("ctrl+up", BmuxAction::TranscriptLineUp),
        bind("ctrl+down", BmuxAction::TranscriptLineDown),
        bind("ctrl+i", BmuxAction::InteractionFocusActive),
        // Many terminals send Ctrl-I as Tab.
        bind("alt+q", BmuxAction::InteractionFocusActive),
    ]
}

fn default_bindings() -> BTreeMap<BmuxScope, Vec<BmuxKeyBinding>> {
    BTreeMap::from([
        (BmuxScope::Chat, default_chat_bindings()),
        (
            BmuxScope::Permission,
            vec![
                bind("y", BmuxAction::PermissionApprove),
                bind("a", BmuxAction::PermissionApprove),
                bind("n", BmuxAction::PermissionDeny),
                bind("d", BmuxAction::PermissionDeny),
                bind("escape", BmuxAction::SelectCancel),
                bind("left", BmuxAction::SelectUp),
                bind("up", BmuxAction::SelectUp),
                bind("shift+tab", BmuxAction::SelectUp),
                bind("right", BmuxAction::SelectDown),
                bind("down", BmuxAction::SelectDown),
                bind("tab", BmuxAction::SelectDown),
                bind("enter", BmuxAction::SelectConfirm),
            ],
        ),
        (
            BmuxScope::SessionPicker,
            vec![
                bind("up", BmuxAction::SelectUp),
                bind("down", BmuxAction::SelectDown),
                bind("enter", BmuxAction::SelectConfirm),
                bind("ctrl+n", BmuxAction::SessionNew),
                bind("ctrl+r", BmuxAction::SessionRename),
                bind("ctrl+d", BmuxAction::SessionDelete),
                bind("escape", BmuxAction::SelectCancel),
                bind("ctrl+c", BmuxAction::SelectCancel),
            ],
        ),
        (
            BmuxScope::SkillPicker,
            vec![
                bind("up", BmuxAction::SelectUp),
                bind("k", BmuxAction::SelectUp),
                bind("down", BmuxAction::SelectDown),
                bind("j", BmuxAction::SelectDown),
                bind("enter", BmuxAction::SkillInvoke),
                bind("a", BmuxAction::SkillActivate),
                bind("d", BmuxAction::SkillDeactivate),
                bind("?", BmuxAction::SkillHelp),
                bind("escape", BmuxAction::SelectCancel),
                bind("ctrl+c", BmuxAction::SelectCancel),
            ],
        ),
    ])
}

fn bind(key: &str, action: BmuxAction) -> BmuxKeyBinding {
    let mut binding = binding(
        parse_key(key).expect("default BMUX key binding must parse"),
        action,
    );
    binding.key = key.into();
    binding
}

fn multi_tap_bind(
    key: &str,
    action: BmuxAction,
    required_taps: u8,
    window_ms: u64,
    prompt: &str,
) -> BmuxKeyBinding {
    let mut binding = BmuxKeyBinding::new(
        parse_key(key).expect("default BMUX key binding must parse"),
        action,
        BmuxKeyActivation::MultiTap {
            required_taps,
            window_ms,
            prompt: prompt.to_owned(),
        },
    );
    binding.key = key.into();
    binding
}

const fn binding(stroke: KeyStroke, action: BmuxAction) -> BmuxKeyBinding {
    BmuxKeyBinding::new(stroke, action, BmuxKeyActivation::immediate())
}

fn parse_key(input: &str) -> Option<KeyStroke> {
    parse_key_stroke(input).ok()
}

impl bcode_tui_components::session_ui::bindings::SessionKeyBindings for BmuxKeyMap {
    fn resolve(
        &self,
        stroke: KeyStroke,
    ) -> bcode_tui_components::session_ui::bindings::SessionKeyBinding {
        use bcode_tui_components::session_ui::bindings::SessionKeyBinding;
        if let Some(motion) = self.editor_selection_motion_for_key(stroke) {
            return SessionKeyBinding::Selection(motion);
        }
        if let Some(command) = self.editor_command_for_key(stroke) {
            return SessionKeyBinding::Editor(command);
        }
        if self.action("chat", stroke).is_some()
            || self.registry().is_overridden_key("chat", stroke)
        {
            return SessionKeyBinding::Host;
        }
        bcode_plugin_sdk::tui::keymap::controls::LiteralText::from_stroke(stroke)
            .map_or(SessionKeyBinding::Ignored, |text| {
                SessionKeyBinding::Literal(text.native_stroke())
            })
    }
}

#[cfg(test)]
mod tests {
    use bcode_config::TuiConfig;
    use bmux_keyboard::{KeyCode, KeyStroke, Modifiers};

    use super::{BmuxAction, BmuxKeyMap, BmuxScope};
    use bmux_keyboard::parse_key_stroke;
    use std::collections::BTreeMap;

    #[test]
    fn conflicting_contributors_disable_all_dispatch_atomically() {
        use bcode_plugin_sdk::tui::keymap::KeymapAction;
        let mut keymap = BmuxKeyMap::from_config(&TuiConfig::default());
        keymap.integrate_contributors(Ok(vec![
            KeymapAction {
                id: "test.valid".into(),
                scope: "test".into(),
                description: "Valid".into(),
                defaults: vec!["x".into()],
            },
            KeymapAction {
                id: "test.conflict".into(),
                scope: "test".into(),
                description: "Conflict".into(),
                defaults: vec!["x".into()],
            },
        ]));
        assert!(keymap.error().is_some());
        assert_eq!(keymap.action("test", parse_key_stroke("x").unwrap()), None);
        assert_eq!(
            keymap.action("chat", parse_key_stroke("enter").unwrap()),
            None
        );
    }

    #[test]
    fn shifted_letter_bindings_resolve_typed_strokes() {
        let mut config = TuiConfig::default();
        config.keybindings.scopes.insert(
            "chat".into(),
            BTreeMap::from([("ctrl+shift+k".into(), "app.command_palette".into())]),
        );
        let keymap = BmuxKeyMap::try_from_config(&config).expect("valid effective registry");
        // The runtime delivers Shift+K in typed notation: the uppercase letter with Shift held.
        let typed = KeyStroke::with_modifiers(
            KeyCode::Char('K'),
            Modifiers {
                ctrl: true,
                shift: true,
                ..Modifiers::NONE
            },
        );
        let binding = keymap
            .binding_for_key(BmuxScope::Chat, typed)
            .expect("typed stroke resolves its binding");
        assert_eq!(binding.action(), BmuxAction::CommandPaletteOpen);
        assert_eq!(binding.key, "ctrl+shift+k");
    }

    #[test]
    fn host_remap_and_unbind_dispatch_and_hint_agree() {
        let mut config = TuiConfig::default();
        config.keybindings.scopes.insert(
            "appearance_picker".into(),
            BTreeMap::from([
                ("ctrl+n".into(), "tui.control.down".into()),
                ("escape".into(), String::new()),
            ]),
        );
        let keymap = BmuxKeyMap::try_from_config(&config).expect("valid effective registry");
        assert_eq!(
            keymap.action("appearance_picker", parse_key_stroke("down").unwrap()),
            None
        );
        assert_eq!(
            keymap.action("appearance_picker", parse_key_stroke("j").unwrap()),
            None
        );
        assert_eq!(
            keymap.action("appearance_picker", parse_key_stroke("ctrl+n").unwrap()),
            Some("tui.control.down")
        );
        assert_eq!(
            keymap.action("appearance_picker", parse_key_stroke("escape").unwrap()),
            None
        );
        assert_eq!(
            keymap.hint("appearance_picker", "tui.control.down"),
            "ctrl+n"
        );
        assert_eq!(
            keymap.hint("appearance_picker", "tui.control.cancel"),
            "unbound"
        );
    }

    #[test]
    fn legacy_picker_scopes_merge_by_stroke_not_spelling() {
        let mut config = TuiConfig::default();
        config.keybindings.scopes.insert(
            "theme_picker".into(),
            BTreeMap::from([
                ("ctrl+n".into(), "tui.control.down".into()),
                ("g g".into(), "tui.control.submit".into()),
            ]),
        );
        // Each scope was valid alone: the same stroke spelled differently,
        // and a prefix of the other scope's sequence.
        config.keybindings.scopes.insert(
            "profile_picker".into(),
            BTreeMap::from([
                ("Control+N".into(), "tui.control.up".into()),
                ("g".into(), "tui.control.cancel".into()),
                ("ctrl+p".into(), "tui.control.up".into()),
            ]),
        );
        let keymap = BmuxKeyMap::try_from_config(&config).expect("legacy scopes merge cleanly");
        assert_eq!(
            keymap.action("appearance_picker", parse_key_stroke("ctrl+n").unwrap()),
            Some("tui.control.down")
        );
        assert_eq!(
            keymap.action("appearance_picker", parse_key_stroke("ctrl+p").unwrap()),
            Some("tui.control.up")
        );
        let merged = &super::configured_overrides(&config)["appearance_picker"];
        assert_eq!(merged["g g"], "tui.control.submit");
        assert!(!merged.contains_key("g"));
    }

    #[test]
    fn explicit_appearance_scope_supersedes_legacy_picker_scopes() {
        let mut config = TuiConfig::default();
        config.keybindings.scopes.insert(
            "theme_picker".into(),
            BTreeMap::from([("ctrl+n".into(), "tui.control.down".into())]),
        );
        config.keybindings.scopes.insert(
            "profile_picker".into(),
            BTreeMap::from([
                ("ctrl+n".into(), "tui.control.up".into()),
                ("ctrl+p".into(), "tui.control.up".into()),
            ]),
        );
        let keymap = BmuxKeyMap::try_from_config(&config).expect("valid effective registry");
        // Legacy scopes merge in order; the theme scope's spelling wins.
        assert_eq!(
            keymap.action("appearance_picker", parse_key_stroke("ctrl+n").unwrap()),
            Some("tui.control.down")
        );
        assert_eq!(
            keymap.action("appearance_picker", parse_key_stroke("ctrl+p").unwrap()),
            Some("tui.control.up")
        );

        config.keybindings.scopes.insert(
            "appearance_picker".into(),
            BTreeMap::from([("ctrl+j".into(), "tui.control.down".into())]),
        );
        let keymap = BmuxKeyMap::try_from_config(&config).expect("valid effective registry");
        assert_eq!(
            keymap.action("appearance_picker", parse_key_stroke("ctrl+j").unwrap()),
            Some("tui.control.down")
        );
        assert_eq!(
            keymap.action("appearance_picker", parse_key_stroke("ctrl+n").unwrap()),
            None
        );
        assert_eq!(
            keymap.action("appearance_picker", parse_key_stroke("ctrl+p").unwrap()),
            None
        );
    }

    fn default_keymap() -> BmuxKeyMap {
        BmuxKeyMap::from_config(&TuiConfig::default())
    }

    #[test]
    fn workspace_bindings_preserve_editor_and_picker_shortcuts() {
        let keymap = default_keymap();
        for (scope, key, action) in [
            ("chat", "ctrl+g", "tui.monitor.toggle"),
            ("chat", "ctrl+shift+g", "tui.monitor.toggleSidebar"),
            ("chat", "alt+g", "tui.monitor.focusSidebar"),
            ("chat", "alt+o", "tui.session.previous"),
            ("chat", "alt+backspace", "tui.editor.deleteWordBackward"),
            ("session_search", "alt+g", "tui.search.migrate"),
            ("monitor", "e", "tui.monitor.expand"),
            ("monitor", "space", "tui.monitor.peek"),
            ("monitor", "a", "tui.monitor.review"),
            ("monitor", "f", "tui.monitor.followUp"),
            ("monitor", "c", "tui.monitor.filter"),
        ] {
            assert_eq!(
                keymap.action(scope, parse_key_stroke(key).unwrap()),
                Some(action),
                "{scope}: {key}"
            );
        }
    }

    #[test]
    fn global_session_search_binding_is_discoverable_and_configurable() {
        let keymap = default_keymap();
        let default_stroke = KeyStroke::with_modifiers(
            KeyCode::Char('g'),
            Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            },
        );
        assert_eq!(
            keymap.action("chat", default_stroke),
            Some("tui.monitor.toggle")
        );

        let mut config = TuiConfig::default();
        config
            .keybindings
            .chat
            .insert("ctrl+s".to_owned(), "tui.session.search".to_owned());
        let configured = BmuxKeyMap::from_config(&config);
        assert_eq!(
            configured.action_for_key(
                BmuxScope::Chat,
                KeyStroke::with_modifiers(
                    KeyCode::Char('s'),
                    Modifiers {
                        ctrl: true,
                        ..Modifiers::NONE
                    }
                )
            ),
            Some(BmuxAction::SessionSearchOpen)
        );
        assert_eq!(
            configured.action("chat", default_stroke),
            Some("tui.monitor.toggle")
        );
    }

    #[test]
    fn inbox_opens_with_alt_i_by_default_and_can_be_rebound() {
        let alt = |c| {
            KeyStroke::with_modifiers(
                KeyCode::Char(c),
                Modifiers {
                    alt: true,
                    ..Modifiers::NONE
                },
            )
        };
        assert_eq!(
            default_keymap().action("chat", alt('i')),
            Some(crate::attention::OPEN_INBOX_ACTION)
        );
        let mut config = TuiConfig::default();
        config.keybindings.chat.insert(
            "alt+n".to_owned(),
            crate::attention::OPEN_INBOX_ACTION.to_owned(),
        );
        let configured = BmuxKeyMap::from_config(&config);
        assert_eq!(
            configured.action("chat", alt('n')),
            Some(crate::attention::OPEN_INBOX_ACTION)
        );
        assert_eq!(configured.action("chat", alt('i')), None);
    }

    #[test]
    fn an_invalid_key_is_reported_and_leaves_the_others_working() {
        let mut config = TuiConfig::default();
        config.keybindings.chat.extend([
            ("not-a-key".into(), "app.exit".into()),
            ("ctrl+q".into(), "app.command_palette".into()),
        ]);
        assert!(BmuxKeyMap::try_from_config(&config).is_err());
        let keymap = BmuxKeyMap::from_config(&config);
        assert_eq!(keymap.error(), None);
        for (key, action) in [
            ("enter", "tui.input.submitSteering"),
            ("ctrl+q", "app.command_palette"),
            ("ctrl+d", "app.exit"),
        ] {
            assert_eq!(
                keymap.action("chat", parse_key_stroke(key).unwrap()),
                Some(action)
            );
        }
        let issues = keymap.binding_issues();
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert!(issues[0].contains("not-a-key") && issues[0].contains("app.exit"));
    }

    #[test]
    fn skill_overrides_are_independent_from_session_picker() {
        let mut config = TuiConfig::default();
        config
            .keybindings
            .skill_picker
            .insert("ctrl+i".into(), "tui.skill.invoke".into());
        let keymap = BmuxKeyMap::from_config(&config);
        assert_eq!(
            keymap.action_for_key(BmuxScope::SkillPicker, KeyStroke::simple(KeyCode::Enter)),
            None
        );
        assert_eq!(
            keymap.action_for_key(BmuxScope::SessionPicker, KeyStroke::simple(KeyCode::Enter)),
            Some(BmuxAction::SelectConfirm)
        );
        assert_eq!(
            keymap
                .registry()
                .keys_for_action("skill_picker", "tui.skill.invoke"),
            ["ctrl+i"]
        );
    }

    #[test]
    fn catalog_scope_actions_have_effective_bindings() {
        let keymap = default_keymap();
        for (key, action) in [
            ("tab", "tui.session.scopeToggle"),
            ("alt+p", "tui.session.catalogNextPage"),
            ("alt+r", "tui.session.catalogRestart"),
        ] {
            assert_eq!(
                keymap.action("session_picker", parse_key_stroke(key).unwrap()),
                Some(action)
            );
            assert_eq!(
                keymap.registry().keys_for_action("session_picker", action),
                [key]
            );
        }
    }

    #[test]
    fn session_picker_plain_alphanumerics_are_text_not_actions() {
        let keymap = default_keymap();

        for key in '0'..='9' {
            assert_eq!(
                keymap.action_for_key(
                    BmuxScope::SessionPicker,
                    KeyStroke::simple(KeyCode::Char(key))
                ),
                None,
                "plain {key} should not be bound in the session picker"
            );
        }
        for key in 'a'..='z' {
            assert_eq!(
                keymap.action_for_key(
                    BmuxScope::SessionPicker,
                    KeyStroke::simple(KeyCode::Char(key))
                ),
                None,
                "plain {key} should not be bound in the session picker"
            );
        }
        for key in 'A'..='Z' {
            assert_eq!(
                keymap.action_for_key(
                    BmuxScope::SessionPicker,
                    KeyStroke::simple(KeyCode::Char(key))
                ),
                None,
                "plain {key} should not be bound in the session picker"
            );
        }
    }

    #[test]
    fn markdown_actions_have_stable_default_bindings() {
        let keymap = default_keymap();
        for (stroke, action) in [
            (
                KeyStroke::with_modifiers(
                    KeyCode::Tab,
                    Modifiers {
                        ctrl: true,
                        ..Modifiers::NONE
                    },
                ),
                BmuxAction::MarkdownFocusNext,
            ),
            (
                KeyStroke::with_modifiers(
                    KeyCode::Tab,
                    Modifiers {
                        ctrl: true,
                        shift: true,
                        ..Modifiers::NONE
                    },
                ),
                BmuxAction::MarkdownFocusPrevious,
            ),
            (
                KeyStroke::with_modifiers(
                    KeyCode::Enter,
                    Modifiers {
                        alt: true,
                        ..Modifiers::NONE
                    },
                ),
                BmuxAction::MarkdownActivate,
            ),
            (
                KeyStroke::with_modifiers(
                    KeyCode::Char('c'),
                    Modifiers {
                        ctrl: true,
                        alt: true,
                        ..Modifiers::NONE
                    },
                ),
                BmuxAction::MarkdownCopyDestination,
            ),
        ] {
            assert_eq!(keymap.action_for_key(BmuxScope::Chat, stroke), Some(action));
        }
    }

    #[test]
    fn cycle_detail_binds_in_chat_and_focus_scopes_independently() {
        use crate::transcript_v2_host::focus::{
            CYCLE_DETAIL_ACTION, FOCUS_SCOPE, FocusKeyAction as FocusAction,
        };
        let keymap = default_keymap();
        assert_eq!(
            keymap.action("chat", parse_key_stroke("alt+d").unwrap()),
            Some(CYCLE_DETAIL_ACTION)
        );
        assert_eq!(
            keymap.action(FOCUS_SCOPE, parse_key_stroke("d").unwrap()),
            Some(FocusAction::CycleDetail.id())
        );
        // Remapping the chat binding leaves the focus-mode binding alone.
        let mut config = TuiConfig::default();
        config.keybindings.scopes.insert(
            "chat".into(),
            BTreeMap::from([
                ("alt+o".into(), CYCLE_DETAIL_ACTION.into()),
                ("alt+d".into(), String::new()),
            ]),
        );
        let keymap = BmuxKeyMap::try_from_config(&config).expect("valid effective registry");
        assert_eq!(
            keymap.action("chat", parse_key_stroke("alt+o").unwrap()),
            Some(CYCLE_DETAIL_ACTION)
        );
        assert_eq!(
            keymap.action("chat", parse_key_stroke("alt+d").unwrap()),
            None
        );
        assert_eq!(
            keymap.action(FOCUS_SCOPE, parse_key_stroke("d").unwrap()),
            Some(CYCLE_DETAIL_ACTION)
        );
    }

    #[test]
    fn transcript_focus_bindings_have_defaults_and_remap_in_their_scope() {
        use crate::transcript_v2_host::focus::{
            FOCUS_SCOPE, FOCUS_UNITS_ACTION, FocusKeyAction as FocusAction,
        };
        let keymap = default_keymap();
        assert_eq!(
            keymap.action("chat", parse_key_stroke("alt+u").unwrap()),
            Some(FOCUS_UNITS_ACTION)
        );
        for action in FocusAction::ALL {
            for key in action.default_keys() {
                assert_eq!(
                    keymap.action(FOCUS_SCOPE, parse_key_stroke(key).unwrap()),
                    Some(action.id()),
                    "{key}"
                );
            }
        }
        // Focus keys stay out of the chat scope, so the composer keeps them.
        assert_eq!(keymap.action("chat", parse_key_stroke("j").unwrap()), None);
        assert!(keymap.help_markdown().contains(FocusAction::ExpandAll.id()));

        let mut config = TuiConfig::default();
        config.keybindings.scopes.insert(
            FOCUS_SCOPE.into(),
            BTreeMap::from([
                ("n".into(), FocusAction::Next.id().into()),
                ("j".into(), String::new()),
            ]),
        );
        let keymap = BmuxKeyMap::try_from_config(&config).expect("valid effective registry");
        assert_eq!(
            keymap.action(FOCUS_SCOPE, parse_key_stroke("j").unwrap()),
            None
        );
        assert_eq!(
            keymap.action(FOCUS_SCOPE, parse_key_stroke("n").unwrap()),
            Some(FocusAction::Next.id())
        );
        assert_eq!(keymap.hint(FOCUS_SCOPE, FocusAction::Next.id()), "n");
    }

    #[test]
    fn session_picker_ctrl_n_creates_new_session() {
        let keymap = default_keymap();
        let action = keymap.action_for_key(
            BmuxScope::SessionPicker,
            KeyStroke::with_modifiers(
                KeyCode::Char('n'),
                Modifiers {
                    ctrl: true,
                    ..Modifiers::NONE
                },
            ),
        );

        assert_eq!(action, Some(BmuxAction::SessionNew));
    }
}

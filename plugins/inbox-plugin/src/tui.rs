//! The `/inbox` TUI surface: registry, keymap and factory.

mod surface;

use std::sync::Arc;

use bcode_inbox_plugin_models::INBOX_SURFACE_KIND;
use bcode_plugin_sdk::tui::keymap::KeymapAction;
use bcode_plugin_sdk::tui::keymap::controls::ControlAction;
use bcode_plugin_sdk::tui::{
    BoxedPluginTuiSurface, PluginTuiRegistry, PluginTuiSurfaceFactory, PluginTuiSurfaceFuture,
    PluginTuiSurfaceOpenRequest,
};
use bcode_session_models::SessionId;

pub use surface::InboxSurface;

use crate::source::DaemonSource;

/// Surface option naming the viewing session, used when the host does not supply one.
pub const SESSION_OPTION: &str = "session_id";

/// Keymap scope of the item list.
pub const SCOPE: &str = "inbox";

/// Keymap scope of the answer field.
pub const ANSWER_SCOPE: &str = "inbox-answer";

/// Register the inbox surface and its keymap actions.
#[must_use]
pub fn tui_registry() -> PluginTuiRegistry {
    let mut registry = PluginTuiRegistry::default();
    for action in keymap_actions() {
        registry.register_keymap_action(action);
    }
    registry.register_factory(Box::new(Factory));
    registry
}

/// Inbox actions with their default keys: `(id suffix, description, keys)`.
pub(crate) const ACTIONS: [(&str, &str, &[&str]); 12] = [
    ("previous", "Previous item", &["up", "k"]),
    ("next", "Next item", &["down", "j"]),
    ("first", "First item", &["home"]),
    ("last", "Last item", &["end"]),
    ("approve", "Approve", &["a"]),
    ("remember", "Approve & remember", &["m"]),
    ("deny", "Deny", &["d"]),
    ("answer", "Answer", &["i"]),
    ("open_session", "Open session", &["o", "enter"]),
    ("open_run", "Open run", &["w"]),
    ("refresh", "Refresh", &["r"]),
    ("close", "Close", &["q", "escape"]),
];

/// The full action id of an inbox action suffix.
pub(crate) fn action_id(suffix: &str) -> String {
    format!("bcode.inbox.{suffix}")
}

/// Contributor-owned inbox actions and default shortcuts.
pub(crate) fn keymap_actions() -> Vec<KeymapAction> {
    ACTIONS
        .iter()
        .map(|(id, description, keys)| KeymapAction {
            id: action_id(id),
            scope: SCOPE.into(),
            description: (*description).into(),
            defaults: keys.iter().map(|key| (*key).into()).collect(),
        })
        .chain(
            [ControlAction::PageUp, ControlAction::PageDown]
                .into_iter()
                .map(|action| action.definition(SCOPE)),
        )
        .chain(
            ControlAction::TEXT
                .iter()
                .copied()
                .chain([ControlAction::Submit, ControlAction::Cancel])
                .map(|action| action.definition(ANSWER_SCOPE)),
        )
        .collect()
}

struct Factory;

impl PluginTuiSurfaceFactory for Factory {
    fn surface_kind(&self) -> &'static str {
        INBOX_SURFACE_KIND
    }

    fn open(&self, request: PluginTuiSurfaceOpenRequest) -> PluginTuiSurfaceFuture {
        Box::pin(async move {
            let viewer = request.session_id.or_else(|| {
                request
                    .options
                    .get(SESSION_OPTION)
                    .and_then(serde_json::Value::as_str)
                    .and_then(|session| session.parse::<SessionId>().ok())
            });
            Ok(Box::new(InboxSurface::new(
                Arc::new(DaemonSource::default_endpoint()),
                viewer,
            )) as BoxedPluginTuiSurface)
        })
    }
}

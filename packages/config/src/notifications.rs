//! `[notifications]`: how a frontend tells the user that something waits on them.
//!
//! The source of "something waits on you" is the inbox (`bcode.inbox`): pending permissions,
//! questions and workflow gates. These settings choose how a frontend announces them; they never
//! affect what is pending, who may resolve it, or how it is resolved.

use hyperchad_docs_config_derive::{ConfigDoc, ConfigDocEnum};
use serde::{Deserialize, Serialize};

/// The terminal sequence a desktop notification is sent with.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum DesktopNotificationProtocol {
    /// `OSC 9`, understood by iTerm2, Ghostty, kitty, Windows Terminal and others.
    #[default]
    Osc9,
    /// `OSC 777` (`notify;title;body`), understood by foot, urxvt, Ghostty and others.
    Osc777,
}

/// Which pending items raise desktop notifications and bells.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum DesktopNotificationScope {
    /// Only items related to the session the frontend shows (its own requests, its
    /// descendants' and those of workflows it started), so several open terminals do not all
    /// notify for the same item.
    #[default]
    Mine,
    /// Every pending item in the daemon.
    All,
}

/// Kinds of pending items that raise desktop notifications and bells (`[notifications.kinds]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "notifications.kinds")]
#[serde(default, deny_unknown_fields)]
pub struct NotificationKindsConfig {
    /// Permission requests.
    pub permission: bool,
    /// Questions and forms a tool asks.
    pub question: bool,
    /// Workflow approval and input gates.
    pub workflow_gate: bool,
}

impl Default for NotificationKindsConfig {
    fn default() -> Self {
        Self {
            permission: true,
            question: true,
            workflow_gate: false,
        }
    }
}

/// How pending permissions, questions and workflow gates are announced.
// Independent user-facing switches are not a state machine: every combination is meaningful.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "notifications")]
#[serde(default, deny_unknown_fields)]
pub struct NotificationsConfig {
    /// Show a status-line indicator while anything is pending.
    pub indicator: bool,
    /// Add a one-time transcript notice when a new item appears (not saved to the session).
    pub notices: bool,
    /// Send a desktop notification through the terminal for an item still pending after
    /// `delay_ms`.
    pub desktop: bool,
    /// The terminal sequence desktop notifications use (`osc9` or `osc777`).
    pub desktop_protocol: DesktopNotificationProtocol,
    /// Ring the terminal bell when a desktop notification would be sent.
    pub bell: bool,
    /// How long an item must stay pending before a desktop notification or bell, in
    /// milliseconds.
    pub delay_ms: u64,
    /// Which items raise desktop notifications and bells (`mine` or `all`).
    pub desktop_scope: DesktopNotificationScope,
    /// Kinds of items that raise desktop notifications and bells.
    #[config_doc(nested)]
    pub kinds: NotificationKindsConfig,
    /// How often the inbox is checked, in milliseconds (at least 1000).
    pub poll_interval_ms: u64,
}

impl NotificationsConfig {
    /// Fewest milliseconds between inbox checks.
    pub const MIN_POLL_INTERVAL_MS: u64 = 1_000;

    /// [`Self::poll_interval_ms`], raised to [`Self::MIN_POLL_INTERVAL_MS`].
    #[must_use]
    pub fn effective_poll_interval_ms(&self) -> u64 {
        self.poll_interval_ms.max(Self::MIN_POLL_INTERVAL_MS)
    }

    /// Whether anything needs the inbox to be checked at all.
    #[must_use]
    pub const fn any_enabled(&self) -> bool {
        self.indicator || self.notices || self.desktop || self.bell
    }
}

impl Default for NotificationsConfig {
    fn default() -> Self {
        Self {
            indicator: true,
            notices: true,
            desktop: true,
            desktop_protocol: DesktopNotificationProtocol::default(),
            bell: false,
            delay_ms: 5_000,
            desktop_scope: DesktopNotificationScope::default(),
            kinds: NotificationKindsConfig::default(),
            poll_interval_ms: 3_000,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_notify_approvals_and_questions_after_a_delay() {
        let config = NotificationsConfig::default();
        assert!(config.indicator && config.notices && config.desktop && !config.bell);
        assert!(config.kinds.permission && config.kinds.question && !config.kinds.workflow_gate);
        assert_eq!(config.delay_ms, 5_000);
        assert_eq!(config.desktop_scope, DesktopNotificationScope::Mine);
    }

    #[test]
    fn partial_tables_keep_defaults_and_unknown_keys_are_rejected() {
        let config: NotificationsConfig = toml::from_str(
            "desktop = false\ndesktop_protocol = \"osc777\"\n[kinds]\nworkflow_gate = true\n",
        )
        .unwrap();
        assert!(!config.desktop);
        assert_eq!(config.desktop_protocol, DesktopNotificationProtocol::Osc777);
        assert!(config.kinds.workflow_gate && config.kinds.permission);
        assert!(toml::from_str::<NotificationsConfig>("sound = true").is_err());
    }

    #[test]
    fn poll_interval_has_a_floor() {
        let config = NotificationsConfig {
            poll_interval_ms: 10,
            ..NotificationsConfig::default()
        };
        assert_eq!(config.effective_poll_interval_ms(), 1_000);
        assert!(
            !NotificationsConfig {
                indicator: false,
                notices: false,
                desktop: false,
                bell: false,
                ..NotificationsConfig::default()
            }
            .any_enabled()
        );
    }
}

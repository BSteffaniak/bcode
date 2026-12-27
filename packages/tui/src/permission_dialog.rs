//! Native configured-keymap adapter for the shared permission decision policy.
use super::keymap::BmuxAction;
use bcode_session_view_models::PermissionView;
use bcode_tui_components::answer_guard::AnswerGuard;
use bcode_tui_components::permission::decision::{
    PermissionAction, PermissionDialogState as SharedState,
};
pub use bcode_tui_components::permission::decision::{
    PermissionChoice, PermissionChoiceScope, PermissionDialogOutcome, PermissionDialogResolution,
};
use std::time::Instant;

/// Who receives the decision made in a permission dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionOrigin {
    /// A Bcode permission checkpoint, resolved through the session view application.
    Native,
    /// A managed native-harness approval, answered through the sealed managed handle.
    /// The decision never runs the native tool in Bcode.
    Managed {
        /// Ownership generation the answer must target.
        generation: u64,
        /// Native request correlation.
        request_id: String,
    },
}

/// Native wrapper retaining the established dialog API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionDialogState {
    state: SharedState,
    origin: PermissionOrigin,
    guard: AnswerGuard,
    /// Whether the frame painted last shows the dialog.
    painted: bool,
}
impl std::ops::Deref for PermissionDialogState {
    type Target = SharedState;
    fn deref(&self) -> &Self::Target {
        &self.state
    }
}
impl std::ops::DerefMut for PermissionDialogState {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.state
    }
}
impl PermissionDialogState {
    /// Bind the shared policy to one pending checkpoint.
    #[must_use]
    pub const fn new(permission: PermissionView) -> Self {
        Self {
            state: SharedState::new(permission),
            origin: PermissionOrigin::Native,
            guard: AnswerGuard::Unseen,
            painted: false,
        }
    }
    /// Attach the exact count of currently pending requests sharing this permission's batch.
    #[must_use]
    pub fn with_batch_remaining(mut self, remaining: usize) -> Self {
        self.state.set_batch_remaining(Some(remaining));
        self
    }
    /// Present one managed native approval; it offers approve/deny only.
    #[must_use]
    pub fn managed(mut permission: PermissionView, generation: u64, request_id: String) -> Self {
        permission.can_remember = false;
        permission.remember_options.clear();
        permission.batch = None;
        Self {
            state: SharedState::new(permission),
            origin: PermissionOrigin::Managed {
                generation,
                request_id,
            },
            guard: AnswerGuard::Unseen,
            painted: false,
        }
    }
    /// Note that the frame being painted shows the dialog.
    pub const fn note_painted(&mut self) {
        self.painted = true;
    }
    /// The frame painted last is on the screen since `now`. A dialog that something `covered`
    /// has to be read again: input meant for what covered it is not meant for the dialog.
    pub const fn presented(&mut self, covered: bool, now: Instant) {
        let painted = std::mem::replace(&mut self.painted, false);
        if covered {
            self.guard = AnswerGuard::Unseen;
        } else {
            self.guard.presented(painted, now);
        }
    }
    /// The user pressed something at `now`, whatever it was meant for.
    pub fn note_input(&mut self, now: Instant) {
        self.guard.input(now);
    }
    /// Whether the user could read the request, so that a key or a click may act on it.
    #[must_use]
    pub const fn was_read(&self) -> bool {
        self.guard.is_open()
    }
    /// Recipient of this dialog's decision.
    #[must_use]
    pub const fn origin(&self) -> &PermissionOrigin {
        &self.origin
    }
    /// Resolve an already-configured native action through shared policy.
    pub fn handle_action(&mut self, action: BmuxAction) -> PermissionDialogOutcome {
        self.state.handle_action(match action {
            BmuxAction::SelectUp => PermissionAction::SelectUp,
            BmuxAction::SelectDown => PermissionAction::SelectDown,
            BmuxAction::SelectConfirm => PermissionAction::SelectConfirm,
            BmuxAction::SelectCancel => PermissionAction::SelectCancel,
            BmuxAction::PermissionApprove => PermissionAction::PermissionApprove,
            BmuxAction::PermissionDeny => PermissionAction::PermissionDeny,
            _ => PermissionAction::Other,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_session_models::SessionId;
    use bcode_session_view_models::{PermissionBatchView, PermissionView};
    use uuid::Uuid;

    fn permission(can_remember_policy: bool) -> PermissionView {
        permission_with_batch(can_remember_policy, false)
    }

    fn permission_with_batch(can_remember_policy: bool, batched: bool) -> PermissionView {
        PermissionView {
            permission_id: "perm".to_string(),
            session_id: Some(SessionId(Uuid::nil())),
            tool_call_id: "call".to_string(),
            tool_name: "tool".to_string(),
            producer_plugin_id: None,
            arguments_json: "{}".to_string(),
            batch: batched.then(|| PermissionBatchView {
                batch_id: "batch".to_string(),
                call_index: 1,
                call_count: 3,
            }),
            agent_id: "build".to_string(),
            title: Some("Permission requested: tool".to_owned()),
            policy_source: can_remember_policy.then(|| "skill".to_string()),
            detail: can_remember_policy.then(|| "skill asks".to_string()),
            resolved: false,
            approved: None,
            can_remember: can_remember_policy,
            resources: Vec::new(),
            remember_options: Vec::new(),
            owner: None,
            settlement: None,
        }
    }

    #[test]
    fn action_cycle_without_remember_uses_two_actions() {
        let mut dialog = PermissionDialogState::new(permission(false));

        assert_eq!(dialog.focused_label(), "approve");
        assert!(dialog.focused_approval());
        assert!(!dialog.focused_remember());
        dialog.focus_next();
        assert_eq!(dialog.focused_label(), "deny");
        assert!(!dialog.focused_approval());
        dialog.focus_next();
        assert_eq!(dialog.focused_label(), "approve");
    }

    #[test]
    fn action_cycle_with_remember_uses_four_actions() {
        let mut dialog = PermissionDialogState::new(permission(true));

        assert_eq!(dialog.focused_label(), "approve once");
        assert!(dialog.focused_approval());
        assert!(!dialog.focused_remember());
        dialog.focus_next();
        assert_eq!(dialog.focused_label(), "remember allow");
        assert!(dialog.focused_approval());
        assert!(dialog.focused_remember());
        dialog.focus_next();
        assert_eq!(dialog.focused_label(), "deny once");
        assert!(!dialog.focused_approval());
        assert!(!dialog.focused_remember());
        dialog.focus_next();
        assert_eq!(dialog.focused_label(), "remember deny");
        assert!(!dialog.focused_approval());
        assert!(dialog.focused_remember());
    }

    #[test]
    fn batched_actions_keep_single_call_and_apply_to_all_distinct() {
        let mut dialog = PermissionDialogState::new(permission_with_batch(false, true));

        assert_eq!(dialog.focused_label(), "approve once");
        assert!(!dialog.focused_batch());
        dialog.focus_next();
        assert_eq!(dialog.focused_label(), "deny once");
        assert!(!dialog.focused_approval());
        assert!(!dialog.focused_batch());
        dialog.focus_next();
        assert_eq!(dialog.focused_label(), "approve batch");
        assert!(dialog.focused_approval());
        assert!(dialog.focused_batch());
        dialog.focus_next();
        assert_eq!(dialog.focused_label(), "deny batch");
        assert!(!dialog.focused_approval());
        assert!(dialog.focused_batch());
    }

    #[test]
    fn batched_remember_actions_never_apply_to_all() {
        let mut dialog = PermissionDialogState::new(permission_with_batch(true, true));
        for expected in [
            ("approve once", false, false),
            ("remember allow", false, true),
            ("deny once", false, false),
            ("remember deny", false, true),
            ("approve batch", true, false),
            ("deny batch", true, false),
        ] {
            assert_eq!(dialog.focused_label(), expected.0);
            assert_eq!(dialog.focused_batch(), expected.1);
            assert_eq!(dialog.focused_remember(), expected.2);
            dialog.focus_next();
        }
    }

    #[test]
    fn semantic_actions_own_navigation_and_resolution_policy() {
        let mut dialog = PermissionDialogState::new(permission_with_batch(true, true));

        assert_eq!(
            dialog.handle_action(BmuxAction::SelectDown),
            PermissionDialogOutcome::FocusChanged("remember allow")
        );
        assert!(dialog.focus_choice(PermissionChoice::ApproveBatch));
        assert_eq!(
            dialog.handle_action(BmuxAction::SelectConfirm),
            PermissionDialogOutcome::Resolve(PermissionDialogResolution {
                approved: true,
                remember: false,
                apply_to_batch: true,
                remember_option: None,
                label: "approve batch",
            })
        );
        assert_eq!(
            dialog.handle_action(BmuxAction::PermissionDeny),
            PermissionDialogOutcome::ConfirmationRequired(PermissionChoice::Deny)
        );
        assert_eq!(
            dialog.handle_action(BmuxAction::SelectConfirm),
            PermissionDialogOutcome::Resolve(PermissionDialogResolution {
                approved: false,
                remember: false,
                apply_to_batch: false,
                remember_option: None,
                label: "deny once",
            })
        );
        assert_eq!(
            dialog.handle_action(BmuxAction::AppExit),
            PermissionDialogOutcome::Ignored
        );
    }

    #[test]
    fn escape_cancel_requires_deliberate_switch_to_confirm_and_cancels_on_repeat() {
        let mut dialog = PermissionDialogState::new(permission_with_batch(false, true));

        assert_eq!(
            dialog.handle_action(BmuxAction::SelectCancel),
            PermissionDialogOutcome::ConfirmationRequired(PermissionChoice::Deny)
        );
        assert_eq!(
            dialog.handle_action(BmuxAction::SelectCancel),
            PermissionDialogOutcome::ConfirmationCancelled("deny once")
        );
        assert!(dialog.pending_decline().is_none());
    }

    #[test]
    fn managed_origin_offers_only_single_approve_and_deny() {
        let mut dialog =
            PermissionDialogState::managed(permission_with_batch(true, true), 4, "req".into());
        assert_eq!(
            dialog.origin(),
            &PermissionOrigin::Managed {
                generation: 4,
                request_id: "req".into()
            }
        );
        assert_eq!(dialog.focused_label(), "approve");
        dialog.focus_next();
        assert_eq!(dialog.focused_label(), "deny");
        dialog.focus_next();
        assert_eq!(dialog.focused_label(), "approve");
        assert_eq!(
            PermissionDialogState::new(permission(false)).origin(),
            &PermissionOrigin::Native
        );
    }

    #[test]
    fn mouse_activation_returns_the_same_owned_resolution() {
        let mut dialog = PermissionDialogState::new(permission_with_batch(true, true));

        assert_eq!(
            dialog.activate_action(1),
            Some(PermissionDialogResolution {
                approved: true,
                remember: true,
                apply_to_batch: false,
                remember_option: None,
                label: "remember allow",
            })
        );
        assert_eq!(dialog.activate_action(6), None);
    }

    fn web_permission(call_count: usize) -> PermissionView {
        use bcode_session_models::{
            PermissionRememberOption, PermissionRememberScope, PermissionRuleProposal,
        };
        let mut permission = permission_with_batch(false, true);
        if let Some(batch) = permission.batch.as_mut() {
            batch.call_count = call_count;
            batch.call_index = 0;
        }
        let rule = |pattern: &str| PermissionRuleProposal {
            category: "web".to_owned(),
            pattern: pattern.to_owned(),
            action: "allow".to_owned(),
        };
        permission.resources = vec!["https://cdn.example/a.js".to_owned()];
        permission.remember_options = vec![
            PermissionRememberOption {
                scope: PermissionRememberScope::ExactUrls,
                rules: vec![rule("https://cdn.example/a.js")],
            },
            PermissionRememberOption {
                scope: PermissionRememberScope::Hosts,
                rules: vec![rule("https://cdn.example/*")],
            },
        ];
        permission
    }

    #[test]
    fn remember_options_approve_and_name_their_scope() {
        let mut dialog = PermissionDialogState::new(web_permission(1));
        let labels: Vec<_> = (0..dialog.action_count())
            .map(|index| {
                dialog.focus_action(index);
                dialog.focused_label()
            })
            .collect();
        assert_eq!(
            labels,
            [
                "approve once",
                "always allow this URL",
                "always allow this host",
                "deny once"
            ],
            "a batch of one call offers no batch choices next to remember choices"
        );
        assert_eq!(
            dialog.activate_action(2),
            Some(PermissionDialogResolution {
                approved: true,
                remember: false,
                apply_to_batch: false,
                remember_option: Some(1),
                label: "always allow this host",
            })
        );
        let batched = PermissionDialogState::new(web_permission(3));
        assert_eq!(
            batched.action_count(),
            6,
            "larger batches keep their batch choices"
        );
    }
}

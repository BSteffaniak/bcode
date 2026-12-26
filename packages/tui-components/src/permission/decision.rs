//! Shared native/browser permission decision policy, with no execution authority.
use bcode_session_view_models::PermissionView;

/// Permission-specific semantic commands resolved by the host keymap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionAction {
    /// Focus previous decision.
    SelectUp,
    /// Focus next decision.
    SelectDown,
    /// Activate focused decision.
    SelectConfirm,
    /// Approve once without persistence.
    PermissionApprove,
    /// Cancel confirmation, or prompt for confirmation before denying.
    SelectCancel,
    /// Prompt for confirmation before denying once without persistence.
    PermissionDeny,
    /// Not owned by this dialog.
    Other,
}

/// Permission decision requested by the dialog's interaction policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PermissionDialogResolution {
    /// Whether the permission should be approved.
    pub approved: bool,
    /// Whether the decision should be persisted as policy.
    pub remember: bool,
    /// Whether the decision applies to the complete permission batch.
    pub apply_to_batch: bool,
    /// The chosen remember option (an index into the permission's `remember_options`): the
    /// approval also adds that option's permission rules.
    pub remember_option: Option<usize>,
    /// User-facing label for the selected decision.
    pub label: &'static str,
}

/// Outcome from one permission-dialog semantic action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionDialogOutcome {
    /// Focus changed and the status should present the selected label.
    FocusChanged(&'static str),
    /// A decline decision requires explicit confirmation before resolving.
    ConfirmationRequired(PermissionChoice),
    /// A pending decline confirmation was cancelled and selection resumed.
    ConfirmationCancelled(&'static str),
    /// Resolve the permission with the selected decision.
    Resolve(PermissionDialogResolution),
    /// The permission dialog does not own the action, or cannot apply it now.
    ///
    /// For example, a pending decline confirmation ignores the approve and deny shortcuts.
    Ignored,
}

/// Whether a permission choice applies to only the current request or to the entire batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionChoiceScope {
    /// Applies only to the currently displayed request.
    ThisRequest,
    /// Applies to every remaining pending request in the authorization batch.
    Batch,
}

/// One decision a permission dialog offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionChoice {
    /// Approve this request (the only approval when nothing else is offered).
    Approve,
    /// Approve every request of the batch.
    ApproveBatch,
    /// Approve and remember the policy decision.
    RememberAllow,
    /// Approve and add the rules of one remember option.
    RememberOption(usize),
    /// Deny this request.
    Deny,
    /// Deny every request of the batch.
    DenyBatch,
    /// Deny and remember the policy decision.
    RememberDeny,
}

impl PermissionChoice {
    /// Whether this choice applies to only this request or the whole batch.
    #[must_use]
    pub const fn scope(self) -> PermissionChoiceScope {
        match self {
            Self::ApproveBatch | Self::DenyBatch => PermissionChoiceScope::Batch,
            Self::Approve
            | Self::RememberAllow
            | Self::RememberOption(_)
            | Self::Deny
            | Self::RememberDeny => PermissionChoiceScope::ThisRequest,
        }
    }

    /// Whether this choice declines the request (or batch).
    #[must_use]
    pub const fn is_denial(self) -> bool {
        matches!(self, Self::Deny | Self::DenyBatch | Self::RememberDeny)
    }

    /// Whether this choice approves the request (or batch).
    #[must_use]
    pub const fn is_approval(self) -> bool {
        !self.is_denial()
    }
}

/// One scope-grouped slice of permission choices with their global action indices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionChoiceGroup {
    /// Scope shared by every choice in this group.
    pub scope: PermissionChoiceScope,
    /// Pairs of `(action_index, choice)` in presentation order.
    pub choices: Vec<(usize, PermissionChoice)>,
}

/// Explicit confirmation step required before dispatching a decline decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingDeclineConfirmation {
    /// The decline choice awaiting confirmation.
    pub choice: PermissionChoice,
    /// Whether `Confirm deny` is currently focused (`false` focuses `Cancel`).
    pub confirm_focused: bool,
}

/// Pending permission dialog state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionDialogState {
    permission: PermissionView,
    focused_action: usize,
    batch_remaining: Option<usize>,
    pending_decline: Option<PendingDeclineConfirmation>,
}

impl PermissionDialogState {
    /// Create state for a permission summary.
    ///
    /// Focus always starts safely on the first approval choice with no pending confirmation.
    #[must_use]
    pub const fn new(permission: PermissionView) -> Self {
        Self {
            permission,
            focused_action: 0,
            batch_remaining: None,
            pending_decline: None,
        }
    }

    /// Attach the exact count of currently pending requests sharing this permission's batch.
    #[must_use]
    pub fn with_batch_remaining(mut self, remaining: usize) -> Self {
        self.set_batch_remaining(Some(remaining));
        self
    }

    /// Update the count of currently pending requests sharing this permission's batch.
    ///
    /// `None` counts the requests from this one to the end of the batch; 0 counts as 1.
    pub fn set_batch_remaining(&mut self, remaining: Option<usize>) {
        self.batch_remaining = remaining.map(|count| count.max(1));
    }

    /// Return the permission summary.
    #[must_use]
    pub const fn permission(&self) -> &PermissionView {
        &self.permission
    }

    /// Return the pending permission identity.
    #[must_use]
    pub fn permission_id(&self) -> &str {
        &self.permission.permission_id
    }

    /// Return the 1-based `(current, total)` batch position when this request belongs to a batch.
    #[must_use]
    pub fn batch_position(&self) -> Option<(usize, usize)> {
        self.permission
            .batch
            .as_ref()
            .map(|batch| (batch.call_index.saturating_add(1), batch.call_count))
    }

    /// Return how many pending requests remain in this batch when batch choices are offered.
    #[must_use]
    pub fn batch_remaining_count(&self) -> Option<usize> {
        if !self.batched() {
            return None;
        }
        let batch = self.permission.batch.as_ref()?;
        Some(
            self.batch_remaining
                .unwrap_or_else(|| batch.call_count.saturating_sub(batch.call_index).max(1)),
        )
    }

    /// Return any active decline confirmation awaiting explicit user approval.
    #[must_use]
    pub const fn pending_decline(&self) -> Option<PendingDeclineConfirmation> {
        self.pending_decline
    }

    /// The decisions this checkpoint offers, grouped by scope: per-item actions first,
    /// then batch actions when batched.
    #[must_use]
    pub fn choices(&self) -> Vec<PermissionChoice> {
        let batch = self.batched();
        let remember = self.permission.can_remember;
        let mut choices = vec![PermissionChoice::Approve];
        if remember {
            choices.push(PermissionChoice::RememberAllow);
        }
        choices.extend(
            (0..self.permission.remember_options.len()).map(PermissionChoice::RememberOption),
        );
        choices.push(PermissionChoice::Deny);
        if remember {
            choices.push(PermissionChoice::RememberDeny);
        }
        if batch {
            choices.push(PermissionChoice::ApproveBatch);
            choices.push(PermissionChoice::DenyBatch);
        }
        choices
    }

    /// Return choices partitioned by scope (`ThisRequest`, then `Batch` when batched) with
    /// each choice's global action index.
    #[must_use]
    pub fn choice_groups(&self) -> Vec<PermissionChoiceGroup> {
        let mut this_request = Vec::new();
        let mut batch = Vec::new();
        for (index, choice) in self.choices().into_iter().enumerate() {
            match choice.scope() {
                PermissionChoiceScope::ThisRequest => this_request.push((index, choice)),
                PermissionChoiceScope::Batch => batch.push((index, choice)),
            }
        }
        let mut groups = Vec::with_capacity(2);
        if !this_request.is_empty() {
            groups.push(PermissionChoiceGroup {
                scope: PermissionChoiceScope::ThisRequest,
                choices: this_request,
            });
        }
        if !batch.is_empty() {
            groups.push(PermissionChoiceGroup {
                scope: PermissionChoiceScope::Batch,
                choices: batch,
            });
        }
        groups
    }

    /// User-facing heading for a choice scope group.
    #[must_use]
    pub fn group_heading(&self, scope: PermissionChoiceScope) -> String {
        match scope {
            PermissionChoiceScope::ThisRequest => {
                if let Some((index, total)) = self.batch_position()
                    && self.batched()
                {
                    format!("This request ({index} of {total})")
                } else {
                    "This request".to_owned()
                }
            }
            PermissionChoiceScope::Batch => {
                if let Some((_, total)) = self.batch_position() {
                    let remaining = self.batch_remaining_count().unwrap_or(total);
                    if remaining < total {
                        let noun = if remaining == 1 {
                            "request"
                        } else {
                            "requests"
                        };
                        format!("Remaining batch ({remaining} of {total} {noun})")
                    } else if total == 1 {
                        "Batch (1 request)".to_owned()
                    } else {
                        format!("Entire batch (all {total} requests)")
                    }
                } else {
                    "Entire batch".to_owned()
                }
            }
        }
    }

    /// User-facing prompt explaining exactly what will be declined when confirmation is active.
    #[must_use]
    pub fn confirmation_prompt(&self) -> Option<String> {
        let pending = self.pending_decline?;
        Some(match pending.choice {
            PermissionChoice::Deny => {
                if let Some((index, total)) = self.batch_position()
                    && self.batched()
                {
                    format!("Confirm decline: deny ONLY this request ({index} of {total})?")
                } else {
                    "Confirm decline: deny this request?".to_owned()
                }
            }
            PermissionChoice::DenyBatch => {
                if let Some((_, total)) = self.batch_position() {
                    let remaining = self.batch_remaining_count().unwrap_or(total);
                    if remaining < total {
                        let noun = if remaining == 1 {
                            "request"
                        } else {
                            "requests"
                        };
                        format!(
                            "Confirm decline: deny all {remaining} remaining {noun} in batch ({remaining} of {total})?"
                        )
                    } else if total == 1 {
                        "Confirm decline: deny this batch (1 request)?".to_owned()
                    } else {
                        format!("Confirm decline: deny ALL {total} requests in this batch?")
                    }
                } else {
                    "Confirm decline: deny all requests in this batch?".to_owned()
                }
            }
            PermissionChoice::RememberDeny => {
                if let Some((index, total)) = self.batch_position()
                    && self.batched()
                {
                    format!(
                        "Confirm decline: deny this request ({index} of {total}) and remember policy?"
                    )
                } else {
                    "Confirm decline: deny this request and remember policy?".to_owned()
                }
            }
            _ => "Confirm decline?".to_owned(),
        })
    }

    /// User-facing label for the confirm button while decline confirmation is active.
    #[must_use]
    pub fn confirmation_confirm_label(&self) -> Option<&'static str> {
        let pending = self.pending_decline?;
        Some(match pending.choice {
            PermissionChoice::Deny if self.batched() => "confirm deny once",
            PermissionChoice::DenyBatch => "confirm deny batch",
            PermissionChoice::RememberDeny => "confirm remember deny",
            PermissionChoice::Deny
            | PermissionChoice::Approve
            | PermissionChoice::ApproveBatch
            | PermissionChoice::RememberAllow
            | PermissionChoice::RememberOption(_) => "confirm deny",
        })
    }

    /// User-facing label for the cancel button while decline confirmation is active.
    #[must_use]
    pub const fn confirmation_cancel_label(&self) -> Option<&'static str> {
        if self.pending_decline.is_some() {
            Some("cancel")
        } else {
            None
        }
    }

    /// Whether this checkpoint offers batch choices: it belongs to a batch, unless that batch
    /// is this one call and the permission has `remember_options` (approving or denying the
    /// batch would only repeat approving or denying the call).
    #[must_use]
    pub fn batched(&self) -> bool {
        self.permission.batch.as_ref().is_some_and(|batch| {
            batch.call_count > 1 || self.permission.remember_options.is_empty()
        })
    }

    /// Whether this checkpoint offers only approve and deny.
    fn plain(&self) -> bool {
        !self.batched()
            && !self.permission.can_remember
            && self.permission.remember_options.is_empty()
    }

    /// The label of `choice`.
    #[must_use]
    pub fn choice_label(&self, choice: PermissionChoice) -> &'static str {
        match choice {
            PermissionChoice::Approve if self.plain() => "approve",
            PermissionChoice::Approve => "approve once",
            PermissionChoice::ApproveBatch => "approve batch",
            PermissionChoice::RememberAllow => "remember allow",
            PermissionChoice::RememberOption(index) => self
                .permission
                .remember_options
                .get(index)
                .map_or("always allow this URL", |option| option.label()),
            PermissionChoice::Deny if self.plain() => "deny",
            PermissionChoice::Deny => "deny once",
            PermissionChoice::DenyBatch => "deny batch",
            PermissionChoice::RememberDeny => "remember deny",
        }
    }

    /// Return the currently focused choice.
    #[must_use]
    pub fn focused_choice(&self) -> PermissionChoice {
        self.choices()
            .get(self.focused_action)
            .copied()
            .unwrap_or(PermissionChoice::Approve)
    }

    /// Return whether the focused action should remember the policy decision.
    #[must_use]
    pub fn focused_remember(&self) -> bool {
        matches!(
            self.focused_choice(),
            PermissionChoice::RememberAllow | PermissionChoice::RememberDeny
        )
    }

    /// Return whether the focused action applies to the complete authorization batch.
    #[must_use]
    pub fn focused_batch(&self) -> bool {
        matches!(
            self.focused_choice(),
            PermissionChoice::ApproveBatch | PermissionChoice::DenyBatch
        )
    }

    /// Return the zero-based focused action index.
    #[must_use]
    pub const fn focused_action_index(&self) -> usize {
        self.focused_action
    }

    /// Return the currently focused action approval value.
    #[must_use]
    pub fn focused_approval(&self) -> bool {
        self.focused_choice().is_approval()
    }

    /// Return the currently focused action label.
    #[must_use]
    pub fn focused_label(&self) -> &'static str {
        self.choice_label(self.focused_choice())
    }

    /// Handle one semantic permission-dialog action.
    ///
    /// Declining always requires an explicit confirmation step:
    /// * `PermissionDeny` (`n`/`d`) enters confirmation for `Deny` with `confirm` focused.
    /// * `SelectCancel` (`Esc`) enters confirmation for `Deny` with `cancel` focused when idle,
    ///   and cancels confirmation when already confirming — so pressing `Esc` repeatedly or
    ///   `Esc` followed by `Enter` never declines a request by accident.
    /// * `SelectConfirm` (`Enter`) resolves approval choices immediately, enters confirmation
    ///   for denial choices, and while confirming activates whichever confirmation button is
    ///   focused.
    pub fn handle_action(&mut self, action: PermissionAction) -> PermissionDialogOutcome {
        if let Some(pending) = self.pending_decline {
            return self.handle_confirmation_action(pending, action);
        }
        match action {
            PermissionAction::SelectUp => {
                self.focus_previous();
                PermissionDialogOutcome::FocusChanged(self.focused_label())
            }
            PermissionAction::SelectDown => {
                self.focus_next();
                PermissionDialogOutcome::FocusChanged(self.focused_label())
            }
            PermissionAction::PermissionApprove => {
                PermissionDialogOutcome::Resolve(Self::resolution(true, false, false, "approve"))
            }
            PermissionAction::PermissionDeny => {
                self.begin_decline_confirmation(PermissionChoice::Deny, true)
            }
            PermissionAction::SelectCancel => {
                self.begin_decline_confirmation(PermissionChoice::Deny, false)
            }
            PermissionAction::SelectConfirm => {
                let choice = self.focused_choice();
                if choice.is_denial() {
                    self.begin_decline_confirmation(choice, true)
                } else {
                    PermissionDialogOutcome::Resolve(self.resolution_for_choice(choice))
                }
            }
            PermissionAction::Other => PermissionDialogOutcome::Ignored,
        }
    }

    fn handle_confirmation_action(
        &mut self,
        mut pending: PendingDeclineConfirmation,
        action: PermissionAction,
    ) -> PermissionDialogOutcome {
        match action {
            PermissionAction::SelectUp | PermissionAction::SelectDown => {
                pending.confirm_focused = !pending.confirm_focused;
                self.pending_decline = Some(pending);
                let label = if pending.confirm_focused {
                    self.confirmation_confirm_label().unwrap_or("confirm deny")
                } else {
                    self.confirmation_cancel_label().unwrap_or("cancel")
                };
                PermissionDialogOutcome::FocusChanged(label)
            }
            PermissionAction::SelectConfirm => {
                if pending.confirm_focused {
                    self.confirm_pending_decline()
                } else {
                    self.cancel_pending_decline()
                }
            }
            PermissionAction::SelectCancel => self.cancel_pending_decline(),
            // Ignore shortcut keys while confirming so stray typing or ambiguous `y`/`a`/`n`/`d`
            // presses cannot confirm a decline or unexpectedly approve.
            PermissionAction::PermissionApprove
            | PermissionAction::PermissionDeny
            | PermissionAction::Other => PermissionDialogOutcome::Ignored,
        }
    }

    fn begin_decline_confirmation(
        &mut self,
        choice: PermissionChoice,
        confirm_focused: bool,
    ) -> PermissionDialogOutcome {
        let _ = self.focus_choice_raw(choice);
        self.pending_decline = Some(PendingDeclineConfirmation {
            choice,
            confirm_focused,
        });
        PermissionDialogOutcome::ConfirmationRequired(choice)
    }

    /// Confirm an active decline confirmation and return its resolution.
    pub fn confirm_pending_decline(&mut self) -> PermissionDialogOutcome {
        let Some(pending) = self.pending_decline.take() else {
            return PermissionDialogOutcome::Ignored;
        };
        PermissionDialogOutcome::Resolve(self.resolution_for_choice(pending.choice))
    }

    /// Cancel an active decline confirmation and return to normal choice selection.
    pub fn cancel_pending_decline(&mut self) -> PermissionDialogOutcome {
        if self.pending_decline.take().is_none() {
            return PermissionDialogOutcome::Ignored;
        }
        PermissionDialogOutcome::ConfirmationCancelled(self.focused_label())
    }

    /// Produce an immediate single-request denial resolution for explicit turn-interrupt paths
    /// (such as `Ctrl+C` stopping a managed native turn).
    #[must_use]
    pub const fn deny_immediately(&self) -> PermissionDialogResolution {
        Self::resolution(false, false, false, "deny")
    }

    const fn resolution(
        approved: bool,
        remember: bool,
        apply_to_batch: bool,
        label: &'static str,
    ) -> PermissionDialogResolution {
        PermissionDialogResolution {
            approved,
            remember,
            apply_to_batch,
            remember_option: None,
            label,
        }
    }

    fn resolution_for_choice(&self, choice: PermissionChoice) -> PermissionDialogResolution {
        PermissionDialogResolution {
            approved: choice.is_approval(),
            remember: matches!(
                choice,
                PermissionChoice::RememberAllow | PermissionChoice::RememberDeny
            ),
            apply_to_batch: matches!(
                choice,
                PermissionChoice::ApproveBatch | PermissionChoice::DenyBatch
            ),
            remember_option: match choice {
                PermissionChoice::RememberOption(index) => Some(index),
                _ => None,
            },
            label: self.choice_label(choice),
        }
    }

    /// Select one action by zero-based index, requiring confirmation for denial choices.
    pub fn select_action(&mut self, index: usize) -> PermissionDialogOutcome {
        let Some(choice) = self.choices().get(index).copied() else {
            return PermissionDialogOutcome::Ignored;
        };
        self.focused_action = index;
        if choice.is_denial() {
            self.begin_decline_confirmation(choice, true)
        } else {
            self.pending_decline = None;
            PermissionDialogOutcome::Resolve(self.resolution_for_choice(choice))
        }
    }

    /// Focus one action by zero-based index and return its resolution directly.
    ///
    /// Intended for frontends where activating a dedicated button already represents an explicit
    /// final selection. Prefer [`Self::select_action`] when declines should require confirmation.
    #[must_use]
    pub fn activate_action(&mut self, index: usize) -> Option<PermissionDialogResolution> {
        if !self.focus_action(index) {
            return None;
        }
        Some(self.resolution_for_choice(self.focused_choice()))
    }

    /// Focus a specific [`PermissionChoice`] if offered by this dialog.
    ///
    /// Returns whether the choice exists. If it does, clears any pending decline confirmation.
    pub fn focus_choice(&mut self, choice: PermissionChoice) -> bool {
        if self.focus_choice_raw(choice) {
            self.pending_decline = None;
            true
        } else {
            false
        }
    }

    fn focus_choice_raw(&mut self, choice: PermissionChoice) -> bool {
        let Some(index) = self
            .choices()
            .into_iter()
            .position(|candidate| candidate == choice)
        else {
            return false;
        };
        self.focused_action = index;
        true
    }

    /// Focus one action by zero-based index.
    ///
    /// Returns whether the requested action exists. If it does, clears any pending decline
    /// confirmation.
    pub fn focus_action(&mut self, index: usize) -> bool {
        if index >= self.action_count() {
            return false;
        }
        self.focused_action = index;
        self.pending_decline = None;
        true
    }

    /// Focus next action, keeping any pending decline confirmation.
    pub fn focus_next(&mut self) {
        self.focused_action = self.focused_action.saturating_add(1) % self.action_count();
    }

    /// Focus previous action, keeping any pending decline confirmation.
    pub fn focus_previous(&mut self) {
        if self.focused_action == 0 {
            self.focused_action = self.action_count().saturating_sub(1);
        } else {
            self.focused_action = self.focused_action.saturating_sub(1);
        }
    }

    /// Number of available decisions for this checkpoint.
    #[must_use]
    pub fn action_count(&self) -> usize {
        self.choices().len()
    }
}

#[cfg(test)]
mod tests {
    use bcode_session_view_models::{PermissionBatchView, PermissionView};

    use super::*;

    fn batched_permission(
        call_index: usize,
        call_count: usize,
        can_remember: bool,
    ) -> PermissionView {
        PermissionView {
            permission_id: format!("perm-{call_index}"),
            session_id: None,
            tool_call_id: format!("call-{call_index}"),
            tool_name: "harness.delegate".to_owned(),
            producer_plugin_id: None,
            arguments_json: "{}".to_owned(),
            batch: Some(PermissionBatchView {
                batch_id: "batch-1".to_owned(),
                call_index,
                call_count,
            }),
            agent_id: "build".to_owned(),
            title: Some("Delegate task".to_owned()),
            policy_source: None,
            detail: None,
            resolved: false,
            approved: None,
            can_remember,
            resources: Vec::new(),
            remember_options: Vec::new(),
            owner: None,
            settlement: None,
        }
    }

    #[test]
    fn choice_groups_separate_per_item_and_batch_actions() {
        let dialog = PermissionDialogState::new(batched_permission(0, 5, true));
        let groups = dialog.choice_groups();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].scope, PermissionChoiceScope::ThisRequest);
        assert_eq!(
            groups[0].choices,
            vec![
                (0, PermissionChoice::Approve),
                (1, PermissionChoice::RememberAllow),
                (2, PermissionChoice::Deny),
                (3, PermissionChoice::RememberDeny),
            ]
        );
        assert_eq!(groups[1].scope, PermissionChoiceScope::Batch);
        assert_eq!(
            groups[1].choices,
            vec![
                (4, PermissionChoice::ApproveBatch),
                (5, PermissionChoice::DenyBatch),
            ]
        );
        assert_eq!(
            dialog.group_heading(PermissionChoiceScope::ThisRequest),
            "This request (1 of 5)"
        );
        assert_eq!(
            dialog.group_heading(PermissionChoiceScope::Batch),
            "Entire batch (all 5 requests)"
        );
    }

    #[test]
    fn batch_group_heading_reports_remaining_requests_when_partially_resolved() {
        let dialog =
            PermissionDialogState::new(batched_permission(2, 5, false)).with_batch_remaining(3);
        assert_eq!(
            dialog.group_heading(PermissionChoiceScope::ThisRequest),
            "This request (3 of 5)"
        );
        assert_eq!(
            dialog.group_heading(PermissionChoiceScope::Batch),
            "Remaining batch (3 of 5 requests)"
        );
    }

    #[test]
    fn escape_never_declines_even_when_pressed_repeatedly_or_followed_by_enter() {
        let mut dialog = PermissionDialogState::new(batched_permission(0, 5, false));

        // First Esc enters confirmation with Cancel focused — never declines immediately.
        assert_eq!(
            dialog.handle_action(PermissionAction::SelectCancel),
            PermissionDialogOutcome::ConfirmationRequired(PermissionChoice::Deny)
        );
        let pending = dialog.pending_decline().expect("confirmation pending");
        assert_eq!(pending.choice, PermissionChoice::Deny);
        assert!(!pending.confirm_focused, "Esc must default focus to Cancel");
        assert!(
            dialog
                .confirmation_prompt()
                .expect("prompt")
                .contains("ONLY this request (1 of 5)")
        );

        // Second Esc cancels confirmation without declining.
        assert_eq!(
            dialog.handle_action(PermissionAction::SelectCancel),
            PermissionDialogOutcome::ConfirmationCancelled("deny once")
        );
        assert!(dialog.pending_decline().is_none());

        // Esc followed by Enter activates Cancel (not Confirm) — still never declines.
        assert_eq!(
            dialog.handle_action(PermissionAction::SelectCancel),
            PermissionDialogOutcome::ConfirmationRequired(PermissionChoice::Deny)
        );
        assert_eq!(
            dialog.handle_action(PermissionAction::SelectConfirm),
            PermissionDialogOutcome::ConfirmationCancelled("deny once")
        );
        assert!(dialog.pending_decline().is_none());

        // Esc -> switch focus to Confirm -> Enter deliberately declines once.
        assert_eq!(
            dialog.handle_action(PermissionAction::SelectCancel),
            PermissionDialogOutcome::ConfirmationRequired(PermissionChoice::Deny)
        );
        assert_eq!(
            dialog.handle_action(PermissionAction::SelectDown),
            PermissionDialogOutcome::FocusChanged("confirm deny once")
        );
        assert_eq!(
            dialog.handle_action(PermissionAction::SelectConfirm),
            PermissionDialogOutcome::Resolve(PermissionDialogResolution {
                approved: false,
                remember: false,
                apply_to_batch: false,
                remember_option: None,
                label: "deny once",
            })
        );
        assert!(dialog.pending_decline().is_none());
    }

    #[test]
    fn shortcut_deny_requires_enter_confirmation_and_ignores_repeated_shortcut_keys() {
        let mut dialog = PermissionDialogState::new(batched_permission(1, 5, false));

        assert_eq!(
            dialog.handle_action(PermissionAction::PermissionDeny),
            PermissionDialogOutcome::ConfirmationRequired(PermissionChoice::Deny)
        );
        // Repeated n/d or y/a or stray keys while confirming must never resolve.
        assert_eq!(
            dialog.handle_action(PermissionAction::PermissionDeny),
            PermissionDialogOutcome::Ignored
        );
        assert_eq!(
            dialog.handle_action(PermissionAction::PermissionApprove),
            PermissionDialogOutcome::Ignored
        );
        assert_eq!(
            dialog.handle_action(PermissionAction::Other),
            PermissionDialogOutcome::Ignored
        );
        assert!(dialog.pending_decline().is_some());

        // Esc cancels safely.
        assert_eq!(
            dialog.handle_action(PermissionAction::SelectCancel),
            PermissionDialogOutcome::ConfirmationCancelled("deny once")
        );

        // Deliberate n/d then Enter resolves deny once.
        assert_eq!(
            dialog.handle_action(PermissionAction::PermissionDeny),
            PermissionDialogOutcome::ConfirmationRequired(PermissionChoice::Deny)
        );
        assert_eq!(
            dialog.handle_action(PermissionAction::SelectConfirm),
            PermissionDialogOutcome::Resolve(PermissionDialogResolution {
                approved: false,
                remember: false,
                apply_to_batch: false,
                remember_option: None,
                label: "deny once",
            })
        );
    }

    #[test]
    fn batch_approve_resolves_directly_while_batch_deny_confirms_with_remaining_count() {
        let mut dialog =
            PermissionDialogState::new(batched_permission(2, 5, false)).with_batch_remaining(3);

        // ApproveBatch is index 2; select_action approves directly.
        assert_eq!(
            dialog.select_action(2),
            PermissionDialogOutcome::Resolve(PermissionDialogResolution {
                approved: true,
                remember: false,
                apply_to_batch: true,
                remember_option: None,
                label: "approve batch",
            })
        );

        // DenyBatch is index 3; select_action requires confirmation naming remaining count.
        assert_eq!(
            dialog.select_action(3),
            PermissionDialogOutcome::ConfirmationRequired(PermissionChoice::DenyBatch)
        );
        let prompt = dialog.confirmation_prompt().expect("batch deny prompt");
        assert!(prompt.contains("3 remaining requests"), "{prompt}");
        assert_eq!(
            dialog.confirm_pending_decline(),
            PermissionDialogOutcome::Resolve(PermissionDialogResolution {
                approved: false,
                remember: false,
                apply_to_batch: true,
                remember_option: None,
                label: "deny batch",
            })
        );
    }
}

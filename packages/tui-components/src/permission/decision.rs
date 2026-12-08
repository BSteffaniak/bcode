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
    /// Deny once.
    SelectCancel,
    /// Deny once without persistence.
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
    /// Resolve the permission with the selected decision.
    Resolve(PermissionDialogResolution),
    /// The action is not owned by the permission dialog.
    Ignored,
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

/// Pending permission dialog state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionDialogState {
    permission: PermissionView,
    focused_action: usize,
}

impl PermissionDialogState {
    /// Create state for a permission summary.
    #[must_use]
    pub const fn new(permission: PermissionView) -> Self {
        Self {
            permission,
            focused_action: 0,
        }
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

    /// The decisions this checkpoint offers, in order: approvals first, then denials.
    #[must_use]
    pub fn choices(&self) -> Vec<PermissionChoice> {
        let batch = self.batched();
        let remember = self.permission.can_remember;
        let mut choices = vec![PermissionChoice::Approve];
        if batch {
            choices.push(PermissionChoice::ApproveBatch);
        }
        if remember {
            choices.push(PermissionChoice::RememberAllow);
        }
        choices.extend(
            (0..self.permission.remember_options.len()).map(PermissionChoice::RememberOption),
        );
        choices.push(PermissionChoice::Deny);
        if batch {
            choices.push(PermissionChoice::DenyBatch);
        }
        if remember {
            choices.push(PermissionChoice::RememberDeny);
        }
        choices
    }

    /// Whether this checkpoint offers batch choices: it belongs to a batch, unless that batch
    /// is this one call and remember choices are offered (approving or denying the batch would
    /// only repeat approving or denying the call).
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
        use bcode_session_models::PermissionRememberScope;
        match choice {
            PermissionChoice::Approve if self.plain() => "approve",
            PermissionChoice::Approve => "approve once",
            PermissionChoice::ApproveBatch => "approve batch",
            PermissionChoice::RememberAllow => "remember allow",
            PermissionChoice::RememberOption(index) => {
                let option = self.permission.remember_options.get(index);
                let many = option.is_some_and(|option| option.rules.len() > 1);
                match (option.map(|option| option.scope), many) {
                    (Some(PermissionRememberScope::Hosts), false) => "always allow this host",
                    (Some(PermissionRememberScope::Hosts), true) => "always allow these hosts",
                    (_, false) => "always allow this URL",
                    (_, true) => "always allow these URLs",
                }
            }
            PermissionChoice::Deny if self.plain() => "deny",
            PermissionChoice::Deny => "deny once",
            PermissionChoice::DenyBatch => "deny batch",
            PermissionChoice::RememberDeny => "remember deny",
        }
    }

    fn focused_choice(&self) -> PermissionChoice {
        self.choices()
            .get(self.focused_action)
            .copied()
            .unwrap_or(PermissionChoice::Deny)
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
        matches!(
            self.focused_choice(),
            PermissionChoice::Approve
                | PermissionChoice::ApproveBatch
                | PermissionChoice::RememberAllow
                | PermissionChoice::RememberOption(_)
        )
    }

    /// Return the currently focused action label.
    #[must_use]
    pub fn focused_label(&self) -> &'static str {
        self.choice_label(self.focused_choice())
    }

    /// Handle one semantic permission-dialog action.
    pub fn handle_action(&mut self, action: PermissionAction) -> PermissionDialogOutcome {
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
            PermissionAction::PermissionDeny | PermissionAction::SelectCancel => {
                PermissionDialogOutcome::Resolve(Self::resolution(false, false, false, "deny"))
            }
            PermissionAction::SelectConfirm => {
                PermissionDialogOutcome::Resolve(self.focused_resolution())
            }
            PermissionAction::Other => PermissionDialogOutcome::Ignored,
        }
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

    fn focused_resolution(&self) -> PermissionDialogResolution {
        PermissionDialogResolution {
            approved: self.focused_approval(),
            remember: self.focused_remember(),
            apply_to_batch: self.focused_batch(),
            remember_option: match self.focused_choice() {
                PermissionChoice::RememberOption(index) => Some(index),
                _ => None,
            },
            label: self.focused_label(),
        }
    }

    /// Focus one action by zero-based index and return its resolution.
    #[must_use]
    pub fn activate_action(&mut self, index: usize) -> Option<PermissionDialogResolution> {
        if !self.focus_action(index) {
            return None;
        }
        Some(self.focused_resolution())
    }

    /// Focus one action by zero-based index.
    ///
    /// Returns whether the requested action exists.
    pub fn focus_action(&mut self, index: usize) -> bool {
        if index >= self.action_count() {
            return false;
        }
        self.focused_action = index;
        true
    }

    /// Focus next action.
    pub fn focus_next(&mut self) {
        self.focused_action = self.focused_action.saturating_add(1) % self.action_count();
    }

    /// Focus previous action.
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

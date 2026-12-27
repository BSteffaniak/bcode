//! Onboarding/setup-map TUI view models and shell helpers.

use bcode_settings::{
    ReconciledSetupSection, SettingsDbHealth, SettingsDegradedPanel, SettingsError, SettingsStore,
    SetupConfigSummary, SetupMapSnapshot, SetupReadinessReport, SetupReconciliationInput,
    SetupSectionId, SetupSectionStatus, settings_degraded_panel,
};
use bmux_tui_components::stepper::{StepItem, StepStatus};

use crate::setup_board::{
    BoardConnection, BoardSpot, SetupBoard, SetupBoardOutcome, SetupBoardState,
};

/// First of the notes that end with configuration lines: a small terminal cuts the lines off.
const SEE_LINES: &str = "Run `bcode auth status` to see the lines to add.";

/// The same for a choice that is not in effect, which `bcode auth status` does not declare.
const SEE_LINES_OF_UNUSED: &str =
    "Run `bcode login PROVIDER` or `bcode provider configure bedrock` to see the lines to add.";

/// The steps that the setup offers, in order. Every one of them does something in place.
pub const SETUP_STEPS: [SetupSectionId; 6] = [
    SetupSectionId::Providers,
    SetupSectionId::Models,
    SetupSectionId::Permissions,
    SetupSectionId::Theme,
    SetupSectionId::Imports,
    SetupSectionId::Launch,
];

/// First-run onboarding shell state for the setup-map vertical slice.
#[derive(Debug, Clone)]
pub struct OnboardingShell {
    sections: Vec<ReconciledSetupSection>,
    focused_index: usize,
    status_message: Option<String>,
    pending_confirmation: Option<OnboardingPendingConfirmation>,
    board_state: SetupBoardState,
    credential_discovery_enabled: bool,
    /// What selects the model, or what the last apply saved outside the configuration.
    notes: Vec<String>,
    static_plugins: fn() -> Vec<bcode_plugin::StaticBundledPlugin>,
}

/// Automated onboarding walkthrough smoke-test report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnboardingWalkthroughReport {
    /// Initial focused setup section.
    pub initial_section: SetupSectionId,
    /// Focused section after moving next.
    pub next_section: SetupSectionId,
    /// Focused section after moving back.
    pub previous_section: SetupSectionId,
    /// Number of BMUX stepper items produced.
    pub step_count: usize,
    /// Compact text map rendered during the walkthrough.
    pub rendered_map: String,
    /// Whether persisted focus survived reload.
    pub persisted_focus_reloaded: bool,
}

/// High-level onboarding input actions handled by the setup-map shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnboardingInputAction {
    /// Move focus to the next setup section.
    Next,
    /// Move focus to the previous setup section.
    Previous,
    /// Persist/currently select the focused section.
    Select,
    /// Toggle the `openai-compatible` draft provider.
    ToggleProvider,
    /// Toggle/select a draft auth profile/subscription.
    ToggleAuthProfile,
    /// Select a draft model profile.
    SelectModelProfile,
    /// Cycle the draft permission preset.
    CyclePermissionPreset,
    /// Mark session import reviewed.
    ReviewSessionImport,
    /// Mark plugins reviewed.
    ReviewPlugins,
    /// Request confirmation to apply the generated setup plan.
    ApplyPlan,
    /// Confirm a pending modal/confirmation action.
    Confirm,
    /// Cancel a pending modal/confirmation action.
    CancelConfirmation,
    /// Mark the focused setup section complete.
    Complete,
    /// Mark the focused setup section skipped.
    Skip,
    /// Request launch; first-run completion is not recorded by this action.
    Launch,
    /// Quit/close onboarding.
    Quit,
}

/// Outcome of handling an onboarding input action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnboardingActionOutcome {
    /// Focus moved to another section.
    FocusChanged(SetupSectionId),
    /// Focus was persisted, a draft choice for the section was saved, or the plan was applied.
    Selected(SetupSectionId),
    /// Focused section was marked complete.
    Completed(SetupSectionId),
    /// Focused section was skipped.
    Skipped(SetupSectionId),
    /// Launch was requested; effective setup still has to be checked.
    LaunchReady,
    /// Onboarding should close.
    Quit,
    /// No section outcome; the pending confirmation or status message may still have changed.
    Ignored,
}

/// Pending modal/confirmation action in the onboarding shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnboardingPendingConfirmation {
    /// Confirmation title.
    pub title: String,
    /// Confirmation body.
    pub body: String,
    /// Action to run when confirmed.
    pub action: OnboardingInputAction,
}

/// Story/detail content for a setup-map section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnboardingSectionDetail {
    /// Section id.
    pub section_id: SetupSectionId,
    /// Display title.
    pub title: String,
    /// Short story explaining why this section matters.
    pub story: String,
    /// User-facing status label.
    pub status: String,
    /// Suggested actions for this section.
    pub actions: Vec<String>,
    /// Where the model selection comes from, or what the last apply saved. The same in every
    /// section.
    pub notes: Vec<String>,
}

/// Text render snapshot for the onboarding setup shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnboardingRenderModel {
    /// Setup-map lines.
    pub map_lines: Vec<String>,
    /// Focused section detail/story panel.
    pub focused_detail: OnboardingSectionDetail,
    /// Footer/help lines.
    pub footer_lines: Vec<String>,
    /// Optional degraded settings-state panel.
    pub degraded_panel: Option<SettingsDegradedPanel>,
    /// Optional readiness report.
    pub readiness_report: Option<SetupReadinessReport>,
    /// Optional pending confirmation/modal state.
    pub pending_confirmation: Option<OnboardingPendingConfirmation>,
}

impl OnboardingRenderModel {
    /// Return this render model as a single string for snapshot/smoke validation.
    #[must_use]
    pub fn snapshot_text(&self) -> String {
        let mut lines = self.map_lines.clone();
        lines.extend(self.footer_lines.clone());
        lines.extend(self.focused_detail.notes.clone());
        if let Some(panel) = &self.degraded_panel {
            lines.push(panel.message.clone());
        }
        if let Some(report) = &self.readiness_report {
            lines.extend(
                report
                    .items
                    .iter()
                    .map(|item| format!("{}: {}", item.section_id.as_str(), item.title)),
            );
        }
        if let Some(confirmation) = &self.pending_confirmation {
            lines.push(format!("confirm: {}", confirmation.title));
            lines.push(confirmation.body.clone());
        }
        lines.join("\n")
    }

    /// Whether this render model has enough structure for the polished setup-map layout.
    #[must_use]
    pub const fn has_visual_composition(&self) -> bool {
        !self.map_lines.is_empty()
            && !self.focused_detail.title.is_empty()
            && !self.focused_detail.story.is_empty()
            && !self.focused_detail.actions.is_empty()
            && self.footer_lines.len() >= 2
    }

    /// Audit this render model for obvious secret material.
    #[must_use]
    pub fn secret_audit(&self) -> bcode_settings::SecretAuditReport {
        bcode_settings::audit_no_secret_material("onboarding-render", &self.snapshot_text())
    }
}

impl OnboardingShell {
    /// Build the onboarding shell from persisted settings DB state and real config summary.
    ///
    /// # Errors
    ///
    /// Returns an error when onboarding section state cannot be loaded.
    pub fn load(
        store: &SettingsStore,
        config_summary: &SetupConfigSummary,
    ) -> Result<Self, SettingsError> {
        let persisted_sections = store.onboarding_sections()?;
        let progress = store.onboarding_progress()?;
        let mut input = config_summary.reconciliation_input();
        input.current_section = progress
            .and_then(|progress| progress.last_section)
            .as_deref()
            .and_then(setup_section_id_from_str);
        Ok(Self::from_reconciliation(&persisted_sections, &input))
    }

    /// Build the onboarding shell from persisted section metadata and reconciliation facts.
    #[must_use]
    pub fn from_reconciliation(
        persisted_sections: &[bcode_settings::OnboardingSection],
        input: &SetupReconciliationInput,
    ) -> Self {
        let mut snapshot = SetupMapSnapshot::from_reconciliation(persisted_sections, input);
        snapshot
            .sections
            .retain(|section| SETUP_STEPS.contains(&section.section_id));
        let focused_index = snapshot
            .sections
            .iter()
            .position(|section| section.status == SetupSectionStatus::Current)
            .unwrap_or_default();
        let focused_section_id = snapshot
            .sections
            .get(focused_index)
            .map_or(SetupSectionId::Welcome, |section| section.section_id);
        Self {
            sections: snapshot.sections,
            focused_index,
            status_message: None,
            pending_confirmation: None,
            board_state: SetupBoardState::new(focused_section_id),
            credential_discovery_enabled: false,
            notes: Vec::new(),
            static_plugins: crate::static_bundled_plugins,
        }
    }

    /// Return whether a confirmation is currently being reviewed.
    #[must_use]
    pub const fn has_pending_confirmation(&self) -> bool {
        self.pending_confirmation.is_some()
    }

    /// Set the resolved allowance for presenting automatic credential discoveries; `false`
    /// until set.
    pub const fn set_credential_discovery_enabled(&mut self, enabled: bool) {
        self.credential_discovery_enabled = enabled;
    }

    /// Leave out the start of a conversation and what belongs to it, for a setup that runs inside
    /// a conversation.
    pub fn offer_no_start(&mut self) {
        let focused = self.focused_section();
        self.sections.retain(|section| {
            !matches!(
                section.section_id,
                SetupSectionId::Permissions | SetupSectionId::Launch
            )
        });
        self.focused_index = 0;
        self.focus_section(focused);
        self.mark_current_focus();
    }

    /// Whether the setup has the step.
    #[must_use]
    pub fn offers(&self, section_id: SetupSectionId) -> bool {
        self.sections
            .iter()
            .any(|section| section.section_id == section_id)
    }

    /// Show which model and account `config` selects, and where that choice comes from.
    pub fn show_selection(&mut self, config: &bcode_config::BcodeConfig) {
        self.notes =
            bcode_config::startup::explain(config, &bcode_config::ProcessConfigEnvironment)
                .unwrap_or_else(|error| {
                    vec![format!("The model selection cannot be shown: {error}")]
                });
        if self.notes.len() > 1 {
            self.notes.insert(0, SEE_LINES.to_owned());
        }
    }

    /// What selects the model, or what the last apply saved outside the configuration.
    #[must_use]
    pub fn notes(&self) -> &[String] {
        &self.notes
    }

    /// Return reconciled setup sections.
    #[must_use]
    pub fn sections(&self) -> &[ReconciledSetupSection] {
        &self.sections
    }

    /// Return status for a setup section.
    #[must_use]
    pub fn section_status(&self, section_id: SetupSectionId) -> SetupSectionStatus {
        self.sections
            .iter()
            .find(|section| section.section_id == section_id)
            .map_or(SetupSectionStatus::Unvisited, |section| section.status)
    }

    /// Return the currently focused setup section.
    #[must_use]
    pub fn focused_section(&self) -> SetupSectionId {
        self.sections
            .get(self.focused_index)
            .map_or(SetupSectionId::Welcome, |section| section.section_id)
    }

    /// Display feedback without recording setup completion.
    pub fn set_status_message(&mut self, message: String) {
        self.status_message = Some(message);
    }

    /// Move focus to the next setup section.
    pub fn focus_next(&mut self) {
        if self.sections.is_empty() {
            return;
        }
        self.focused_index = (self.focused_index + 1).min(self.sections.len().saturating_sub(1));
        self.mark_current_focus();
    }

    /// Move focus to the previous setup section.
    pub fn focus_previous(&mut self) {
        self.focused_index = self.focused_index.saturating_sub(1);
        self.mark_current_focus();
    }

    /// Persist the current focus as a visited onboarding section.
    ///
    /// # Errors
    ///
    /// Returns an error when the settings store cannot persist resume state.
    pub fn persist_focus(
        &self,
        store: &SettingsStore,
        visited_at_ms: u64,
    ) -> Result<(), SettingsError> {
        store.visit_onboarding_section(self.focused_section(), visited_at_ms)
    }

    /// Return the latest user-facing shell status message.
    #[must_use]
    pub fn status_message(&self) -> Option<&str> {
        self.status_message.as_deref()
    }

    /// Mark the focused section complete locally and persist it.
    ///
    /// # Errors
    ///
    /// Returns an error when section completion cannot be persisted.
    pub fn complete_focused_section(
        &mut self,
        store: &SettingsStore,
        completed_at_ms: u64,
    ) -> Result<(), SettingsError> {
        let section_id = self.focused_section();
        store.complete_onboarding_section(section_id, completed_at_ms)?;
        if let Some(section) = self.sections.get_mut(self.focused_index) {
            section.status = SetupSectionStatus::Complete;
            section.visited = true;
        }
        self.status_message = Some(format!(
            "{} marked complete",
            setup_section_label(section_id)
        ));
        Ok(())
    }

    /// Mark the focused section skipped locally and persist it.
    ///
    /// # Errors
    ///
    /// Returns an error when section skip state cannot be persisted.
    pub fn skip_focused_section(
        &mut self,
        store: &SettingsStore,
        skipped_at_ms: u64,
    ) -> Result<(), SettingsError> {
        let section_id = self.focused_section();
        store.skip_onboarding_section(section_id, skipped_at_ms)?;
        if let Some(section) = self.sections.get_mut(self.focused_index) {
            section.status = SetupSectionStatus::Skipped;
            section.visited = true;
        }
        self.status_message = Some(format!("{} skipped", setup_section_label(section_id)));
        Ok(())
    }

    /// Set the status message for a launch request. First-run completion is not recorded.
    ///
    /// # Errors
    ///
    /// Currently never returns an error.
    pub fn launch_from_onboarding(
        &mut self,
        _store: &SettingsStore,
        _completed_at_ms: u64,
    ) -> Result<(), SettingsError> {
        self.status_message = Some("Checking effective setup before starting a session".to_owned());
        Ok(())
    }

    /// Handle a high-level onboarding input action.
    ///
    /// Confirming a pending apply also writes the draft's providers to the user configuration.
    ///
    /// # Errors
    ///
    /// Returns an error when the action's section state or draft choice cannot be read or
    /// persisted, or when a step after writing the confirmed setup plan to the user configuration
    /// fails. A plan that cannot be written there only sets the status message.
    pub fn handle_action(
        &mut self,
        action: OnboardingInputAction,
        store: &SettingsStore,
        at_ms: u64,
    ) -> Result<OnboardingActionOutcome, SettingsError> {
        match action {
            OnboardingInputAction::Next | OnboardingInputAction::Previous => {
                Ok(self.handle_navigation_action(action))
            }
            OnboardingInputAction::Select => self.handle_select_action(store, at_ms),
            OnboardingInputAction::ToggleProvider
            | OnboardingInputAction::ToggleAuthProfile
            | OnboardingInputAction::SelectModelProfile
            | OnboardingInputAction::CyclePermissionPreset
            | OnboardingInputAction::ReviewSessionImport
            | OnboardingInputAction::ReviewPlugins => {
                self.handle_draft_action(action, store, at_ms)
            }
            OnboardingInputAction::ApplyPlan => Ok(self.request_apply_confirmation()),
            OnboardingInputAction::Confirm => self.confirm_pending_action(store, at_ms),
            OnboardingInputAction::CancelConfirmation => {
                self.pending_confirmation = None;
                self.status_message = Some("confirmation cancelled".to_owned());
                Ok(OnboardingActionOutcome::Ignored)
            }
            OnboardingInputAction::Complete
            | OnboardingInputAction::Skip
            | OnboardingInputAction::Launch => self.handle_completion_action(action, store, at_ms),
            OnboardingInputAction::Quit => Ok(OnboardingActionOutcome::Quit),
        }
    }

    fn handle_navigation_action(
        &mut self,
        action: OnboardingInputAction,
    ) -> OnboardingActionOutcome {
        match action {
            OnboardingInputAction::Next => self.focus_next(),
            OnboardingInputAction::Previous => self.focus_previous(),
            _ => {}
        }
        OnboardingActionOutcome::FocusChanged(self.focused_section())
    }

    fn handle_select_action(
        &mut self,
        store: &SettingsStore,
        at_ms: u64,
    ) -> Result<OnboardingActionOutcome, SettingsError> {
        self.persist_focus(store, at_ms)?;
        self.status_message = Some(format!(
            "{} selected",
            setup_section_label(self.focused_section())
        ));
        Ok(OnboardingActionOutcome::Selected(self.focused_section()))
    }

    fn handle_draft_action(
        &mut self,
        action: OnboardingInputAction,
        store: &SettingsStore,
        at_ms: u64,
    ) -> Result<OnboardingActionOutcome, SettingsError> {
        match action {
            OnboardingInputAction::ToggleProvider => self.toggle_provider(store, at_ms),
            OnboardingInputAction::ToggleAuthProfile => self.toggle_auth_profile(store, at_ms),
            OnboardingInputAction::SelectModelProfile => self.select_model_profile(store, at_ms),
            OnboardingInputAction::CyclePermissionPreset => {
                self.cycle_permission_preset(store, at_ms)
            }
            OnboardingInputAction::ReviewSessionImport => self.review_session_import(store, at_ms),
            OnboardingInputAction::ReviewPlugins => self.review_plugins(store, at_ms),
            _ => Ok(OnboardingActionOutcome::Ignored),
        }
    }

    fn toggle_provider(
        &mut self,
        store: &SettingsStore,
        at_ms: u64,
    ) -> Result<OnboardingActionOutcome, SettingsError> {
        let draft = store.toggle_draft_provider("openai-compatible", at_ms)?;
        self.status_message = Some(format!(
            "selected providers: {}",
            draft
                .providers
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        ));
        Ok(OnboardingActionOutcome::Selected(SetupSectionId::Providers))
    }

    fn toggle_auth_profile(
        &mut self,
        store: &SettingsStore,
        at_ms: u64,
    ) -> Result<OnboardingActionOutcome, SettingsError> {
        let draft = store.toggle_draft_auth_profile("default", at_ms)?;
        self.status_message = Some(format!(
            "selected auth profiles: {}",
            draft
                .auth_profiles
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        ));
        Ok(OnboardingActionOutcome::Selected(
            SetupSectionId::SecureVault,
        ))
    }

    fn select_model_profile(
        &mut self,
        store: &SettingsStore,
        at_ms: u64,
    ) -> Result<OnboardingActionOutcome, SettingsError> {
        let draft = store.select_draft_model_profile("default", at_ms)?;
        self.status_message = Some(format!(
            "selected model profile: {}",
            draft.model_profile.unwrap_or_else(|| "default".to_owned())
        ));
        Ok(OnboardingActionOutcome::Selected(SetupSectionId::Models))
    }

    fn cycle_permission_preset(
        &mut self,
        store: &SettingsStore,
        at_ms: u64,
    ) -> Result<OnboardingActionOutcome, SettingsError> {
        let draft = store.cycle_draft_permission_preset(at_ms)?;
        self.status_message = Some(format!(
            "permission preset: {}",
            draft
                .permission_preset
                .unwrap_or_else(|| "balanced".to_owned())
        ));
        Ok(OnboardingActionOutcome::Selected(
            SetupSectionId::Permissions,
        ))
    }

    fn review_session_import(
        &mut self,
        store: &SettingsStore,
        at_ms: u64,
    ) -> Result<OnboardingActionOutcome, SettingsError> {
        let mut draft = store.onboarding_draft_setup()?;
        draft.session_import_reviewed = true;
        store.save_onboarding_draft_setup(&draft, at_ms)?;
        self.status_message = Some("session import reviewed".to_owned());
        Ok(OnboardingActionOutcome::Selected(SetupSectionId::Imports))
    }

    fn review_plugins(
        &mut self,
        store: &SettingsStore,
        at_ms: u64,
    ) -> Result<OnboardingActionOutcome, SettingsError> {
        let mut draft = store.onboarding_draft_setup()?;
        draft.plugins_reviewed = true;
        store.save_onboarding_draft_setup(&draft, at_ms)?;
        self.status_message = Some("plugin setup reviewed".to_owned());
        Ok(OnboardingActionOutcome::Selected(SetupSectionId::Plugins))
    }

    fn request_apply_confirmation(&mut self) -> OnboardingActionOutcome {
        self.pending_confirmation = Some(OnboardingPendingConfirmation {
            title: "Apply setup plan?".to_owned(),
            body: "Bcode will persist onboarding metadata, run secure imports only when explicitly requested, and reconcile actual config/auth state after apply. Confirm or cancel the reviewed plan.".to_owned(),
            action: OnboardingInputAction::ApplyPlan,
        });
        self.status_message = Some("confirm setup apply".to_owned());
        OnboardingActionOutcome::Ignored
    }

    fn confirm_pending_action(
        &mut self,
        store: &SettingsStore,
        at_ms: u64,
    ) -> Result<OnboardingActionOutcome, SettingsError> {
        let Some(confirmation) = self.pending_confirmation.take() else {
            self.status_message = Some("nothing to confirm".to_owned());
            return Ok(OnboardingActionOutcome::Ignored);
        };
        match confirmation.action {
            OnboardingInputAction::ApplyPlan => self.handle_apply_plan_action(store, at_ms),
            _ => Ok(OnboardingActionOutcome::Ignored),
        }
    }

    fn handle_apply_plan_action(
        &mut self,
        store: &SettingsStore,
        at_ms: u64,
    ) -> Result<OnboardingActionOutcome, SettingsError> {
        let draft = store.onboarding_draft_setup()?;
        let detection_entries = if self.credential_discovery_enabled {
            store.detection_cache_entries()?
        } else {
            Vec::new()
        };
        let secure_import_plans =
            bcode_settings::secure_import_plans_from_detection(&detection_entries);
        let applied_draft = match apply_draft_to_user_config(&draft, self.static_plugins) {
            Ok(applied) => applied,
            Err(error) => {
                // Keep the setup open, so that the file can be corrected and the plan applied again.
                self.status_message = Some(format!("Setup plan not applied: {error}"));
                return Ok(OnboardingActionOutcome::Ignored);
            }
        };
        let config = bcode_config::load_config()?;
        let plan = bcode_settings::generate_setup_plan_from_draft(
            &draft,
            &secure_import_plans,
            &bcode_settings::SetupConfigSummary::from_config(&config),
        );
        let applied = store.apply_setup_plan(&plan, at_ms)?;
        let reconciliation = store
            .reconcile_setup_apply_with_discovery(&config, self.credential_discovery_enabled)?;
        store.put_control_state(
            "setup.last_apply_reconciliation",
            &serde_json::to_value(&reconciliation)?,
            at_ms,
        )?;
        let mut message = format!(
            "applied {} setup actions; {} actions need external/domain follow-up",
            applied.applied_actions.len(),
            applied.skipped_actions.len()
        );
        for note in applied_draft.selection_notes {
            message.push_str(". ");
            message.push_str(note.trim_end_matches('.'));
        }
        if let Some(saved) = applied_draft.saved_in_state {
            // The status is one line; the details stay in the section panel.
            message = format!(
                "Your configuration is read-only; the choice was saved in Bcode's state. {} {message}",
                saved.effect()
            );
            let see_lines = if saved.origin == bcode_config::startup::SelectionOrigin::Remembered {
                SEE_LINES
            } else {
                SEE_LINES_OF_UNUSED
            };
            self.notes = vec![see_lines.to_owned()];
            self.notes.extend(saved.messages());
        } else {
            self.show_selection(&config);
        }
        self.status_message = Some(message);
        Ok(OnboardingActionOutcome::Selected(SetupSectionId::Launch))
    }

    fn handle_completion_action(
        &mut self,
        action: OnboardingInputAction,
        store: &SettingsStore,
        at_ms: u64,
    ) -> Result<OnboardingActionOutcome, SettingsError> {
        match action {
            OnboardingInputAction::Complete => {
                let section_id = self.focused_section();
                self.complete_focused_section(store, at_ms)?;
                Ok(OnboardingActionOutcome::Completed(section_id))
            }
            OnboardingInputAction::Skip => {
                let section_id = self.focused_section();
                self.skip_focused_section(store, at_ms)?;
                Ok(OnboardingActionOutcome::Skipped(section_id))
            }
            OnboardingInputAction::Launch => {
                self.launch_from_onboarding(store, at_ms)?;
                Ok(OnboardingActionOutcome::LaunchReady)
            }
            _ => Ok(OnboardingActionOutcome::Ignored),
        }
    }

    /// Focus one visible setup-list row without interpreting board geometry.
    pub fn focus_section_index(&mut self, index: usize) {
        if index < self.sections.len() {
            self.focused_index = index;
            self.mark_current_focus();
            self.board_state.focused = self.sections[index].section_id;
        }
    }

    /// Focus a step.
    pub fn focus_section(&mut self, section_id: SetupSectionId) {
        if let Some(index) = self
            .sections
            .iter()
            .position(|section| section.section_id == section_id)
        {
            self.focus_section_index(index);
        }
    }

    /// Return board component state.
    #[must_use]
    pub const fn board_state(&self) -> &SetupBoardState {
        &self.board_state
    }

    /// Render the setup board in `area`.
    pub fn render_board(
        &self,
        area: bmux_tui::geometry::Rect,
        frame: &mut bmux_tui::paint::PaintCx<'_, '_>,
        theme: &super::theme::PresentedTheme,
    ) {
        let spots = self.board_spots();
        let connections = onboarding_board_connections();
        SetupBoard::new(&spots, &connections)
            .theme(theme)
            .render(area, &self.board_state, frame);
    }

    /// Handle board map input.
    pub fn handle_board_event(
        &mut self,
        area: bmux_tui::geometry::Rect,
        event: &bmux_tui::event::Event,
        keymap: &super::keymap::BmuxKeyMap,
    ) -> SetupBoardOutcome {
        let spots = self.board_spots();
        let connections = onboarding_board_connections();
        let outcome = SetupBoard::new(&spots, &connections).handle_event_with_keymap(
            area,
            &mut self.board_state,
            event,
            keymap,
        );
        if let SetupBoardOutcome::Selected(section_id) | SetupBoardOutcome::Focused(section_id) =
            outcome
            && let Some(index) = self
                .sections
                .iter()
                .position(|section| section.section_id == section_id)
        {
            self.focused_index = index;
            self.mark_current_focus();
            self.board_state.focused = section_id;
        }
        outcome
    }

    /// Return structured board spots for the setup map.
    #[must_use]
    pub fn board_spots(&self) -> Vec<BoardSpot> {
        self.sections
            .iter()
            .map(|section| {
                BoardSpot::new(
                    section.section_id,
                    setup_section_title(section.section_id),
                    setup_section_label(section.section_id),
                    section.status,
                )
                .layer(setup_section_layer(section.section_id))
            })
            .collect()
    }

    /// Return BMUX stepper items for rendering the setup map with existing primitives.
    #[must_use]
    pub fn step_items(&self) -> Vec<StepItem<'static>> {
        self.sections
            .iter()
            .map(|section| {
                StepItem::new(
                    section.section_id.as_str(),
                    setup_section_label(section.section_id),
                )
                .status(step_status(section.status))
            })
            .collect()
    }

    /// Render a compact text map for smoke tests and fallback displays.
    #[must_use]
    pub fn render_text_map(&self) -> String {
        SetupMapSnapshot {
            sections: self.sections.clone(),
        }
        .render_text_map()
    }

    /// Build a text render model for onboarding/control-center shell rendering.
    #[must_use]
    pub fn render_model(
        &self,
        health: &SettingsDbHealth,
        readiness_report: Option<SetupReadinessReport>,
    ) -> OnboardingRenderModel {
        let map_lines = self
            .sections
            .iter()
            .map(|section| {
                format!(
                    "{} [{}]{}",
                    setup_section_label(section.section_id),
                    section.status.as_str(),
                    if section.visited { " ✓" } else { "" }
                )
            })
            .collect();
        OnboardingRenderModel {
            map_lines,
            focused_detail: self.focused_detail(),
            footer_lines: vec![
                "Navigate setup sections; select a section to review its available actions."
                    .to_owned(),
                self.status_message.clone().unwrap_or_else(|| {
                    "Setup state is persisted locally and user config remains TOML-backed."
                        .to_owned()
                }),
            ],
            degraded_panel: (!matches!(health, SettingsDbHealth::Available))
                .then(|| settings_degraded_panel(health)),
            readiness_report,
            pending_confirmation: self.pending_confirmation.clone(),
        }
    }

    /// Build detail/story content for the focused setup section.
    #[must_use]
    pub fn focused_detail(&self) -> OnboardingSectionDetail {
        let section_id = self.focused_section();
        let status = self
            .sections
            .get(self.focused_index)
            .map_or(SetupSectionStatus::Unvisited, |section| section.status);
        OnboardingSectionDetail {
            section_id,
            title: setup_section_label(section_id).to_owned(),
            story: setup_section_story(section_id).to_owned(),
            status: status.as_str().to_owned(),
            actions: setup_section_actions(section_id)
                .iter()
                .map(ToString::to_string)
                .collect(),
            notes: self.notes.clone(),
        }
    }

    /// Run a non-interactive first-run walkthrough smoke test, which records a section visit
    /// in `store`.
    ///
    /// # Errors
    ///
    /// Returns an error when focus persistence or reload fails.
    pub fn smoke_walkthrough(
        store: &SettingsStore,
        config_summary: &SetupConfigSummary,
        visited_at_ms: u64,
    ) -> Result<OnboardingWalkthroughReport, SettingsError> {
        let mut shell = Self::load(store, config_summary)?;
        let initial_section = shell.focused_section();
        let rendered_map = shell.render_text_map();
        let step_count = shell.step_items().len();
        shell.focus_next();
        let next_section = shell.focused_section();
        shell.persist_focus(store, visited_at_ms)?;
        let reloaded = Self::load(store, config_summary)?;
        let persisted_focus_reloaded = reloaded.focused_section() == next_section;
        shell.focus_previous();
        let previous_section = shell.focused_section();
        Ok(OnboardingWalkthroughReport {
            initial_section,
            next_section,
            previous_section,
            step_count,
            rendered_map,
            persisted_focus_reloaded,
        })
    }

    fn mark_current_focus(&mut self) {
        let focused = self.focused_section();
        for section in &mut self.sections {
            if section.section_id == focused {
                section.status = SetupSectionStatus::Current;
                section.visited = true;
            } else if section.status == SetupSectionStatus::Current {
                section.status = if section.visited {
                    SetupSectionStatus::Visited
                } else {
                    SetupSectionStatus::Unvisited
                };
            }
        }
    }
}

/// Return the title for a setup section.
#[must_use]
pub const fn setup_section_title(section_id: SetupSectionId) -> &'static str {
    match section_id {
        SetupSectionId::Welcome => "Welcome",
        SetupSectionId::Detection => "Detection",
        SetupSectionId::SecureVault => "Secure Vault",
        SetupSectionId::Providers => "Account",
        SetupSectionId::Models => "Model",
        SetupSectionId::Permissions => "Permissions",
        SetupSectionId::Theme => "Theme",
        SetupSectionId::Imports => "Import sessions",
        SetupSectionId::Plugins => "Plugins",
        SetupSectionId::Launch => "Start",
    }
}

const fn setup_section_layer(section_id: SetupSectionId) -> u16 {
    match section_id {
        SetupSectionId::Welcome => 0,
        SetupSectionId::Detection | SetupSectionId::SecureVault | SetupSectionId::Providers => 1,
        SetupSectionId::Models => 2,
        SetupSectionId::Permissions
        | SetupSectionId::Theme
        | SetupSectionId::Imports
        | SetupSectionId::Plugins => 3,
        SetupSectionId::Launch => 4,
    }
}

fn onboarding_board_connections() -> Vec<BoardConnection> {
    vec![
        BoardConnection::new(SetupSectionId::Welcome, SetupSectionId::Detection),
        BoardConnection::new(SetupSectionId::Welcome, SetupSectionId::SecureVault),
        BoardConnection::new(SetupSectionId::Welcome, SetupSectionId::Providers),
        BoardConnection::new(SetupSectionId::Detection, SetupSectionId::Models),
        BoardConnection::new(SetupSectionId::SecureVault, SetupSectionId::Models),
        BoardConnection::new(SetupSectionId::Providers, SetupSectionId::Models),
        BoardConnection::new(SetupSectionId::Models, SetupSectionId::Permissions),
        BoardConnection::new(SetupSectionId::Models, SetupSectionId::Imports),
        BoardConnection::new(SetupSectionId::Models, SetupSectionId::Plugins),
        BoardConnection::new(SetupSectionId::Imports, SetupSectionId::Launch),
    ]
}

const fn setup_section_label(section_id: SetupSectionId) -> &'static str {
    setup_section_title(section_id)
}

/// Return the story copy for a setup section.
#[must_use]
pub const fn setup_section_story(section_id: SetupSectionId) -> &'static str {
    match section_id {
        SetupSectionId::Welcome => {
            "Connect a provider and choose a model to get started. Optional settings can be revisited later."
        }
        SetupSectionId::Detection => {
            "Review existing configuration and, when enabled, detected credential sources. Detection does not verify connectivity."
        }
        SetupSectionId::SecureVault => {
            "Secure Vault keeps provider secrets out of plaintext config and guides them into sshenv-backed encrypted storage."
        }
        SetupSectionId::Providers => {
            "Sign in to a provider or add its key. Bcode keeps credentials in its encrypted vault."
        }
        SetupSectionId::Models => "Choose the model that new conversations start with.",
        SetupSectionId::Permissions => {
            "Choose when Bcode asks before it runs commands or changes files."
        }
        SetupSectionId::Theme => "Choose the colors of the terminal.",
        SetupSectionId::Imports => "Optional: copy sessions of other coding agents into Bcode.",
        SetupSectionId::Plugins => {
            "Review enabled plugins and disable capabilities you do not need."
        }
        SetupSectionId::Launch => "Check the setup and start the first conversation.",
    }
}

/// Return suggested actions for a setup section.
#[must_use]
pub const fn setup_section_actions(section_id: SetupSectionId) -> &'static [&'static str] {
    match section_id {
        SetupSectionId::Welcome => &["Review detected setup", "Choose quick or full setup"],
        SetupSectionId::Detection => &["Run bounded detection", "Inspect safe metadata"],
        SetupSectionId::SecureVault => {
            &["Import credentials securely", "Explain sshenv/device seal"]
        }
        SetupSectionId::Providers => &["Sign in", "Add a key"],
        SetupSectionId::Models => &["Choose a model"],
        SetupSectionId::Permissions => &["Choose a permission mode"],
        SetupSectionId::Theme => &["Choose a theme"],
        SetupSectionId::Imports => &["Search and import", "Skip"],
        SetupSectionId::Plugins => &["Review bundled plugins", "Disable unwanted plugins"],
        SetupSectionId::Launch => &["Check and start"],
    }
}

const fn step_status(status: SetupSectionStatus) -> StepStatus {
    match status {
        SetupSectionStatus::Current => StepStatus::Current,
        SetupSectionStatus::Complete | SetupSectionStatus::Secured => StepStatus::Complete,
        SetupSectionStatus::Recommended | SetupSectionStatus::NeedsAttention => StepStatus::Warning,
        SetupSectionStatus::Blocked => StepStatus::Error,
        SetupSectionStatus::Optional | SetupSectionStatus::Skipped => StepStatus::Disabled,
        SetupSectionStatus::Visited | SetupSectionStatus::Unvisited => StepStatus::Pending,
    }
}

fn setup_section_id_from_str(value: &str) -> Option<SetupSectionId> {
    SetupSectionId::all()
        .into_iter()
        .find(|section| section.as_str() == value)
}

/// What applying the draft's providers did.
#[derive(Default)]
struct AppliedDraft {
    /// What the setup commands tell the user about the account selection.
    selection_notes: Vec<String>,
    /// The choice in effect after a read-only configuration, which is the last provider's.
    saved_in_state: Option<bcode_config::SavedInState>,
}

fn apply_draft_to_user_config(
    draft: &bcode_settings::OnboardingDraftSetup,
    static_plugins: fn() -> Vec<bcode_plugin::StaticBundledPlugin>,
) -> Result<AppliedDraft, bcode_config::ConfigError> {
    let mut applied = AppliedDraft::default();
    for provider in &draft.providers {
        let result = match provider.as_str() {
            "openai-compatible" | "openrouter" | "xai" => {
                let provider_name = match provider.as_str() {
                    "openrouter" => "openrouter",
                    "xai" => "xai",
                    _ => "openai",
                };
                let account = draft
                    .auth_profiles
                    .iter()
                    .next()
                    .map_or("default", String::as_str);
                let written = bcode_config::set_openai_compatible_sshenv_auth_mode(
                    provider_name,
                    account.to_owned(),
                    bcode_config::default_auth_vault_path(),
                    draft.model_profile.clone(),
                    bcode_config::AuthMode::ApiKey,
                    None,
                );
                match written {
                    Err(bcode_config::ConfigError::ReadOnly { .. }) => {
                        crate::onboarding_state::remember_provider(
                            provider_name,
                            account,
                            draft.model_profile.as_deref(),
                            &static_plugins(),
                        )?
                    }
                    written => written?,
                }
            }
            "bedrock" => bcode_config::set_bedrock_model_profile(
                draft.model_profile.as_deref().unwrap_or("default"),
                "anthropic.claude-3-5-sonnet-20241022-v2:0",
                None,
                None,
                None,
                &[],
            )?,
            _ => continue,
        };
        applied.selection_notes.extend(result.selection_notes);
        applied.saved_in_state = result.saved_in_state;
    }
    Ok(applied)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_settings::OnboardingSection;

    fn isolated_config_store() -> (tempfile::TempDir, SettingsStore, std::path::PathBuf) {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let config_path = std::path::PathBuf::from(
            std::env::var_os("BCODE_CONFIG").expect("isolated child config"),
        );
        let store = SettingsStore::from_settings_db_path(temp.path().join("settings.db"));
        (temp, store, config_path)
    }

    #[test]
    fn shell_navigates_and_renders_step_items() {
        let persisted = vec![OnboardingSection {
            section_id: SetupSectionId::Providers.as_str().to_owned(),
            status: SetupSectionStatus::Visited.as_str().to_owned(),
            visited: true,
            visited_at_ms: Some(1),
            completed_at_ms: None,
            skipped_at_ms: None,
            dismissed: false,
        }];
        let input = SetupReconciliationInput {
            current_section: Some(SetupSectionId::Providers),
            ..SetupReconciliationInput::default()
        };
        let mut shell = OnboardingShell::from_reconciliation(&persisted, &input);

        assert_eq!(shell.focused_section(), SetupSectionId::Providers);
        assert!(
            shell
                .render_text_map()
                .starts_with("providers:current:visited")
        );
        shell.focus_next();
        assert_eq!(shell.focused_section(), SetupSectionId::Models);
        shell.focus_previous();
        assert_eq!(shell.focused_section(), SetupSectionId::Providers);
        assert_eq!(shell.step_items().len(), SETUP_STEPS.len());
    }

    #[test]
    fn shell_handles_actions_and_builds_render_model() {
        if std::env::var_os("BCODE_ONBOARDING_CONFIG_TEST_CHILD").is_none() {
            let root = tempfile::tempdir().expect("child config root");
            let status =
                std::process::Command::new(std::env::current_exe().expect("test executable"))
                    .args([
                        "--exact",
                        "onboarding::tests::shell_handles_actions_and_builds_render_model",
                        "--nocapture",
                    ])
                    .env("BCODE_ONBOARDING_CONFIG_TEST_CHILD", "1")
                    .env("BCODE_CONFIG", root.path().join("bcode.toml"))
                    .status()
                    .expect("isolated onboarding test");
            assert!(status.success());
            return;
        }
        check_shell_actions_and_render_model();
    }

    #[cfg(unix)]
    fn openai_compatible() -> Vec<bcode_plugin::StaticBundledPlugin> {
        vec![bcode_plugin::StaticBundledPlugin::from_definition(
            include_str!("../../../plugins/openai-compatible-provider-plugin/bcode-plugin.toml"),
            bcode_openai_compatible_provider_plugin::plugin_definition,
        )]
    }

    /// Toggle the provider, apply the plan and confirm it.
    #[cfg(unix)]
    fn apply_plan(shell: &mut OnboardingShell, store: &SettingsStore) -> OnboardingActionOutcome {
        shell
            .handle_action(OnboardingInputAction::ApplyPlan, store, 1)
            .expect("confirmation");
        shell
            .handle_action(OnboardingInputAction::Confirm, store, 2)
            .expect("applied plan")
    }

    #[cfg(unix)]
    #[test]
    fn a_plan_for_a_read_only_configuration_is_saved_in_state() {
        if std::env::var_os("BCODE_ONBOARDING_CONFIG_TEST_CHILD").is_none() {
            let root = tempfile::tempdir().expect("child config root");
            let status =
                std::process::Command::new(std::env::current_exe().expect("test executable"))
                    .args([
                        "--exact",
                        "onboarding::tests::a_plan_for_a_read_only_configuration_is_saved_in_state",
                        "--nocapture",
                    ])
                    .env("BCODE_ONBOARDING_CONFIG_TEST_CHILD", "1")
                    .env("BCODE_CONFIG", root.path().join("bcode.toml"))
                    .env("BCODE_STATE_DIR", root.path().join("state"))
                    .env_remove("BCODE_AUTH_SUBSCRIPTIONS")
                    .status()
                    .expect("isolated onboarding test");
            assert!(status.success());
            return;
        }
        check_read_only_plan();
    }

    #[cfg(unix)]
    fn check_read_only_plan() {
        const CONFIGURED: &str = "# from Nix\n[plugins]\nenabled = ['bcode.openai-compatible']\n";
        let (temp, store, config_path) = isolated_config_store();
        let generated = temp.path().join("generated.toml");
        let set = |text: &str| {
            let _ = std::fs::remove_file(&generated);
            std::fs::write(&generated, text).expect("generated config");
            let mut mode = std::fs::metadata(&generated)
                .expect("metadata")
                .permissions();
            mode.set_readonly(true);
            std::fs::set_permissions(&generated, mode).expect("read-only config");
        };
        set(CONFIGURED);
        std::os::unix::fs::symlink(&generated, &config_path).expect("linked config");

        let mut shell = OnboardingShell::load(&store, &SetupConfigSummary::default())
            .expect("shell should load");
        shell.static_plugins = openai_compatible;
        for action in [
            OnboardingInputAction::ToggleProvider,
            OnboardingInputAction::SelectModelProfile,
        ] {
            shell.handle_action(action, &store, 0).expect("draft");
        }
        assert_eq!(
            apply_plan(&mut shell, &store),
            OnboardingActionOutcome::Selected(SetupSectionId::Launch)
        );

        let status = shell.status_message().expect("status").to_owned();
        assert!(status.contains("saved in Bcode's state"), "{status}");
        assert!(status.contains("New sessions use it"), "{status}");
        assert_eq!(
            std::fs::read_to_string(&config_path).expect("config"),
            CONFIGURED
        );
        assert!(config_path.is_symlink());
        let config = bcode_config::load_config().expect("config loads");
        let selection = config.resolved_model_selection();
        assert_eq!(
            selection.provider_plugin_id.as_deref(),
            Some("bcode.openai-compatible")
        );
        assert_eq!(selection.auth_profile.as_deref(), Some("openai"));
        assert!(selection.model_id.is_some_and(|model| model != "default"));
        let shown = shell
            .render_model(&SettingsDbHealth::Available, None)
            .snapshot_text();
        for expected in [
            "startup.toml",
            "subscriptions.json",
            "[model]",
            "[auth.profiles.openai]",
        ] {
            assert!(shown.contains(expected), "{expected} in {shown}");
        }
        assert!(crate::onboarding_render::rendered(&shell, 80, 24).contains("bcode auth status"));
        // Another provider of a later plan gets an account of its own.
        let mut draft = store.onboarding_draft_setup().expect("draft");
        draft.providers = std::iter::once("xai".to_owned()).collect();
        store
            .save_onboarding_draft_setup(&draft, 3)
            .expect("second draft");
        apply_plan(&mut shell, &store);
        let second = bcode_config::load_config().expect("config loads");
        assert_eq!(
            second.resolved_model_selection().auth_profile.as_deref(),
            Some("xai")
        );
        // A setup opened later tells where the choice is from.
        shell.show_selection(&config);
        assert!(
            shell.notes[1].contains("saved by Bcode in"),
            "{:?}",
            shell.notes
        );

        // What the configuration selects wins, and the setup says so.
        set(&format!(
            "{CONFIGURED}[model]\nprovider_plugin_id = 'example.provider'\nmodel_id = 'declared'\n"
        ));
        apply_plan(&mut shell, &store);
        let status = shell.status_message().expect("status");
        assert!(
            status.contains("your configuration wins and selects example.provider / declared"),
            "{status}"
        );
        // `bcode auth status` shows the lines only for a remembered choice that is in effect.
        let shown = crate::onboarding_render::rendered(&shell, 80, 24);
        assert!(!shown.contains("bcode auth status"), "{shown}");
        assert!(shown.contains("bcode login PROVIDER"), "{shown}");
    }

    /// Applying to a file that cannot be written, when nothing can be saved in state either, says
    /// so and leaves the setup open. Here no plugin provides the draft's provider.
    fn check_read_only_apply(
        shell: &mut OnboardingShell,
        store: &SettingsStore,
        config_path: &std::path::Path,
    ) {
        let writable = std::fs::metadata(config_path)
            .expect("config metadata")
            .permissions();
        let mut read_only = writable.clone();
        read_only.set_readonly(true);
        std::fs::set_permissions(config_path, read_only).expect("read-only config");
        for action in [
            OnboardingInputAction::ApplyPlan,
            OnboardingInputAction::Confirm,
        ] {
            assert_eq!(
                shell.handle_action(action, store, 58).expect("no failure"),
                OnboardingActionOutcome::Ignored
            );
        }
        let status = shell.status_message.clone().expect("status message");
        assert!(status.contains("not applied"), "{status}");
        std::fs::set_permissions(config_path, writable).expect("writable config");
    }

    /// A selected account pool that belongs to a provider the setup does not choose.
    const FOREIGN_POOL: &str = "\n[model]\nauth_pool = 'theirs'\n[auth.pools.theirs]\nprovider_plugin_id = 'example.provider'\nprofiles = ['a']\n[auth.profiles.a]\nbackend = 'sshenv'\n";

    /// The plan is added to the file, and the setup says that the foreign pool was deselected.
    fn check_written_config(shell: &OnboardingShell, path: &std::path::Path, configured: &str) {
        let written = std::fs::read_to_string(path).expect("config should be written");
        assert!(written.starts_with(configured), "{written}");
        assert!(written.contains("bcode.openai-compatible"));
        assert!(written.contains("backend = \"sshenv\""));
        assert!(!written.contains("auth_pool"), "{written}");
        let status = shell.status_message().expect("setup reports the selection");
        assert!(status.contains("Account pool 'theirs'"), "{status}");
    }

    fn check_shell_actions_and_render_model() {
        let (_temp, store, config_path) = isolated_config_store();
        let summary = SetupConfigSummary::default();
        let mut shell = OnboardingShell::load(&store, &summary).expect("shell should load");

        assert_eq!(
            shell
                .handle_action(OnboardingInputAction::Next, &store, 50)
                .expect("next should succeed"),
            OnboardingActionOutcome::FocusChanged(SetupSectionId::Models)
        );
        assert_eq!(
            shell
                .handle_action(OnboardingInputAction::Select, &store, 51)
                .expect("select should persist"),
            OnboardingActionOutcome::Selected(SetupSectionId::Models)
        );
        assert_eq!(
            shell
                .handle_action(OnboardingInputAction::ToggleProvider, &store, 52)
                .expect("provider toggle should persist"),
            OnboardingActionOutcome::Selected(SetupSectionId::Providers)
        );
        assert_eq!(
            shell
                .handle_action(OnboardingInputAction::ToggleAuthProfile, &store, 53)
                .expect("auth toggle should persist"),
            OnboardingActionOutcome::Selected(SetupSectionId::SecureVault)
        );
        assert_eq!(
            shell
                .handle_action(OnboardingInputAction::SelectModelProfile, &store, 54)
                .expect("model selection should persist"),
            OnboardingActionOutcome::Selected(SetupSectionId::Models)
        );
        assert_eq!(
            shell
                .handle_action(OnboardingInputAction::CyclePermissionPreset, &store, 55)
                .expect("permission preset should persist"),
            OnboardingActionOutcome::Selected(SetupSectionId::Permissions)
        );
        assert_eq!(
            shell
                .handle_action(OnboardingInputAction::ReviewSessionImport, &store, 56)
                .expect("import review should persist"),
            OnboardingActionOutcome::Selected(SetupSectionId::Imports)
        );
        assert_eq!(
            shell
                .handle_action(OnboardingInputAction::ReviewPlugins, &store, 57)
                .expect("plugin review should persist"),
            OnboardingActionOutcome::Selected(SetupSectionId::Plugins)
        );
        let draft = store.onboarding_draft_setup().expect("draft should reload");
        assert!(draft.providers.contains("openai-compatible"));
        assert!(draft.auth_profiles.contains("default"));
        assert_eq!(draft.model_profile.as_deref(), Some("default"));
        assert_eq!(draft.permission_preset.as_deref(), Some("cautious"));
        let configured = "# mine\n[worktree]\nbranch_prefix = 'me/' # keep\n";
        std::fs::write(&config_path, format!("{configured}{FOREIGN_POOL}"))
            .expect("config fixture");
        check_read_only_apply(&mut shell, &store, &config_path);
        assert_eq!(
            shell
                .handle_action(OnboardingInputAction::ApplyPlan, &store, 58)
                .expect("setup plan should request confirmation"),
            OnboardingActionOutcome::Ignored
        );
        let render = shell.render_model(&SettingsDbHealth::Available, None);
        assert!(render.pending_confirmation.is_some());
        assert!(render.snapshot_text().contains("Apply setup plan?"));
        assert_eq!(
            shell
                .handle_action(OnboardingInputAction::Confirm, &store, 59)
                .expect("setup plan should apply"),
            OnboardingActionOutcome::Selected(SetupSectionId::Launch)
        );
        assert!(
            store
                .control_state("setup.last_apply_reconciliation")
                .expect("reconciliation should load")
                .is_some()
        );
        check_written_config(&shell, &config_path, configured);
        let render = shell.render_model(&SettingsDbHealth::Available, None);
        assert!(render.has_visual_composition());

        assert!(
            render
                .map_lines
                .iter()
                .any(|line| line.contains("Import sessions"))
        );
        assert!(
            render
                .footer_lines
                .iter()
                .any(|line| line.contains("setup sections"))
        );
        assert!(render.degraded_panel.is_none());
    }

    #[test]
    fn render_model_includes_degraded_panel() {
        let summary = SetupConfigSummary::default();
        let shell = OnboardingShell::from_reconciliation(&[], &summary.reconciliation_input());
        let render = shell.render_model(
            &SettingsDbHealth::Unavailable {
                message: "bad db".to_owned(),
            },
            None,
        );

        assert!(render.degraded_panel.is_some());
    }

    #[test]
    fn render_model_snapshot_audits_secret_safe() {
        let summary = SetupConfigSummary::default();
        let shell = OnboardingShell::from_reconciliation(&[], &summary.reconciliation_input());
        let render = shell.render_model(&SettingsDbHealth::Available, None);
        let audit = render.secret_audit();

        assert!(audit.safe);
        assert!(render.snapshot_text().contains("Account"));
        assert_ne!(
            render.focused_detail.actions,
            [] as [std::string::String; 0]
        );
    }

    #[test]
    fn shell_completes_skips_and_launches_sections() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let store = SettingsStore::from_settings_db_path(temp.path().join("settings.db"));
        let summary = SetupConfigSummary::default();
        let mut shell = OnboardingShell::load(&store, &summary).expect("shell should load");

        assert_eq!(
            shell
                .handle_action(OnboardingInputAction::Complete, &store, 60)
                .expect("complete should persist"),
            OnboardingActionOutcome::Completed(SetupSectionId::Providers)
        );
        shell.focus_next();
        assert_eq!(
            shell
                .handle_action(OnboardingInputAction::Skip, &store, 61)
                .expect("skip should persist"),
            OnboardingActionOutcome::Skipped(SetupSectionId::Models)
        );
        assert_eq!(
            shell
                .handle_action(OnboardingInputAction::Launch, &store, 62)
                .expect("launch should complete onboarding"),
            OnboardingActionOutcome::LaunchReady
        );

        let sections = store.onboarding_sections().expect("sections should load");
        let progress = store.onboarding_progress().expect("progress should load");

        assert!(sections.iter().any(|section| {
            section.section_id == SetupSectionId::Providers.as_str()
                && section.status == SetupSectionStatus::Complete.as_str()
        }));
        assert!(sections.iter().any(|section| {
            section.section_id == SetupSectionId::Models.as_str()
                && section.status == SetupSectionStatus::Skipped.as_str()
        }));
        assert!(progress.is_none_or(|progress| !progress.first_run_completed));
        assert_eq!(
            shell.status_message(),
            Some("Checking effective setup before starting a session")
        );
    }

    #[test]
    fn smoke_walkthrough_reports_navigation_and_persistence() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let store = SettingsStore::from_settings_db_path(temp.path().join("settings.db"));
        let summary = SetupConfigSummary::default();

        let report = OnboardingShell::smoke_walkthrough(&store, &summary, 43)
            .expect("smoke walkthrough should pass");

        assert_eq!(report.initial_section, SetupSectionId::Providers);
        assert_eq!(report.next_section, SetupSectionId::Models);
        assert_eq!(report.previous_section, SetupSectionId::Providers);
        assert_eq!(report.step_count, SETUP_STEPS.len());
        assert!(report.rendered_map.contains("providers"));
        assert!(report.persisted_focus_reloaded);
    }
}

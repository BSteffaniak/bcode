//! Onboarding/setup-map TUI view models and shell helpers.

use bcode_settings::{
    ReconciledSetupSection, SettingsDbHealth, SettingsError, SettingsStore, SetupConfigSummary,
    SetupMapSnapshot, SetupReadinessReport, SetupReconciliationInput, SetupSectionId,
    SetupSectionStatus, settings_degraded_panel,
};
/// First of the notes that end with configuration lines: a small terminal cuts the lines off.
const SEE_LINES: &str = "Run `bcode auth status` to see the lines to add.";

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
    /// What selects the model.
    notes: Vec<String>,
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
        Self {
            sections: snapshot.sections,
            focused_index,
            status_message: None,
            notes: Vec::new(),
        }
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

    /// What selects the model.
    #[must_use]
    pub fn notes(&self) -> &[String] {
        &self.notes
    }

    /// Return reconciled setup sections.
    #[must_use]
    pub fn sections(&self) -> &[ReconciledSetupSection] {
        &self.sections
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
        self.status_message = Some(format!("{} skipped", setup_section_title(section_id)));
        Ok(())
    }

    /// Focus one visible setup-list row without interpreting board geometry.
    pub fn focus_section_index(&mut self, index: usize) {
        if index < self.sections.len() {
            self.focused_index = index;
            self.mark_current_focus();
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

    /// The state of the setup as text, for output that is not interactive.
    #[must_use]
    pub fn preview_text(
        &self,
        health: &SettingsDbHealth,
        readiness: &SetupReadinessReport,
    ) -> String {
        let mut lines = self
            .sections
            .iter()
            .map(|section| {
                format!(
                    "{} [{}]{}",
                    setup_section_title(section.section_id),
                    section.status.as_str(),
                    if section.visited { " ✓" } else { "" }
                )
            })
            .collect::<Vec<_>>();
        lines.extend(self.notes.iter().cloned());
        if !matches!(health, SettingsDbHealth::Available) {
            lines.push(settings_degraded_panel(health).message);
        }
        lines.extend(
            readiness
                .items
                .iter()
                .map(|item| format!("{}: {}", item.section_id.as_str(), item.title)),
        );
        lines.join("\n")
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

fn setup_section_id_from_str(value: &str) -> Option<SetupSectionId> {
    SetupSectionId::all()
        .into_iter()
        .find(|section| section.as_str() == value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_focus_moves_and_is_found_again() {
        let temp = tempfile::tempdir().unwrap();
        let store = SettingsStore::from_settings_db_path(temp.path().join("settings.db"));
        let summary = SetupConfigSummary::default();
        let mut shell = OnboardingShell::load(&store, &summary).unwrap();
        assert_eq!(shell.focused_section(), SetupSectionId::Providers);
        shell.focus_previous();
        assert_eq!(shell.focused_section(), SetupSectionId::Providers);
        shell.focus_next();
        assert_eq!(shell.focused_section(), SetupSectionId::Models);
        shell.persist_focus(&store, 1).unwrap();
        let shell = OnboardingShell::load(&store, &summary).unwrap();
        assert_eq!(shell.focused_section(), SetupSectionId::Models);
    }

    #[test]
    fn a_skipped_step_is_remembered() {
        let temp = tempfile::tempdir().unwrap();
        let store = SettingsStore::from_settings_db_path(temp.path().join("settings.db"));
        let mut shell = OnboardingShell::load(&store, &SetupConfigSummary::default()).unwrap();
        shell.skip_focused_section(&store, 1).unwrap();
        assert!(store.onboarding_sections().unwrap().iter().any(|section| {
            section.section_id == SetupSectionId::Providers.as_str()
                && section.status == SetupSectionStatus::Skipped.as_str()
        }));
    }

    #[test]
    fn the_preview_tells_the_steps_and_what_is_wrong() {
        let mut shell = OnboardingShell::from_reconciliation(
            &[],
            &SetupConfigSummary::default().reconciliation_input(),
        );
        shell.show_selection(&bcode_config::BcodeConfig::default());
        let readiness = bcode_settings::setup_readiness_report(shell.sections(), &[]);
        let text = shell.preview_text(
            &SettingsDbHealth::Unavailable {
                message: "bad db".to_owned(),
            },
            &readiness,
        );
        for expected in ["Account [", "Start [", "No model is selected.", "bad db"] {
            assert!(text.contains(expected), "{expected} in {text}");
        }
        assert!(bcode_settings::audit_no_secret_material("setup preview", &text).safe);
    }
}

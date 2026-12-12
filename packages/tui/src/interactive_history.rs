//! Correlate local composer submissions with live terminal turn outcomes. Neither
//! session hydration nor another client's activity is evidence of interactive use.
use bcode_config::startup::StartupSelection;
use bcode_session_models::{ModelTurnOutcome, SessionEventKind, SessionId, SubmissionId, TurnId};
use std::collections::VecDeque;
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct InteractiveHistory {
    selection: Box<StartupSelection>,
    // A live change is proof only for its session. Never infer an endpoint
    // or account for another provider from the startup snapshot.
    switched: Option<(SessionId, Option<String>)>,
    cwd: PathBuf,
    pending: VecDeque<(SubmissionId, Option<SessionId>)>,
    active: Option<(SessionId, TurnId)>,
}

impl InteractiveHistory {
    #[must_use]
    pub(crate) const fn new(selection: Box<StartupSelection>, cwd: PathBuf) -> Self {
        Self {
            selection,
            switched: None,
            cwd,
            pending: VecDeque::new(),
            active: None,
        }
    }

    pub(crate) fn submitted(&mut self, id: SubmissionId, session: Option<SessionId>) {
        // Failure before admission need not produce a durable event.
        if self.pending.len() == 64 {
            self.pending.pop_front();
        }
        self.pending.push_back((id, session));
    }

    fn model(&self, session: SessionId) -> Option<&str> {
        match &self.switched {
            Some((id, model)) if *id == session => model.as_deref(),
            _ => Some(&self.selection.model_id),
        }
    }

    fn observe(&mut self, session: SessionId, event: &SessionEventKind) -> bool {
        match event {
            SessionEventKind::SubmissionActivated {
                submission_id,
                turn_id,
                ..
            } => {
                if let Some(index) = self.pending.iter().position(|(id, expected)| {
                    id == submission_id && expected.is_none_or(|s| s == session)
                }) {
                    self.pending.remove(index);
                    self.active = Some((session, turn_id.clone()));
                }
            }
            SessionEventKind::ModelTurnFinished {
                turn_id, outcome, ..
            } if self
                .active
                .as_ref()
                .is_some_and(|(s, turn)| *s == session && turn.0 == *turn_id) =>
            {
                self.active = None;
                return *outcome == ModelTurnOutcome::Completed;
            }
            SessionEventKind::ModelChanged {
                provider,
                model,
                account_reference,
                external_auth_binding,
                ..
            } => {
                let same_route = provider == &self.selection.provider_plugin_id
                    && account_reference.is_none()
                    && external_auth_binding == &self.selection.external_auth_binding;
                if !same_route {
                    self.pending.clear();
                }
                // An initial model event can precede activation of a local draft.
                // Only a turn already in flight is ambiguous across a model switch.
                if !same_route || self.model(session) != Some(model.as_str()) {
                    self.active = None;
                }
                self.switched = Some((session, same_route.then(|| model.clone())));
            }
            _ => {}
        }
        false
    }
}

impl crate::app::BmuxApp {
    pub(crate) fn observe_interactive_use(&mut self, session: SessionId, event: &SessionEventKind) {
        let Some(history) = self.interactive_history.as_mut() else {
            return;
        };
        if !history.observe(session, event) {
            return;
        }
        let Some(model) = history.model(session) else {
            return;
        };
        let mut selection = history.selection.clone();
        model.clone_into(&mut selection.model_id);
        let cwd = history.cwd.clone();
        if self.managed_execution_session().is_some()
            || self.selected_account_reference().is_some()
            || self.selected_provider_plugin_id() != Some(selection.provider_plugin_id.as_str())
            || self.selected_model_id() != Some(selection.model_id.as_str())
        {
            return;
        }
        tokio::task::spawn_blocking(move || {
            if bcode_config::preferences::remember_interactive_success(&cwd, &selection).is_err() {
                tracing::warn!("Could not update interactive model history; session unchanged");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn history() -> InteractiveHistory {
        InteractiveHistory::new(
            serde_json::from_value(
                serde_json::json!({"provider_plugin_id":"provider", "model_id":"model"}),
            )
            .unwrap(),
            PathBuf::from("/workspace"),
        )
    }

    fn activation() -> SessionEventKind {
        SessionEventKind::SubmissionActivated {
            submission_id: SubmissionId("local".into()),
            turn_id: TurnId("turn".into()),
            client_id: bcode_session_models::ClientId::default(),
            text: String::new(),
            admission: bcode_session_models::TurnAdmissionMetadata::default(),
        }
    }

    fn finished(outcome: ModelTurnOutcome) -> SessionEventKind {
        SessionEventKind::ModelTurnFinished {
            turn_id: "turn".into(),
            outcome,
            message: None,
        }
    }

    #[test]
    fn only_matching_local_success_counts_once() {
        let mut history = history();
        let session = SessionId::new();
        let other = SessionId::new();
        let success = finished(ModelTurnOutcome::Completed);
        assert!(!history.observe(session, &activation()));
        assert!(!history.observe(session, &success));
        history.submitted(SubmissionId("local".into()), Some(session));
        assert!(!history.observe(other, &activation()));
        assert!(!history.observe(session, &success));
        assert!(!history.observe(session, &activation()));
        assert!(!history.observe(other, &success));
        assert!(history.observe(session, &success));
        assert!(!history.observe(session, &success));
    }

    #[test]
    fn changing_route_before_completion_does_not_credit_the_startup_model() {
        let mut history = history();
        let session = SessionId::new();
        history.submitted(SubmissionId("local".into()), None);
        assert!(!history.observe(session, &activation()));
        assert!(!history.observe(
            session,
            &SessionEventKind::ModelChanged {
                provider: "provider".into(),
                model: "other".into(),
                selection_source: bcode_session_models::ModelSelectionSource::ConfigDefault,
                account_reference: None,
                external_auth_binding: None,
                execution_fingerprint: None,
            }
        ));
        assert!(!history.observe(session, &finished(ModelTurnOutcome::Completed)));
        history.submitted(SubmissionId("local".into()), Some(session));
        assert!(!history.observe(session, &activation()));
        assert!(history.observe(session, &finished(ModelTurnOutcome::Completed)));
        assert_eq!(history.model(session), Some("other"));
        assert_eq!(history.model(SessionId::new()), Some("model"));
    }

    #[test]
    fn incompatible_switch_never_reuses_startup_credentials() {
        let mut history = history();
        let session = SessionId::new();
        for (provider, account, binding) in [
            ("other", None, None),
            ("provider", Some("work"), None),
            ("provider", None, Some("binding")),
        ] {
            history.observe(
                session,
                &SessionEventKind::ModelChanged {
                    provider: provider.into(),
                    model: "model".into(),
                    selection_source: bcode_session_models::ModelSelectionSource::ConfigDefault,
                    account_reference: account.map(str::to_owned),
                    external_auth_binding: binding.map(str::to_owned),
                    execution_fingerprint: None,
                },
            );
            assert_eq!(history.model(session), None);
        }
    }

    #[test]
    fn unsuccessful_draft_turn_consumes_eligibility() {
        for outcome in [
            ModelTurnOutcome::Error,
            ModelTurnOutcome::Cancelled,
            ModelTurnOutcome::ProviderUnavailable,
        ] {
            let mut history = history();
            let session = SessionId::new();
            history.submitted(SubmissionId("local".into()), None);
            assert!(!history.observe(session, &activation()));
            assert!(!history.observe(session, &finished(outcome)));
            assert!(!history.observe(session, &finished(ModelTurnOutcome::Completed)));
        }
    }
}

//! A skill that needs a model gives the user's model back, through clients of a daemon and across
//! its restarts.

use super::*;
use crate::work_submissions_tests::take_over;
use bcode_session_models::ModelSelectionSource;

const PROVIDER: &str = "bcode.fake-provider";
const DEFAULT_MODEL: &str = "fake-echo";
const CHOSEN_MODEL: &str = "fake-cache-prefix";
const OTHER_MODEL: &str = "fake-cache-explicit";

fn needing(model: &str) -> String {
    format!("required_model: {model}\n")
}

async fn create(daemon: &Daemon, root: &Path) -> SessionId {
    daemon
        .state
        .sessions
        .create_session(None, root.to_path_buf())
        .await
        .unwrap()
        .id
}

/// A stored session, and the skills `skills` offered in it.
async fn session_with(root: &Path, skills: &[(&str, &str)]) -> (Daemon, SessionId) {
    write_skills(&root.join("configured-skills"), skills);
    let daemon = Daemon::start(root);
    let session = create(&daemon, root).await;
    (daemon, session)
}

impl Daemon {
    async fn choose(
        &self,
        session: SessionId,
        model: &str,
    ) -> Result<(), bcode_client::ClientError> {
        // Only a client with a configuration of its own may choose.
        let config = self.state.session_config(session).await;
        let context = ClientRuntimeContext {
            effective_config_toml: Some(Box::new(
                bcode_config::encode_effective_config(&config).unwrap(),
            )),
            ..ClientRuntimeContext::default()
        };
        BcodeClient::new(self.endpoint.clone())
            .with_runtime_context(Some(context))
            .set_session_model(session, Some(PROVIDER.to_owned()), model.to_owned())
            .await
    }

    async fn activate(&self, session: SessionId, skill: &str) {
        self.client()
            .activate_skill(session, SkillId::new(skill))
            .await
            .unwrap();
    }

    async fn deactivate(&self, session: SessionId, skill: &str) {
        self.client()
            .deactivate_skill(session, SkillId::new(skill))
            .await
            .unwrap();
    }

    /// The model a client sees the session on, and the skill it is told sets it.
    async fn model(&self, session: SessionId) -> (String, Option<String>) {
        let status = self.client().session_model_status(session).await.unwrap();
        (status.model_id.unwrap(), status.model_skill_id)
    }

    async fn assert_model(&self, session: SessionId, model: &str, skill: Option<&str>) {
        assert_eq!(
            self.model(session).await,
            (model.to_owned(), skill.map(str::to_owned))
        );
    }

    async fn restart(self, root: &Path, session: SessionId) -> Self {
        self.stop(session).await;
        Self::start(root)
    }

    /// The notes about models that the session shows.
    async fn notes(&self, session: SessionId) -> Vec<String> {
        self.state
            .sessions
            .session_history(session)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|event| match event.kind {
                SessionEventKind::PluginStatusNote {
                    plugin_id, text, ..
                } if plugin_id == "bcode.model-selection" => Some(text),
                _ => None,
            })
            .collect()
    }

    /// Wait until the session's invoked skill has ended, and return the model its turn ran on.
    async fn finished_turn(&self, session: SessionId) -> String {
        for _ in 0..2_000 {
            let history = self.state.sessions.session_history(session).await.unwrap();
            let ended = history.iter().any(|event| {
                matches!(&event.kind, SessionEventKind::WorkSubmissionChanged { change, .. }
                    if matches!(**change, bcode_session_models::WorkSubmissionChange::Finished { .. }))
            });
            if ended {
                return history
                    .into_iter()
                    .find_map(|event| match event.kind {
                        SessionEventKind::UserMessage { admission, .. } => {
                            admission.execution.model_id
                        }
                        _ => None,
                    })
                    .expect("the skill's message names its model");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the invoked skill did not end");
    }

    async fn configure(
        &self,
        session: SessionId,
        change: impl FnOnce(&mut bcode_config::SkillModelPolicyConfig) + Send,
    ) {
        let mut config = self.state.session_config(session).await;
        change(&mut config.skills.model_policy);
        self.state
            .session_configs
            .lock()
            .await
            .insert(session, config);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_users_model_returns_when_the_skill_ends_after_an_attach_and_restarts() {
    let root = tempfile::tempdir().unwrap();
    let (daemon, session) = session_with(root.path(), &[("needs", &needing(REQUIRED_MODEL))]).await;
    daemon.choose(session, CHOSEN_MODEL).await.unwrap();
    daemon.assert_model(session, CHOSEN_MODEL, None).await;

    daemon.activate(session, "needs").await;
    daemon
        .assert_model(session, REQUIRED_MODEL, Some("needs"))
        .await;
    let notes = daemon.notes(session).await;
    assert!(
        notes.len() == 1 && notes[0].contains("`needs`") && notes[0].contains(REQUIRED_MODEL),
        "{notes:?}"
    );
    let refused = daemon.choose(session, OTHER_MODEL).await.unwrap_err();
    assert!(refused.to_string().contains("needs"), "{refused}");
    let (client, _) = daemon.attach(session).await;
    daemon
        .assert_model(session, REQUIRED_MODEL, Some("needs"))
        .await;
    drop(client);

    let daemon = daemon.restart(root.path(), session).await;
    let (client, _) = daemon.attach(session).await;
    daemon
        .assert_model(session, REQUIRED_MODEL, Some("needs"))
        .await;
    daemon.deactivate(session, "needs").await;
    daemon.assert_model(session, CHOSEN_MODEL, None).await;
    let notes = daemon.notes(session).await;
    assert!(notes[1].contains(CHOSEN_MODEL), "{notes:?}");
    drop(client);

    let daemon = daemon.restart(root.path(), session).await;
    daemon.assert_model(session, CHOSEN_MODEL, None).await;
    assert_eq!(daemon.notes(session).await.len(), 2);
    daemon.stop(session).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_model_chosen_while_the_skill_is_active_is_kept_when_it_ends() {
    for restart in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let (mut daemon, session) =
            session_with(root.path(), &[("needs", &needing(REQUIRED_MODEL))]).await;
        daemon
            .configure(session, |policy| {
                policy.required_override = bcode_config::SkillRequiredModelOverride::Allow;
            })
            .await;
        daemon.choose(session, CHOSEN_MODEL).await.unwrap();
        daemon.activate(session, "needs").await;
        daemon.choose(session, OTHER_MODEL).await.unwrap();
        daemon.assert_model(session, OTHER_MODEL, None).await;
        if restart {
            daemon = daemon.restart(root.path(), session).await;
            daemon.assert_model(session, OTHER_MODEL, None).await;
        }
        daemon.deactivate(session, "needs").await;
        daemon.assert_model(session, OTHER_MODEL, None).await;
        daemon = daemon.restart(root.path(), session).await;
        daemon.assert_model(session, OTHER_MODEL, None).await;
        daemon.stop(session).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_without_a_choice_follows_the_configuration_again() {
    let root = tempfile::tempdir().unwrap();
    let (daemon, session) = session_with(root.path(), &[("needs", &needing(REQUIRED_MODEL))]).await;
    let before = daemon.model(session).await;
    daemon.activate(session, "needs").await;
    let daemon = daemon.restart(root.path(), session).await;
    daemon
        .assert_model(session, REQUIRED_MODEL, Some("needs"))
        .await;
    daemon.deactivate(session, "needs").await;
    assert_eq!(daemon.model(session).await, before);
    let stored = daemon
        .state
        .sessions
        .current_runtime_selection(session)
        .await
        .unwrap();
    assert_eq!(
        stored.model_selection_source,
        ModelSelectionSource::ConfigDefault
    );
    daemon.stop(session).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn of_two_skills_the_one_that_started_last_sets_the_model() {
    let root = tempfile::tempdir().unwrap();
    // The order is that of the activations, not of the names.
    let (mut daemon, session) = session_with(
        root.path(),
        &[
            ("z-first", &needing(REQUIRED_MODEL)),
            ("a-second", &needing(OTHER_MODEL)),
        ],
    )
    .await;
    daemon.choose(session, CHOSEN_MODEL).await.unwrap();
    daemon.activate(session, "z-first").await;
    daemon.activate(session, "a-second").await;
    daemon
        .assert_model(session, OTHER_MODEL, Some("a-second"))
        .await;
    daemon = daemon.restart(root.path(), session).await;
    daemon
        .assert_model(session, OTHER_MODEL, Some("a-second"))
        .await;
    daemon.deactivate(session, "a-second").await;
    daemon
        .assert_model(session, REQUIRED_MODEL, Some("z-first"))
        .await;

    // The end of a skill that does not set the model changes nothing.
    daemon.activate(session, "a-second").await;
    // Invoked, the first one still has the model it requires, for that turn only.
    daemon
        .client()
        .invoke_skill(
            session,
            SkillId::new("z-first"),
            String::new(),
            "/skill z-first".to_owned(),
        )
        .await
        .unwrap();
    let turn = daemon.finished_turn(session).await;
    assert_eq!(turn, REQUIRED_MODEL);
    daemon
        .assert_model(session, OTHER_MODEL, Some("a-second"))
        .await;
    daemon.deactivate(session, "z-first").await;
    daemon
        .assert_model(session, OTHER_MODEL, Some("a-second"))
        .await;
    daemon = daemon.restart(root.path(), session).await;
    daemon.deactivate(session, "a-second").await;
    daemon.assert_model(session, CHOSEN_MODEL, None).await;
    daemon.stop(session).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unavailable_model_is_named_and_never_replaced_silently() {
    let root = tempfile::tempdir().unwrap();
    let (daemon, session) = session_with(
        root.path(),
        &[
            ("missing", &needing("no-such-model")),
            ("first", &needing(REQUIRED_MODEL)),
            ("second", &needing(OTHER_MODEL)),
        ],
    )
    .await;
    daemon.choose(session, CHOSEN_MODEL).await.unwrap();
    let refused = daemon
        .client()
        .activate_skill(session, SkillId::new("missing"))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        refused.contains("`missing`") && refused.contains("no-such-model"),
        "{refused}"
    );
    daemon.assert_model(session, CHOSEN_MODEL, None).await;
    assert_eq!(daemon.active(session).await, BTreeMap::new());

    daemon
        .configure(session, |policy| {
            policy.required_unresolved = bcode_config::SkillUnresolvedModelBehavior::Warn;
        })
        .await;
    daemon.activate(session, "missing").await;
    daemon.assert_model(session, CHOSEN_MODEL, None).await;
    let notes = daemon.notes(session).await;
    assert!(
        notes.len() == 1 && notes[0].contains("`missing`") && notes[0].contains("no-such-model"),
        "{notes:?}"
    );
    daemon.deactivate(session, "missing").await;

    // The model of a skill that is still active went away while another one's applied.
    daemon.activate(session, "first").await;
    daemon.activate(session, "second").await;
    write_skills(
        &root.path().join("configured-skills"),
        &[("first", &needing("retired-model"))],
    );
    daemon.state.session_skills.lock().await.clear();
    daemon.deactivate(session, "second").await;
    daemon.assert_model(session, CHOSEN_MODEL, None).await;
    let note = daemon.notes(session).await.pop().unwrap();
    assert!(
        note.contains("`first`") && note.contains("retired-model") && note.contains(CHOSEN_MODEL),
        "{note}"
    );
    daemon.stop(session).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_provider_that_does_not_answer_costs_no_active_skill_its_model() {
    let root = tempfile::tempdir().unwrap();
    let (daemon, session) = session_with(
        root.path(),
        &[
            ("first", &needing(REQUIRED_MODEL)),
            ("second", &needing(OTHER_MODEL)),
        ],
    )
    .await;
    daemon.choose(session, CHOSEN_MODEL).await.unwrap();
    daemon.activate(session, "first").await;
    daemon.activate(session, "second").await;
    std::fs::write(models_unavailable(root.path()), b"").unwrap();
    daemon.deactivate(session, "second").await;
    daemon
        .assert_model(session, REQUIRED_MODEL, Some("first"))
        .await;
    let note = daemon.notes(session).await.pop().unwrap();
    assert!(
        note.contains("`first`") && note.contains("could not be asked"),
        "{note}"
    );
    // One that starts now is refused, for the reason that applies.
    let refused = daemon
        .client()
        .activate_skill(session, SkillId::new("second"))
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains("did not answer"), "{refused}");
    std::fs::remove_file(models_unavailable(root.path())).unwrap();
    daemon.deactivate(session, "first").await;
    daemon.assert_model(session, CHOSEN_MODEL, None).await;

    // The model change and the end of the skill are one step.
    let history = daemon
        .state
        .sessions
        .session_history(session)
        .await
        .unwrap();
    let end = history
        .iter()
        .rposition(|event| matches!(event.kind, SessionEventKind::SkillDeactivated { .. }))
        .unwrap();
    assert!(
        matches!(&history[end - 1].kind, SessionEventKind::ModelChanged { model, .. } if model == CHOSEN_MODEL)
    );
    daemon.stop(session).await;
}

/// The model of a session that an earlier build stored with `changes`, and with the skill `needs`
/// activated after them or not.
async fn model_of_stored(
    changes: &[(&str, ModelSelectionSource)],
    active: bool,
) -> (String, Option<String>) {
    let root = tempfile::tempdir().unwrap();
    let (daemon, session) = session_with(root.path(), &[("needs", &needing(REQUIRED_MODEL))]).await;
    for (model, source) in changes {
        daemon
            .state
            .sessions
            .append_model_changed(session, PROVIDER.to_owned(), (*model).to_owned(), *source)
            .await
            .unwrap();
    }
    if active {
        daemon
            .state
            .sessions
            .append_event(
                session,
                SessionEventKind::SkillActivated {
                    skill_id: SkillId::new("needs"),
                    source: None,
                    mode: bcode_skill_models::SkillActivationMode::Explicit,
                    activated_at_ms: 1,
                },
            )
            .await
            .unwrap();
    }
    let daemon = daemon.restart(root.path(), session).await;
    let (client, _) = daemon.attach(session).await;
    let model = daemon.model(session).await;
    drop(client);
    daemon.stop(session).await;
    model
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn existing_sessions_keep_their_model() {
    use ModelSelectionSource::{ConfigDefault, SkillRequired, UserExplicit};
    let chosen = (CHOSEN_MODEL, UserExplicit);
    let skill = (REQUIRED_MODEL, SkillRequired);
    let on = |model: &str| (model.to_owned(), None);
    assert_eq!(model_of_stored(&[chosen], false).await, on(CHOSEN_MODEL));
    // A choice that an earlier build let through while the skill was active.
    assert_eq!(
        model_of_stored(&[skill, chosen], false).await,
        on(CHOSEN_MODEL)
    );
    assert_eq!(
        model_of_stored(&[(OTHER_MODEL, ConfigDefault)], false).await,
        on(DEFAULT_MODEL)
    );
    assert_eq!(
        model_of_stored(&[chosen, skill], true).await,
        (REQUIRED_MODEL.to_owned(), Some("needs".to_owned()))
    );
    // The skill ended without giving the model back.
    assert_eq!(
        model_of_stored(&[chosen, skill], false).await,
        on(CHOSEN_MODEL)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_that_cannot_be_saved_is_reported_and_made_up_for() {
    let root = tempfile::tempdir().unwrap();
    let (daemon, session) = session_with(root.path(), &[("needs", &needing(REQUIRED_MODEL))]).await;
    daemon.choose(session, CHOSEN_MODEL).await.unwrap();
    daemon.activate(session, "needs").await;
    let skill = SkillId::new("needs");
    // Another daemon owns the session, so nothing can be saved here.
    let other = SessionManager::persistent_with_metrics_and_lease_owner(
        root.path(),
        bcode_metrics::MetricsRegistry::disabled(),
        bcode_session::lease::SessionLeaseOwnerContext {
            daemon_instance_id: Some("other".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    let owned = take_over(&daemon.state.sessions, &other, session).await;
    daemon
        .client()
        .deactivate_skill(session, skill.clone())
        .await
        .expect_err("the user is told");
    daemon
        .assert_model(session, REQUIRED_MODEL, Some("needs"))
        .await;
    drop(owned);
    drop(take_over(&other, &daemon.state.sessions, session).await);

    daemon.deactivate(session, "needs").await;
    daemon.assert_model(session, CHOSEN_MODEL, None).await;
    daemon.stop(session).await;
}

//! Background interactions, with a fake provider whose turns ask the real question plugin.

use super::*;
use crate::tests::{load_test_plugins, shared_test_plugin, test_server_state};
use crate::{
    ClientRuntimeContext, SessionManager, TurnCancelState, interaction_operations,
    native_delegation,
};
use bcode_session_models::delegation::{
    NativeDelegateRequest, NativeDelegationLimits, NativeWaitUntil, SessionDelegationPermissions,
};
use bcode_session_models::native_delegation_bpdl::native_delegation as native_delegation_contract;
use bcode_session_models::{ClientId, SessionEvent, SessionEventKind, SubmissionRecord};

const PLUGIN: &str = "bcode.question";
const QUESTION: &str = r#"tool-call question {"questions":[{"question":"Which database?","options":[{"label":"SQLite","value":"sqlite"},{"label":"Postgres","value":"postgres"}]}]}"#;

struct Fixture {
    _root: tempfile::TempDir,
    state: Arc<ServerState>,
    client: ClientId,
    session: SessionId,
}

impl Fixture {
    fn server() -> (tempfile::TempDir, ServerState) {
        let root = tempfile::tempdir().expect("session root");
        let sessions = SessionManager::persistent(root.path()).expect("persistent sessions");
        let mut state = test_server_state(sessions);
        state.plugins = load_test_plugins(
            &bcode_plugin::PluginSelection {
                mode: bcode_plugin::PluginSelectionMode::Explicit,
                enabled: BTreeSet::from(["bcode.fake-provider".into(), PLUGIN.into()]),
                disabled: BTreeSet::new(),
            },
            &[
                shared_test_plugin(
                    include_str!("../../../plugins/fake-provider-plugin/bcode-plugin.toml"),
                    bcode_fake_provider_plugin::plugin_definition,
                ),
                shared_test_plugin(
                    include_str!("../../../plugins/question-plugin/bcode-plugin.toml"),
                    bcode_question_plugin::plugin_definition,
                ),
            ],
        )
        .expect("load fixture plugins");
        (root, state)
    }

    /// A session whose first turn asked [`QUESTION`] and ended. With `answerable`, a client
    /// that can show the form was connected.
    async fn asked(answerable: bool) -> Self {
        let (root, state) = Self::server();
        let state = Arc::new(state);
        state.share(&state);
        let client = ClientId::new();
        if answerable {
            state
                .set_client_runtime_context(
                    client,
                    Some(ClientRuntimeContext {
                        interaction_adapters: bcode_bundled_plugins::interaction_adapters("tui"),
                        ..ClientRuntimeContext::default()
                    }),
                )
                .await;
        }
        let parent = state
            .sessions
            .create_session(Some("root".into()), std::env::current_dir().unwrap())
            .await
            .unwrap()
            .id;
        let session = SessionId::new();
        let cancel_state = TurnCancelState::default();
        let call = |operation: &str, payload: serde_json::Value| {
            native_delegation::invocation(
                &state,
                native_delegation::Caller {
                    session_id: parent,
                    plugin_id: "bcode.harness",
                    invocation_id: "setup",
                    cancel_state: &cancel_state,
                },
                ToolInvocationServiceRequest {
                    request_id: "setup".into(),
                    invocation_id: "setup".into(),
                    route_id: Some(native_delegation_contract::INTERFACE_ID_STR.into()),
                    interface_id: native_delegation_contract::INTERFACE_ID_STR.into(),
                    operation: operation.into(),
                    payload: serde_json::json!({ "request": payload }),
                },
            )
        };
        let delegated = call(
            native_delegation_contract::OP_DELEGATE.as_str(),
            serde_json::to_value(NativeDelegateRequest {
                child_id: session,
                title: Some("worker".into()),
                prompt: QUESTION.into(),
                agent: None,
                model: None,
                working_directory: None,
                worktree: false,
                create_worktree: None,
                permissions: SessionDelegationPermissions::Inherit,
                cancel_with_turn: false,
                notify_parent: false,
                limits: NativeDelegationLimits::default(),
            })
            .unwrap(),
        )
        .await;
        assert!(
            matches!(delegated, ToolInvocationServiceResolution::Responded { .. }),
            "{delegated:?}"
        );
        let waited = call(
            native_delegation_contract::OP_WAIT.as_str(),
            serde_json::json!({
                "session_ids": [session], "until": NativeWaitUntil::All, "timeout_ms": 30_000,
            }),
        )
        .await;
        assert!(
            matches!(waited, ToolInvocationServiceResolution::Responded { .. }),
            "{waited:?}"
        );
        Self {
            _root: root,
            state,
            client,
            session,
        }
    }

    async fn open(&self) -> Vec<BackgroundInteraction> {
        open_background_interactions(&self.state, self.session, None).await
    }

    async fn only_open(&self) -> BackgroundInteraction {
        let open = self.open().await;
        assert_eq!(open.len(), 1, "{open:?}");
        open.into_iter().next().unwrap()
    }

    /// Answer as a client does; whether this answer settled it.
    async fn answer(&self, id: &str, choice: &str) -> bool {
        interaction_operations::resolve_tool_exchange(
            &self.state,
            self.client,
            id,
            ToolExchangeResolution::Responded {
                payload: serde_json::json!({
                    "status": "answered",
                    "questions": [{"question_index": 0, "selected": [choice]}],
                }),
            },
        )
        .await
        .expect("the answer is handled")
    }

    /// Call the host as the question plugin does during a tool call.
    async fn manage(
        &self,
        operation: &str,
        payload: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let resolution = invocation(
            &self.state,
            Caller {
                session: self.session,
                plugin: PLUGIN,
                invocation: "manage",
            },
            ToolInvocationServiceRequest {
                invocation_id: "manage".into(),
                request_id: "manage".into(),
                route_id: None,
                interface_id: host_contract::INTERFACE_ID_STR.into(),
                operation: operation.into(),
                payload,
            },
        )
        .await;
        match resolution {
            ToolInvocationServiceResolution::Responded { payload } => Ok(payload),
            ToolInvocationServiceResolution::Failed { code, .. } => Err(code),
            other => panic!("{other:?}"),
        }
    }

    async fn read(&self, id: &str) -> Interaction {
        let read = self
            .manage(
                host_contract::OP_READ.as_str(),
                serde_json::json!({ "id": id }),
            )
            .await
            .expect("read");
        serde_json::from_value(read).unwrap()
    }

    async fn withdraw(&self, id: &str) -> Withdrawal {
        let withdrawal = self
            .manage(
                host_contract::OP_WITHDRAW.as_str(),
                serde_json::json!({ "id": id }),
            )
            .await
            .expect("withdraw");
        serde_json::from_value(withdrawal).unwrap()
    }

    /// Forget the session's interactions as a stopped daemon does; its records stay.
    async fn restart(&self) {
        interaction_operations::drop_background_exchanges(&self.state, self.session).await;
        self.state
            .background_interactions
            .lock()
            .restored
            .remove(&self.session);
        assert_eq!(self.open().await, []);
        restore(&self.state, self.session).await;
    }

    async fn history(&self) -> Vec<SessionEvent> {
        self.state
            .sessions
            .session_history(self.session)
            .await
            .unwrap()
    }

    /// Accepted outcome notifications, oldest first.
    async fn notifications(&self) -> Vec<SubmissionRecord> {
        let mut records = Vec::new();
        for event in self.history().await {
            if let SessionEventKind::SubmissionAccepted { submission } = event.kind
                && submission
                    .admission
                    .origin
                    .as_ref()
                    .is_some_and(|origin| origin.producer == PLUGIN)
                && let Some(record) = self
                    .state
                    .sessions
                    .submission(self.session, submission.id)
                    .await
                    .unwrap()
            {
                records.push(record);
            }
        }
        records
    }

    /// Wait until no outcome is on its way to the session any more.
    async fn until_reported(&self) {
        tokio::time::timeout(Duration::from_secs(20), async {
            while self
                .open()
                .await
                .iter()
                .any(|interaction| interaction.settled)
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the outcome is reported");
    }

    async fn view(&self) -> bcode_session_view::SessionView {
        let mut view = bcode_session_view::SessionView::new();
        view.apply_history(&self.history().await);
        view
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_question_outlives_its_turn_and_its_answer_is_reported_once() {
    let fixture = Box::pin(Fixture::asked(true)).await;
    let question = fixture.only_open().await;
    assert_eq!(question.title, "Which database?");
    assert!(!question.settled);
    let of_turn = |turn: String| {
        let state = Arc::clone(&fixture.state);
        let session = fixture.session;
        async move { open_background_interactions(&state, session, Some(&turn)).await }
    };
    assert_eq!(of_turn(question.turn_id.clone()).await.len(), 1);
    assert_eq!(of_turn("another turn".into()).await, []);

    // The call itself returned, naming the question, and the form is still shown as pending.
    let results = fixture
        .history()
        .await
        .into_iter()
        .filter_map(|event| match event.kind {
            SessionEventKind::ToolInvocationResultRecorded { record } => Some(record),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        matches!(results.as_slice(), [record]
            if !record.is_error && record.model_output.contains(&question.id)),
        "{results:?}"
    );
    let view = fixture.view().await;
    let shown = &view.snapshot().interactions[0];
    assert!(!shown.resolved);
    assert_eq!(shown.title.as_deref(), Some("Which database?"));
    assert!(
        interaction_operations::list_pending_tool_exchanges(&fixture.state)
            .await
            .iter()
            .any(|pending| pending.background && pending.request.exchange_id == question.id)
    );

    assert!(fixture.answer(&question.id, "SQLite").await);
    // The first outcome stands.
    assert!(!fixture.answer(&question.id, "Postgres").await);
    fixture.until_reported().await;
    assert_eq!(fixture.open().await, []);
    let records = fixture.notifications().await;
    assert_eq!(records.len(), 1, "{records:?}");
    let text = &records[0].submission.text;
    for part in [question.id.as_str(), "Which database?", "SQLite"] {
        assert!(text.contains(part), "{text}");
    }
    assert!(!text.contains("Postgres"), "{text}");
    assert!(fixture.view().await.snapshot().interactions[0].resolved);

    // Neither reading it nor a restart reports it again.
    assert!(fixture.read(&question.id).await.report.is_some());
    fixture.restart().await;
    fixture.until_reported().await;
    assert_eq!(fixture.open().await, []);
    assert_eq!(fixture.notifications().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restart_brings_an_open_question_back_answerable() {
    let fixture = Box::pin(Fixture::asked(true)).await;
    let question = fixture.only_open().await;
    fixture.restart().await;
    assert_eq!(fixture.only_open().await, question);
    // Restoring twice changes nothing.
    restore(&fixture.state, fixture.session).await;
    assert_eq!(fixture.only_open().await, question);
    assert!(fixture.answer(&question.id, "Postgres").await);
    fixture.until_reported().await;
    let records = fixture.notifications().await;
    drop(fixture);
    assert_eq!(records.len(), 1, "{records:?}");
    assert!(records[0].submission.text.contains("Postgres"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn withdrawing_closes_the_form_without_a_notification() {
    let fixture = Box::pin(Fixture::asked(true)).await;
    let question = fixture.only_open().await;
    let listed = fixture
        .manage(host_contract::OP_LIST.as_str(), serde_json::Value::Null)
        .await
        .expect("list");
    assert_eq!(listed["interactions"][0]["id"], question.id.as_str());
    assert_eq!(fixture.read(&question.id).await.report, None);

    let withdrawal = fixture.withdraw(&question.id).await;
    assert!(withdrawal.withdrawn);
    assert!(withdrawal.interaction.report.is_some());
    assert_eq!(fixture.open().await, []);
    assert!(!fixture.answer(&question.id, "SQLite").await);
    assert!(!fixture.withdraw(&question.id).await.withdrawn);
    assert!(matches!(
        fixture.view().await.snapshot().interactions[0].resolution,
        Some(ToolExchangeResolution::Cancelled)
    ));
    fixture.restart().await;
    fixture.until_reported().await;
    assert_eq!(fixture.notifications().await, []);
    // Only the plugin that asked reaches it, and only by its identity.
    assert_eq!(
        fixture
            .manage(
                host_contract::OP_READ.as_str(),
                serde_json::json!({"id": "unknown"})
            )
            .await,
        Err("not_found".to_owned())
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_question_nobody_can_answer_is_refused_like_a_blocking_one() {
    let fixture = Box::pin(Fixture::asked(false)).await;
    assert_eq!(fixture.open().await, []);
    let history = fixture.history().await;
    drop(fixture);
    assert!(
        history
            .iter()
            .all(|event| !matches!(event.kind, SessionEventKind::ToolExchangeRequested { .. }))
    );
    // An optional question goes unanswered, as the blocking call reports it.
    assert!(history.iter().any(|event| matches!(
        &event.kind,
        SessionEventKind::ToolInvocationResultRecorded { record }
            if !record.is_error && record.model_output.contains("Unanswered")
    )));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn losing_every_client_or_the_session_ending_is_told_apart() {
    let fixture = Box::pin(Fixture::asked(true)).await;
    fixture
        .state
        .set_client_runtime_context(fixture.client, None)
        .await;
    interaction_operations::resolve_exchanges_without_consumers(&fixture.state).await;
    interaction_operations::cancel_session_tool_exchanges(&fixture.state, fixture.session).await;
    assert_eq!(fixture.open().await.len(), 1);
    end_session(&fixture.state, fixture.session).await;
    assert_eq!(fixture.open().await, []);
    drop(fixture);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_whose_caller_gives_up_is_still_settled_and_reported() {
    let fixture = Box::pin(Fixture::asked(true)).await;
    let (key, _) = background_keys(&fixture.state, fixture.session)
        .await
        .unwrap()
        .remove(0);
    let answer = ToolExchangeResolution::Responded {
        payload: serde_json::json!({
            "status": "answered",
            "questions": [{"question_index": 0, "selected": ["SQLite"]}],
        }),
    };
    // The commit waits for this lock when its caller goes away.
    let controllers = fixture.state.interaction_controllers.lock().await;
    let abandoned = tokio::time::timeout(
        Duration::from_secs(2),
        Box::pin(durable_interaction::resolve_background(
            &fixture.state,
            fixture.session,
            &key,
            &answer,
            false,
        )),
    )
    .await;
    drop(controllers);
    assert!(abandoned.is_err());
    tokio::time::timeout(Duration::from_secs(20), async {
        while !fixture.open().await.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the answer settles");
    let records = fixture.notifications().await;
    drop(fixture);
    assert_eq!(records.len(), 1, "{records:?}");
    assert!(records[0].submission.text.contains("SQLite"));
}

#[tokio::test]
async fn open_interactions_are_listed_oldest_first_and_waits_last() {
    let state = test_server_state(SessionManager::default());
    let session = SessionId::new();
    for (id, sequence) in [("b", Some(7)), ("a", None), ("c", Some(3))] {
        state.pending_tool_exchanges.lock().await.insert(
            id.to_owned(),
            crate::PendingToolExchange {
                summary: bcode_session_models::PendingToolExchangeSummary {
                    native_request: None,
                    background: sequence.is_some(),
                    interaction_route: None,
                    session_id: session,
                    request: ToolExchangeRequest {
                        invocation_id: id.to_owned(),
                        exchange_id: id.to_owned(),
                        producer_id: PLUGIN.to_owned(),
                        schema: "schema".to_owned(),
                        schema_version: 1,
                        payload: serde_json::Value::Null,
                        response_policy: ToolExchangeResponsePolicy::Optional,
                    },
                },
                resolution: Arc::default(),
                notify: Arc::default(),
                background: sequence.map(|sequence| BackgroundExchange {
                    turn_id: "turn".to_owned(),
                    title: id.to_owned(),
                    sequence,
                }),
            },
        );
    }
    let listed = interaction_operations::list_pending_tool_exchanges(&state)
        .await
        .into_iter()
        .map(|pending| pending.request.exchange_id)
        .collect::<Vec<_>>();
    drop(state);
    assert_eq!(listed, ["c", "b", "a"]);
}

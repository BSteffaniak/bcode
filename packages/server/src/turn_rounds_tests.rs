//! A daemon that stops while a call waits for the user is replaced by one that finishes the turn.
//!
//! [`every_step`] takes the canonical events of a finished turn and gives a new daemon the events up
//! to each of them in turn: the state that a daemon leaves when it stops right after that event was
//! stored.

use crate::{
    Arc, ClientId, Duration, ServerState, SessionApplicationHandle, SessionEventKind, SessionId,
    SessionManager, ToolExchangeResolution, interaction_operations,
    recover_abandoned_session_runtime_work,
};
use bcode_model::{ProviderTurnEvent, StopReason, ToolCall};
use bcode_session_models::{
    DurableInteractionTransition, ModelTurnOutcome, OpenTurnRound, SessionApplication as _,
    SessionEvent, SubmissionExecutionDescriptor, SubmissionId, SubmissionPlacement,
    TurnAdmissionMetadata, TurnRoundState,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

const QUESTION: &str = "Which database?";

/// A call of the scripted model.
#[derive(Clone, Copy)]
enum Call {
    /// Leaves its name in `runs` when it runs. The user allows it.
    Allowed(&'static str),
    /// The same, but the user declines it.
    Declined(&'static str),
    /// Waits for an answer.
    Question(&'static str),
}

impl Call {
    const fn id(self) -> &'static str {
        match self {
            Self::Allowed(id) | Self::Declined(id) | Self::Question(id) => id,
        }
    }

    fn request(self) -> ToolCall {
        let id = self.id();
        let (name, arguments) = match self {
            Self::Allowed(_) | Self::Declined(_) => (
                "shell.run",
                serde_json::json!({ "command": format!("echo {id} >> runs") }),
            ),
            Self::Question(_) => (
                "question",
                serde_json::json!({ "wait": true, "questions": [{
                    "question": QUESTION,
                    "options": [
                        { "label": "SQLite", "value": "sqlite" },
                        { "label": "Postgres", "value": "postgres" },
                    ],
                    "required": true,
                }] }),
            ),
        };
        ToolCall {
            id: id.into(),
            name: name.into(),
            arguments,
        }
    }
}

/// What differs between daemons.
#[derive(Clone, Copy)]
struct Settings {
    /// The rule for shell commands.
    commands: &'static str,
    /// The turn counts as one that began with these settings. Otherwise a daemon with other settings
    /// than the turn began with cannot run it.
    began_with: bool,
}

const ASK: Settings = Settings {
    commands: "ask",
    began_with: false,
};

/// The workspace of one session, whose model makes `calls` at once and then answers.
struct Scenario {
    directory: tempfile::TempDir,
    calls: Vec<Call>,
    prompt_marker: Option<&'static str>,
    client: ClientId,
}

/// What a daemon did for the turn.
struct Finished {
    history: Vec<SessionEvent>,
    outcome: ModelTurnOutcome,
    /// The calls the user was asked about, once for each request that was shown.
    asked: Vec<String>,
}

impl Scenario {
    fn new(calls: &[Call]) -> Self {
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir(directory.path().join("work")).unwrap();
        Self {
            directory,
            calls: calls.to_vec(),
            prompt_marker: None,
            client: ClientId::new(),
        }
    }

    fn work(&self) -> PathBuf {
        self.directory.path().join("work")
    }

    /// The calls that ran since the last time this was asked.
    fn take_runs(&self) -> Vec<String> {
        let path = self.work().join("runs");
        let runs = std::fs::read_to_string(&path).unwrap_or_default();
        let _ = std::fs::remove_file(path);
        let mut runs = runs.lines().map(str::to_owned).collect::<Vec<_>>();
        runs.sort();
        runs
    }

    fn script(&self) -> String {
        let step = |event| serde_json::json!({ "event": event });
        let mut steps = self
            .calls
            .iter()
            .flat_map(|call| {
                let call = call.request();
                [
                    step(ProviderTurnEvent::ToolCallStarted {
                        call_id: call.id.clone(),
                        name: call.name.clone(),
                    }),
                    step(ProviderTurnEvent::ToolCallFinished { call }),
                ]
            })
            .collect::<Vec<_>>();
        steps.push(step(ProviderTurnEvent::TurnFinished {
            stop_reason: StopReason::ToolCall,
        }));
        serde_json::json!([{ "steps": steps }]).to_string()
    }

    /// A client launched with a configuration file that holds `settings`, and what its
    /// submissions record.
    fn launch(
        &self,
        settings: Settings,
    ) -> (crate::ClientRuntimeContext, SubmissionExecutionDescriptor) {
        let rule = settings.commands;
        let mut config: bcode_config::BcodeConfig = toml::from_str(&format!(
            "[agent.build.permission]\ncommand.\"*\" = \"{rule}\"\nwrite.runs = \"{rule}\""
        ))
        .unwrap();
        if let Some(marker) = self.prompt_marker {
            config.model.settings.insert(
                "fake_event_script_turns_by_prompt_marker".into(),
                format!(r#"{{"{marker}":{}}}"#, self.script()),
            );
        } else {
            config
                .model
                .settings
                .insert("fake_event_script_turns".into(), self.script());
        }
        let (_, mut client, descriptor) =
            crate::submission_recovery_tests::recovery_fixture_from(self.directory.path(), config);
        client.interaction_adapters = bcode_bundled_plugins::interaction_adapters("tui");
        (client, descriptor)
    }

    /// A daemon on the sessions below `root`, with a client that can answer.
    async fn daemon(&self, root: &Path, settings: Settings) -> Arc<ServerState> {
        let sessions = SessionManager::persistent(root.join("sessions")).unwrap();
        let mut state = crate::tests::test_server_state(sessions);
        let plugins = [
            crate::tests::shared_test_plugin(
                include_str!("../../../plugins/fake-provider-plugin/bcode-plugin.toml"),
                bcode_fake_provider_plugin::plugin_definition,
            ),
            crate::tests::shared_test_plugin(
                include_str!("../../../plugins/default-agents-plugin/bcode-plugin.toml"),
                bcode_default_agents_plugin::plugin_definition,
            ),
            crate::tests::shared_test_plugin(
                include_str!("../../../plugins/question-plugin/bcode-plugin.toml"),
                bcode_question_plugin::plugin_definition,
            ),
            crate::tests::shared_test_plugin(
                include_str!("../../../plugins/shell-plugin/bcode-plugin.toml"),
                bcode_shell_plugin::plugin_definition,
            ),
        ];
        state.plugins = crate::tests::load_test_plugins(
            &bcode_plugin::PluginSelection::all_enabled(),
            &plugins,
        )
        .unwrap();
        state.state_root = root.join("state");
        let (client, _) = self.launch(settings);
        // The daemon, including on restart, loads the rules from the fixture's file.
        let file = std::fs::read_to_string(self.directory.path().join("original.toml")).unwrap();
        state.startup_config.agent = bcode_config::decode_effective_config(&file).unwrap().agent;
        // As for real daemons; it keeps their permission requests apart.
        state.daemon_status.instance_id = SessionId::new().to_string();
        let state = Arc::new(state);
        state.share(&state);
        state
            .set_client_runtime_context(self.client, Some(client))
            .await;
        state
    }

    /// Run the whole turn in one daemon.
    async fn run(&self) -> Finished {
        let root = tempfile::tempdir().unwrap();
        let state = Box::pin(self.daemon(root.path(), ASK)).await;
        let session = self.submit(&state).await;
        let finished = self.answer(&state, session).await;
        state.request_shutdown();
        drop(state);
        assert_eq!(finished.outcome, ModelTurnOutcome::Completed);
        assert_eq!(
            finished.asked.len(),
            self.calls.len(),
            "each call waits: {:#?}",
            finished.history
        );
        finished
    }

    /// Give a new session the prompt that makes the model call.
    async fn submit(&self, state: &Arc<ServerState>) -> SessionId {
        let session = state
            .sessions
            .create_session(None, self.work())
            .await
            .unwrap()
            .id;
        self.prompt(state, session).await;
        session
    }

    /// Give `session` the prompt that makes the model call.
    async fn prompt(&self, state: &Arc<ServerState>, session: SessionId) {
        SessionApplicationHandle::new(state, self.client)
            .submit_prompt(
                session,
                SubmissionId("work".into()),
                "work".into(),
                SubmissionPlacement::FollowUp,
                false,
                TurnAdmissionMetadata::default(),
            )
            .await
            .unwrap();
    }

    /// Start a daemon on what an earlier one had stored.
    async fn restart(
        &self,
        root: &Path,
        history: &[SessionEvent],
        settings: Settings,
    ) -> Arc<ServerState> {
        let state = self.stopped(root, history, settings).await;
        recover_abandoned_session_runtime_work(&state, history[0].session_id)
            .await
            .unwrap();
        state
    }

    /// A daemon on what an earlier one had stored, before it recovers the session.
    async fn stopped(
        &self,
        root: &Path,
        history: &[SessionEvent],
        settings: Settings,
    ) -> Arc<ServerState> {
        let mut history = history.to_vec();
        if settings.began_with {
            let descriptor = self.launch(settings).1;
            for event in &mut history {
                if let SessionEventKind::SubmissionAccepted { submission } = &mut event.kind {
                    submission.execution_descriptor = Some(Box::new(descriptor.clone()));
                }
            }
        }
        store(&root.join("sessions"), &history).await;
        Box::pin(self.daemon(root, settings)).await
    }

    /// [`Self::restart`], and answer until the turn is over.
    async fn resume(&self, history: &[SessionEvent], settings: Settings) -> Finished {
        let root = tempfile::tempdir().unwrap();
        let state = self.restart(root.path(), history, settings).await;
        let finished = self.answer(&state, history[0].session_id).await;
        state.request_shutdown();
        finished
    }

    /// Answer what the user is asked until the turn is over.
    async fn answer(&self, state: &Arc<ServerState>, session: SessionId) -> Finished {
        let mut asked = Vec::new();
        for _ in 0..1_000 {
            for permission in interaction_operations::list_permissions(state).await {
                let call = self.call(&permission.tool_call_id);
                assert_eq!(
                    serde_json::from_str::<serde_json::Value>(&permission.arguments_json).unwrap(),
                    call.request().arguments,
                    "the user sees the call that runs"
                );
                if interaction_operations::resolve_permission(
                    state,
                    &permission.permission_id,
                    matches!(call, Call::Allowed(_)),
                    false,
                )
                .await
                {
                    asked.push(permission.tool_call_id);
                }
            }
            for exchange in interaction_operations::list_pending_tool_exchanges(state).await {
                if interaction_operations::resolve_tool_exchange(
                    state,
                    self.client,
                    &exchange.request.exchange_id,
                    ToolExchangeResolution::Responded {
                        payload: serde_json::json!({
                            "status": "answered",
                            "questions": [{ "question_index": 0, "selected": ["Postgres"] }],
                        }),
                    },
                )
                .await
                .unwrap()
                {
                    asked.push(exchange.request.invocation_id.clone());
                }
            }
            let history = state.sessions.session_history(session).await.unwrap();
            if let Some(outcome) = history.iter().find_map(|event| match event.kind {
                SessionEventKind::ModelTurnFinished { outcome, .. } => Some(outcome),
                _ => None,
            }) {
                return Finished {
                    history,
                    outcome,
                    asked,
                };
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let history = state.sessions.session_history(session).await.unwrap();
        panic!("the turn does not end; asked {asked:?}: {history:#?}");
    }

    fn call(&self, id: &str) -> Call {
        *self.calls.iter().find(|call| call.id() == id).unwrap()
    }

    /// Stop after each event of `history` that was stored while the round was open, and check that
    /// the next daemon finishes the turn, with every call run at most once.
    async fn every_step(&self, history: &[SessionEvent]) {
        for end in open_round(history) {
            // Recovery does not read traces.
            if splits_a_transaction(history, end)
                || matches!(history[end - 1].kind, SessionEventKind::TraceEvent { .. })
            {
                continue;
            }
            self.take_runs();
            let stored = &history[..end];
            let step = format!("stopped after {:?}", stored[end - 1].kind);
            let finished = Box::pin(self.resume(stored, ASK)).await;
            assert_eq!(finished.outcome, ModelTurnOutcome::Completed, "{step}");

            let started = started(stored);
            let settled = results(stored);
            let decided = decided(stored);
            let expected = self
                .calls
                .iter()
                .filter(|call| matches!(call, Call::Allowed(_)))
                .map(|call| call.id().to_owned())
                .filter(|id| !started.contains(id) && !settled.contains_key(id))
                .collect::<Vec<_>>();
            assert_eq!(self.take_runs(), expected, "{step}");
            for asked in &finished.asked {
                assert!(!decided.contains(asked), "{asked} asked twice: {step}");
            }
            self.check_results(&finished.history, &started, &settled, &shown(stored), &step);
            assert!(
                open_round(&finished.history).end < finished.history.len(),
                "the round is closed: {step}"
            );
        }
    }

    /// Every call has one result, which says truthfully what became of it.
    fn check_results(
        &self,
        history: &[SessionEvent],
        started: &BTreeSet<String>,
        settled: &BTreeMap<String, Vec<(String, bool)>>,
        shown: &BTreeSet<String>,
        step: &str,
    ) {
        let results = results(history);
        for call in &self.calls {
            let found = results
                .get(call.id())
                .unwrap_or_else(|| panic!("no result for {}: {step}: {history:#?}", call.id()));
            assert_eq!(found.len(), 1, "{}: {found:?}: {step}", call.id());
            let (output, is_error) = &found[0];
            match call {
                // The user had not seen the question yet, so its call is a started one.
                Call::Question(id) if started.contains(*id) && !shown.contains(*id) => {
                    assert!(output.contains("could not be verified"), "{output}: {step}");
                }
                Call::Question(_) => assert!(output.contains("Postgres"), "{output}: {step}"),
                Call::Declined(_) => assert!(is_error, "{output}: {step}"),
                Call::Allowed(id) if started.contains(*id) && !settled.contains_key(*id) => {
                    assert!(output.contains("could not be verified"), "{output}: {step}");
                }
                Call::Allowed(_) => assert!(!is_error, "{output}: {step}"),
            }
        }
    }
}

/// Write `history` as the store of a daemon that is gone.
async fn store(root: &Path, history: &[SessionEvent]) {
    let session = history[0].session_id;
    let mut events = history.iter();
    while let Some(event) = events.next() {
        if let SessionEventKind::DurableInteractionCommitted { operation } = &event.kind {
            // Such an operation brings the rest of its transaction with it.
            for _ in 1..transaction_length(&event.kind) {
                events.next();
            }
            SessionManager::persistent(root)
                .unwrap()
                .commit_durable_interaction(session, operation.clone(), Arc::new(Unfenced))
                .await
                .unwrap();
        } else {
            bcode_session::db::SessionDb::open_turso_in_root(session, root)
                .await
                .unwrap()
                .append_event(event)
                .await
                .unwrap_or_else(|error| panic!("{error}: {event:?}"));
        }
    }
}

/// Nobody else writes the store of a daemon that is gone.
#[derive(Debug)]
struct Unfenced;

impl bcode_session::DurableInteractionCommitGuard for Unfenced {
    fn validate(&self) -> Result<(), bcode_session::SessionError> {
        Ok(())
    }
}

/// The lengths of the history at which its round is open.
fn open_round(history: &[SessionEvent]) -> std::ops::Range<usize> {
    let changes = |open: bool| {
        history
            .iter()
            .enumerate()
            .filter_map(move |(index, event)| {
                matches!(&event.kind, SessionEventKind::TurnRoundChanged { round, .. }
                if matches!(round, TurnRoundState::Open { .. }) == open)
                .then_some(index + 1)
            })
    };
    let open = changes(true).next().expect("the round was saved");
    open..changes(false).next_back().expect("the round was closed")
}

/// Change the round wherever `history` stores it.
fn change_round(history: &mut [SessionEvent], change: impl Fn(&mut OpenTurnRound)) {
    for event in history {
        if let SessionEventKind::TurnRoundChanged {
            round: TurnRoundState::Open { round },
            ..
        } = &mut event.kind
        {
            change(round);
        }
    }
}

/// Whether the last stored round is open.
fn is_open(history: &[SessionEvent]) -> bool {
    history.iter().rev().find_map(|event| match &event.kind {
        SessionEventKind::TurnRoundChanged { round, .. } => {
            Some(matches!(round, TurnRoundState::Open { .. }))
        }
        _ => None,
    }) == Some(true)
}

/// Wait until `holds` is true of the stored history.
async fn stored_until(
    state: &ServerState,
    session: SessionId,
    holds: impl Fn(&[SessionEvent]) -> bool,
) -> Vec<SessionEvent> {
    for _ in 0..1_000 {
        let history = state.sessions.session_history(session).await.unwrap();
        if holds(&history) {
            return history;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let history = state.sessions.session_history(session).await.unwrap();
    panic!("it does not happen: {history:#?}");
}

/// How many events are stored together, starting with one of `kind`.
const fn transaction_length(kind: &SessionEventKind) -> usize {
    match kind {
        SessionEventKind::DurableInteractionCommitted { operation } => match operation.transition {
            DurableInteractionTransition::Complete { .. } => 3,
            DurableInteractionTransition::Settle { .. } => 2,
            _ => 1,
        },
        _ => 1,
    }
}

/// Whether the event after `end` is stored together with the one before.
fn splits_a_transaction(history: &[SessionEvent], end: usize) -> bool {
    (1..3).any(|back| end >= back && transaction_length(&history[end - back].kind) > back)
}

/// The calls whose effects may have begun.
fn started(history: &[SessionEvent]) -> BTreeSet<String> {
    history
        .iter()
        .filter_map(|event| match &event.kind {
            SessionEventKind::ToolInvocationLifecycle { event } => {
                Some(event.invocation_id.clone())
            }
            _ => None,
        })
        .collect()
}

/// The calls whose question is stored as a wait, which happens before a client sees it.
fn shown(history: &[SessionEvent]) -> BTreeSet<String> {
    history
        .iter()
        .filter_map(|event| match &event.kind {
            SessionEventKind::DurableInteractionCommitted { operation } => {
                Some(operation.key.invocation_id.clone())
            }
            _ => None,
        })
        .collect()
}

/// The calls the user had decided about.
fn decided(history: &[SessionEvent]) -> BTreeSet<String> {
    let mut requests = BTreeMap::new();
    let mut decided = BTreeSet::new();
    for event in history {
        match &event.kind {
            SessionEventKind::PermissionRequested {
                permission_id,
                tool_call_id,
                ..
            } => {
                requests.insert(permission_id, tool_call_id);
            }
            SessionEventKind::PermissionResolved { permission_id, .. } => {
                decided.insert(requests[permission_id].clone());
            }
            _ => {}
        }
    }
    decided
}

/// The recorded results by call: the output, and whether it is an error.
fn results(history: &[SessionEvent]) -> BTreeMap<String, Vec<(String, bool)>> {
    let mut results = BTreeMap::<_, Vec<_>>::new();
    for event in history {
        if let SessionEventKind::ToolInvocationResultRecorded { record } = &event.kind {
            results
                .entry(record.invocation_id.clone())
                .or_default()
                .push((record.model_output.clone(), record.is_error));
        }
    }
    results
}

fn said(history: &[SessionEvent], needle: &str) -> bool {
    history.iter().any(|event| {
        matches!(&event.kind, SessionEventKind::SystemMessage { text } if text.contains(needle))
    })
}

/// The events up to the first one that matches.
fn until(
    history: &[SessionEvent],
    matches: impl Fn(&SessionEventKind) -> bool,
) -> Vec<SessionEvent> {
    let end = history
        .iter()
        .position(|event| matches(&event.kind))
        .expect("the step was stored");
    history[..=end].to_vec()
}

const fn asks(kind: &SessionEventKind) -> bool {
    matches!(kind, SessionEventKind::PermissionRequested { .. })
}

const fn allows(kind: &SessionEventKind) -> bool {
    matches!(
        kind,
        SessionEventKind::PermissionResolved { approved: true, .. }
    )
}

#[tokio::test]
async fn a_call_that_waits_for_permission_survives_a_stop_at_each_step() {
    let scenario = Scenario::new(&[Call::Allowed("only")]);
    let live = scenario.run().await;
    assert_eq!(scenario.take_runs(), ["only"]);
    scenario.every_step(&live.history).await;

    // The daemon that recovers may stop at each step as well.
    let recovered = scenario.resume(&until(&live.history, asks), ASK).await;
    scenario.every_step(&recovered.history).await;
}

#[tokio::test]
async fn parallel_calls_that_wait_for_permission_survive_a_stop_at_each_step() {
    let scenario = Scenario::new(&[
        Call::Allowed("first"),
        Call::Declined("second"),
        Call::Allowed("third"),
    ]);
    let live = scenario.run().await;
    assert_eq!(scenario.take_runs(), ["first", "third"]);
    scenario.every_step(&live.history).await;
}

#[tokio::test]
async fn a_question_survives_a_stop_at_each_step() {
    let scenario = Scenario::new(&[Call::Question("only")]);
    let live = scenario.run().await;
    scenario.every_step(&live.history).await;
}

#[tokio::test]
async fn a_question_beside_a_command_survives_a_stop_at_each_step() {
    let scenario = Scenario::new(&[Call::Question("ask"), Call::Allowed("run")]);
    let live = scenario.run().await;
    assert_eq!(scenario.take_runs(), ["run"]);
    scenario.every_step(&live.history).await;
}

#[tokio::test]
async fn a_rule_that_denies_now_wins_over_the_request_and_the_approval() {
    let scenario = Scenario::new(&[Call::Allowed("only")]);
    let live = scenario.run().await;
    scenario.take_runs();
    let deny = Settings {
        commands: "deny",
        began_with: true,
    };
    for step in [asks as fn(&SessionEventKind) -> bool, allows] {
        let finished = scenario.resume(&until(&live.history, step), deny).await;
        assert_eq!(finished.outcome, ModelTurnOutcome::Completed);
        assert!(finished.asked.is_empty(), "{:?}", finished.asked);
        assert_eq!(scenario.take_runs(), Vec::<String>::new());
        let results = results(&finished.history);
        assert!(matches!(results["only"].as_slice(), [(_, true)]));
        assert!(
            said(&finished.history, "do not allow it"),
            "the user is told"
        );
        assert_eq!(
            decided(&finished.history).len(),
            1,
            "no request stays open in the history"
        );
    }
}

#[tokio::test]
async fn a_rule_that_allows_now_does_not_answer_for_the_user() {
    let scenario = Scenario::new(&[Call::Declined("only")]);
    let live = scenario.run().await;
    let allow = Settings {
        commands: "allow",
        began_with: true,
    };
    let finished = scenario.resume(&until(&live.history, asks), allow).await;
    assert_eq!(finished.asked, ["only"]);
    assert_eq!(scenario.take_runs(), Vec::<String>::new());
}

#[tokio::test]
async fn an_approval_does_not_count_for_a_call_that_is_judged_differently_now() {
    let scenario = Scenario::new(&[Call::Allowed("only")]);
    let live = scenario.run().await;
    scenario.take_runs();
    let mut stored = until(&live.history, allows);
    change_round(&mut stored, |round| {
        round.calls[0].checked = Some("0".repeat(64));
    });
    let finished = scenario.resume(&stored, ASK).await;
    assert_eq!(finished.outcome, ModelTurnOutcome::Completed);
    assert_eq!(finished.asked, ["only"]);
    assert!(
        finished.history.iter().any(|event| matches!(
            &event.kind,
            SessionEventKind::PermissionRequested { policy_reason: Some(reason), .. }
                if reason.contains("You are asked again")
        )),
        "the user is told"
    );
    assert_eq!(scenario.take_runs(), ["only"]);
}

#[tokio::test]
async fn a_turn_whose_configuration_changed_ends_without_running_its_calls() {
    let scenario = Scenario::new(&[Call::Allowed("only")]);
    let live = scenario.run().await;
    scenario.take_runs();
    let other = Settings {
        commands: "deny",
        ..ASK
    };
    let finished = scenario.resume(&until(&live.history, asks), other).await;
    assert_eq!(finished.outcome, ModelTurnOutcome::Error);
    assert_eq!(finished.asked, Vec::<String>::new());
    assert!(said(&finished.history, "cannot go on with its tool calls"));
    assert_eq!(scenario.take_runs(), Vec::<String>::new());
    assert_eq!(results(&finished.history)["only"].len(), 1);
}

#[tokio::test]
async fn cancelling_the_recovered_turn_runs_nothing() {
    for call in [Call::Allowed("only"), Call::Question("only")] {
        let scenario = Scenario::new(&[call]);
        let live = scenario.run().await;
        scenario.take_runs();
        let root = tempfile::tempdir().unwrap();
        let stored = until(&live.history, |kind| {
            asks(kind) || matches!(kind, SessionEventKind::DurableInteractionCommitted { .. })
        });
        let state = scenario.restart(root.path(), &stored, ASK).await;
        let session = stored[0].session_id;
        let shown = async {
            while interaction_operations::list_permissions(&state)
                .await
                .is_empty()
                && interaction_operations::list_pending_tool_exchanges(&state)
                    .await
                    .is_empty()
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), shown)
            .await
            .expect("the call waits again");
        SessionApplicationHandle::new(&state, scenario.client)
            .cancel_session_turn(session, false, None)
            .await
            .unwrap();
        let finished = scenario.answer(&state, session).await;
        assert_eq!(finished.outcome, ModelTurnOutcome::Cancelled);
        assert!(finished.asked.is_empty(), "{:?}", finished.asked);
        assert_eq!(scenario.take_runs(), Vec::<String>::new());
        assert_eq!(results(&finished.history)["only"].len(), 1);
        state.request_shutdown();
    }
}

/// A turn of two parallel calls that is cancelled once the user had allowed the second one.
async fn cancelled_batch(scenario: &Scenario) -> Vec<SessionEvent> {
    let root = tempfile::tempdir().unwrap();
    let state = Box::pin(scenario.daemon(root.path(), ASK)).await;
    let session = scenario.submit(&state).await;
    let mut waiting = Vec::new();
    for _ in 0..1_000 {
        waiting = interaction_operations::list_permissions(&state).await;
        if waiting.len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let ready = waiting
        .iter()
        .find(|permission| permission.tool_call_id == "ready")
        .expect("both calls wait");
    assert!(
        interaction_operations::resolve_permission(&state, &ready.permission_id, true, false).await
    );
    SessionApplicationHandle::new(&state, scenario.client)
        .cancel_session_turn(session, false, None)
        .await
        .unwrap();
    let finished = scenario.answer(&state, session).await;
    state.request_shutdown();
    drop(state);
    assert_eq!(finished.outcome, ModelTurnOutcome::Cancelled);
    finished.history
}

const fn cancels(kind: &SessionEventKind) -> bool {
    matches!(kind, SessionEventKind::ModelTurnCancelRequested { .. })
}

#[tokio::test]
async fn a_cancelled_batch_never_runs_after_a_stop_at_each_step() {
    let scenario = Scenario::new(&[Call::Allowed("waits"), Call::Allowed("ready")]);
    let live = cancelled_batch(&scenario).await;
    assert_eq!(scenario.take_runs(), Vec::<String>::new());
    let first = |matches: fn(&SessionEventKind) -> bool| {
        live.iter().position(|event| matches(&event.kind)).unwrap()
    };
    assert!(
        first(cancels)
            < first(|kind| matches!(
                kind,
                SessionEventKind::PermissionResolved {
                    approved: false,
                    ..
                }
            )),
        "the cancellation is stored before the waiting call is declined"
    );
    let mut steps = 0;
    for end in open_round(&live) {
        if !live[..end].iter().any(|event| cancels(&event.kind)) {
            continue;
        }
        steps += 1;
        let step = format!("stopped after {:?}", live[end - 1].kind);
        let finished = scenario.resume(&live[..end], ASK).await;
        assert_eq!(finished.outcome, ModelTurnOutcome::Cancelled, "{step}");
        assert!(finished.asked.is_empty(), "{step}");
        assert_eq!(scenario.take_runs(), Vec::<String>::new(), "{step}");
        let results = results(&finished.history);
        for call in ["waits", "ready"] {
            assert!(matches!(results[call].as_slice(), [(_, true)]), "{step}");
        }
        assert!(!is_open(&finished.history), "{step}");
    }
    assert!(
        steps > 1,
        "the turn was stopped while it was being cancelled"
    );
}

#[tokio::test]
async fn a_turn_that_cannot_be_set_up_again_settles_its_calls() {
    for call in [Call::Allowed("only"), Call::Question("only")] {
        let scenario = Scenario::new(&[call, Call::Allowed("other")]);
        let live = scenario.run().await;
        scenario.take_runs();
        let mut stored = until(&live.history, |kind| {
            matches!(kind, SessionEventKind::DurableInteractionCommitted { .. })
                || (matches!(call, Call::Allowed(_)) && asks(kind))
        });
        // The dispatch accepts the submission, and the setup of its turn refuses it.
        for event in &mut stored {
            let admission = match &mut event.kind {
                SessionEventKind::SubmissionAccepted { submission } => &mut submission.admission,
                SessionEventKind::SubmissionActivated { admission, .. } => admission,
                _ => continue,
            };
            admission.execution.model_id = Some("another-model".into());
        }
        let root = tempfile::tempdir().unwrap();
        let state = scenario.restart(root.path(), &stored, ASK).await;
        let session = stored[0].session_id;
        let finished = scenario.answer(&state, session).await;
        assert_eq!(finished.outcome, ModelTurnOutcome::ProviderUnavailable);
        assert_eq!(finished.asked, Vec::<String>::new());
        assert_eq!(scenario.take_runs(), Vec::<String>::new());
        let found = results(&finished.history);
        for call in ["only", "other"] {
            assert!(
                matches!(found.get(call).map(Vec::as_slice), Some([(_, true)])),
                "{call}: {found:?}"
            );
        }
        assert!(said(&finished.history, "had not started were not run"));
        assert!(!said(&finished.history, "do not allow it"));
        assert!(!is_open(&finished.history));
        // Nothing is left that a later recovery stumbles over.
        for _ in 0..200 {
            if state.session_current_turn(session).await.is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        recover_abandoned_session_runtime_work(&state, session)
            .await
            .unwrap();
        state.request_shutdown();
    }
}

#[tokio::test]
async fn a_round_waits_while_its_configuration_is_not_available() {
    let scenario = Scenario::new(&[Call::Allowed("only")]);
    let live = scenario.run().await;
    scenario.take_runs();
    let stored = until(&live.history, asks);
    let session = stored[0].session_id;
    let root = tempfile::tempdir().unwrap();
    let state = scenario.stopped(root.path(), &stored, ASK).await;
    let configuration = scenario.directory.path().join("original.toml");
    let away = scenario.directory.path().join("away.toml");
    std::fs::rename(&configuration, &away).unwrap();
    let sessions = root.path().join("sessions");
    crate::session_feed_publisher::start(&state, sessions.clone());
    for _ in 0..2 {
        recover_abandoned_session_runtime_work(&state, session)
            .await
            .unwrap();
    }
    feed_shows(&sessions, session, true).await;
    let history = state.sessions.session_history(session).await.unwrap();
    assert!(is_open(&history));
    assert!(results(&history).is_empty());
    let told = history.iter().filter(|event| {
        matches!(&event.kind, SessionEventKind::SystemMessage { text }
            if text.contains("not available right now"))
    });
    assert_eq!(told.count(), 1, "the user is told once");

    std::fs::rename(&away, &configuration).unwrap();
    recover_abandoned_session_runtime_work(&state, session)
        .await
        .unwrap();
    let finished = scenario.answer(&state, session).await;
    assert_eq!(finished.outcome, ModelTurnOutcome::Completed);
    assert_eq!(finished.asked, ["only"]);
    assert_eq!(scenario.take_runs(), ["only"]);
    feed_shows(&sessions, session, false).await;
    state.request_shutdown();
}

/// Wait until the published feed says whether the session is busy.
async fn feed_shows(sessions: &Path, session: SessionId, busy: bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while bcode_session_feed::read_marker(sessions, session)
            .expect("readable")
            .is_none_or(|marker| marker.busy != busy)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the feed shows it");
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn a_dead_daemons_round_goes_on_once_when_attach_and_takeover_both_recover_it() {
    let scenario = Scenario::new(&[Call::Allowed("only")]);
    let live = scenario.run().await;
    // The second time, this daemon makes the last attempt there is.
    for earlier in [0, 2] {
        scenario.take_runs();
        let mut stored = until(&live.history, asks);
        change_round(&mut stored, |round| round.attempts = earlier);
        let session = stored[0].session_id;
        let root = tempfile::tempdir().unwrap();
        let state = scenario.stopped(root.path(), &stored, ASK).await;
        // It runs already when the other daemon dies, so that opening the session announces it.
        crate::orphan_recovery::start(&state).await;
        let mut takeovers = state.sessions.subscribe_ownership_takeovers().unwrap();
        crate::session_migration_execution::tests::leave_dead_owner(
            &root.path().join("sessions"),
            session,
        );
        let (_, attached) =
            crate::session_operations::prepare_attachment(&state, session, scenario.client).await;
        attached.unwrap();
        // Once more, before the runtime has begun with the turn.
        assert!(
            crate::turn_rounds::recover(&state, session, &[])
                .await
                .unwrap()
        );
        assert!(!crate::turn_rounds::is_kept(&state, session));
        let announced = tokio::time::timeout(Duration::from_secs(10), takeovers.recv()).await;
        assert_eq!(announced.unwrap().unwrap(), session);

        let finished = scenario.answer(&state, session).await;
        assert_eq!(finished.outcome, ModelTurnOutcome::Completed);
        assert_eq!(finished.asked, ["only"]);
        assert_eq!(scenario.take_runs(), ["only"]);
        let attempts =
            finished.history[stored.len()..]
                .iter()
                .filter_map(|event| match &event.kind {
                    SessionEventKind::TurnRoundChanged {
                        round: TurnRoundState::Open { round },
                        ..
                    } if round.attempts > 0 => Some(round.attempts),
                    _ => None,
                });
        assert_eq!(attempts.collect::<Vec<_>>(), [earlier + 1]);
        state.request_shutdown();
    }
}

#[tokio::test]
async fn a_round_is_given_up_after_three_attempts_that_reached_nobody() {
    let scenario = Scenario::new(&[Call::Allowed("only")]);
    let live = scenario.run().await;
    scenario.take_runs();
    // Every daemon stops as soon as it has stored its attempt.
    let mut stored = until(&live.history, asks);
    for attempt in 1..=3 {
        let begins = |kind: &SessionEventKind| {
            matches!(kind, SessionEventKind::TurnRoundChanged {
                round: TurnRoundState::Open { round }, ..
            } if round.attempts == attempt)
        };
        let finished = scenario.resume(&stored, ASK).await;
        assert_eq!(finished.outcome, ModelTurnOutcome::Completed);
        assert_eq!(finished.asked, ["only"]);
        assert_eq!(scenario.take_runs(), ["only"]);
        stored = until(&finished.history, begins);
    }
    let finished = scenario.resume(&stored, ASK).await;
    assert_eq!(finished.outcome, ModelTurnOutcome::Error);
    assert_eq!(finished.asked, Vec::<String>::new());
    assert_eq!(scenario.take_runs(), Vec::<String>::new());
    assert!(matches!(
        results(&finished.history)["only"].as_slice(),
        [(_, true)]
    ));
    assert!(said(&finished.history, "stopped three times"));
}

#[tokio::test]
async fn a_restart_that_reached_the_user_is_not_an_attempt() {
    for call in [Call::Allowed("only"), Call::Question("only")] {
        let scenario = Scenario::new(&[call]);
        let live = scenario.run().await;
        let mut stored = until(&live.history, |kind| {
            asks(kind) || matches!(kind, SessionEventKind::DurableInteractionCommitted { .. })
        });
        for _ in 0..4 {
            let root = tempfile::tempdir().unwrap();
            let state = scenario.restart(root.path(), &stored, ASK).await;
            let before = stored.len();
            stored = stored_until(&state, stored[0].session_id, |history| {
                history.len() > before
                    && history.iter().rev().find_map(|event| match &event.kind {
                        SessionEventKind::TurnRoundChanged {
                            round: TurnRoundState::Open { round },
                            ..
                        } => Some(round.attempts),
                        _ => None,
                    }) == Some(0)
                    && history[before..].iter().any(|event| {
                        matches!(event.kind, SessionEventKind::TurnRoundChanged { .. })
                    })
            })
            .await;
            state.request_shutdown();
        }
        scenario.take_runs();
        let finished = scenario.resume(&stored, ASK).await;
        assert_eq!(finished.outcome, ModelTurnOutcome::Completed);
        assert_eq!(finished.asked, ["only"]);
    }
}

/// Turn the shell call of `history` into one of a tool that the application `app` provides.
fn provided_by_an_application(history: &mut [SessionEvent]) {
    change_round(history, |round| {
        round.calls[0].provider = Some("app".into());
    });
    for event in history {
        if let SessionEventKind::PositionedToolCallRequested { tool_name, .. }
        | SessionEventKind::PermissionRequested { tool_name, .. } = &mut event.kind
        {
            *tool_name = "app.lookup".into();
        }
    }
}

#[tokio::test]
async fn a_call_waits_for_the_application_that_provides_its_tool() {
    let scenario = Scenario::new(&[Call::Declined("only")]);
    let live = scenario.run().await;
    let mut stored = until(&live.history, asks);
    provided_by_an_application(&mut stored);
    let session = stored[0].session_id;

    // The user gives up.
    let root = tempfile::tempdir().unwrap();
    let state = scenario.restart(root.path(), &stored, ASK).await;
    let history = stored_until(&state, session, |history| {
        said(history, "the application `app`")
    })
    .await;
    assert!(is_open(&history));
    assert!(results(&history).is_empty());
    assert!(!said(&history, "do not allow it"));
    assert!(
        SessionApplicationHandle::new(&state, scenario.client)
            .cancel_session_turn(session, false, None)
            .await
            .unwrap()
    );
    let finished = scenario.answer(&state, session).await;
    assert_eq!(finished.outcome, ModelTurnOutcome::Cancelled);
    assert!(matches!(
        results(&finished.history)["only"].as_slice(),
        [(_, true)]
    ));
    assert!(finished.history.iter().any(|event| cancels(&event.kind)));
    state.request_shutdown();
    drop(state);

    // The application comes back.
    let root = tempfile::tempdir().unwrap();
    let state = scenario.restart(root.path(), &stored, ASK).await;
    let sockets = crate::tests::test_socket_dir().unwrap();
    let endpoint = bcode_ipc::IpcEndpoint::unix_socket(sockets.path().join("server.sock"));
    let listener = crate::LocalIpcListener::bind(&endpoint).unwrap();
    let serving = Arc::clone(&state);
    let server = tokio::spawn(async move {
        while let Ok(stream) = listener.accept().await {
            let state = Arc::clone(&serving);
            tokio::spawn(async move {
                let _ = crate::handle_client(stream, state).await;
            });
        }
    });
    let mut application = crate::client_tools_tests::client(&endpoint)
        .client_tool_provider(
            "app",
            vec![bcode_tool::client_tool::ClientToolDescriptor {
                name: "app.lookup".into(),
                description: "Look up a key".into(),
                input_schema: serde_json::json!({ "type": "object" }),
                policy: bcode_tool::client_tool::ClientToolPolicy::Mutating,
                max_duration_ms: 5_000,
            }],
        )
        .await
        .unwrap();
    application.claim_session(session).await.unwrap();
    let finished = scenario.answer(&state, session).await;
    assert_eq!(finished.outcome, ModelTurnOutcome::Completed);
    assert_eq!(finished.asked, ["only"]);
    assert_eq!(results(&finished.history)["only"].len(), 1);
    state.request_shutdown();
    drop(state);
    server.abort();
}

/// A child that the call `only` of `parent` delegates. It ends with the turn `ends_with`, if any.
pub fn delegated(
    parent: SessionId,
    child: SessionId,
    working_directory: PathBuf,
    ends_with: Option<String>,
) -> bcode_session_models::SessionSpawnRequest {
    bcode_session_models::SessionSpawnRequest {
        version: 1,
        creation: bcode_session_models::SessionChildCreateRequest {
            child_id: child,
            parent_id: parent,
            name: None,
            working_directory,
        },
        worktree_directory: None,
        input: "part of the work".into(),
        admission: TurnAdmissionMetadata {
            origin: Some(bcode_session_models::TurnOrigin {
                producer: "test".into(),
                correlation_id: None,
                display_label: None,
            }),
            idempotency_key: Some(child.to_string()),
            ..TurnAdmissionMetadata::default()
        },
        auth_profile: None,
        managed: None,
        delegation: Some(Box::new(
            bcode_session_models::delegation::SessionDelegationIntent {
                version: bcode_session_models::delegation::SESSION_DELEGATION_INTENT_VERSION,
                producer_plugin_id: "test".into(),
                invocation_id: "only".into(),
                cancel_with_turn: ends_with.is_some(),
                delegating_turn_id: ends_with,
                permissions:
                    bcode_session_models::delegation::SessionDelegationPermissions::Inherit,
                notify_parent: true,
            },
        )),
    }
}

#[tokio::test]
async fn an_interrupted_delegation_names_the_session_it_started() {
    let scenario = Scenario::new(&[Call::Allowed("only")]);
    let live = scenario.run().await;
    let stored = until(&live.history, |kind| {
        matches!(kind, SessionEventKind::ToolInvocationLifecycle { .. })
    });
    let parent = stored[0].session_id;
    let child = SessionId::new();
    let root = tempfile::tempdir().unwrap();
    let state = scenario.stopped(root.path(), &stored, ASK).await;
    state
        .sessions
        .create_spawning_session(delegated(parent, child, scenario.work(), None))
        .await
        .unwrap();
    recover_abandoned_session_runtime_work(&state, parent)
        .await
        .unwrap();
    let finished = scenario.answer(&state, parent).await;
    let results = results(&finished.history);
    let [(output, true)] = results["only"].as_slice() else {
        panic!("{results:?}");
    };
    assert!(output.contains(&child.to_string()), "{output}");
    assert!(output.contains("may still be running"), "{output}");
    state.request_shutdown();
}

#[tokio::test]
async fn a_call_that_is_judged_differently_is_asked_about_again_after_a_stop_at_each_step() {
    let scenario = Scenario::new(&[Call::Allowed("only")]);
    let live = scenario.run().await;
    for step in [asks as fn(&SessionEventKind) -> bool, allows] {
        let mut stored = until(&live.history, step);
        change_round(&mut stored, |round| {
            round.calls[0].checked = Some("0".repeat(64));
        });
        let before = stored.len();
        let recovered = scenario.resume(&stored, ASK).await;
        let asked_again = before
            + recovered.history[before..]
                .iter()
                .position(|event| asks(&event.kind))
                .expect("the user is asked again");
        // Until the new request is answered, the user has not decided about this call.
        for end in before..=asked_again + 1 {
            scenario.take_runs();
            let step = format!("stopped after {:?}", recovered.history[end - 1].kind);
            let finished = scenario.resume(&recovered.history[..end], ASK).await;
            assert_eq!(finished.outcome, ModelTurnOutcome::Completed, "{step}");
            assert_eq!(finished.asked, ["only"], "{step}");
            assert_eq!(scenario.take_runs(), ["only"], "{step}");
        }
        // The answer to the new request counts.
        let answered = asked_again
            + recovered.history[asked_again..]
                .iter()
                .position(|event| allows(&event.kind))
                .unwrap();
        scenario.take_runs();
        let finished = scenario.resume(&recovered.history[..=answered], ASK).await;
        assert!(finished.asked.is_empty(), "{:?}", finished.asked);
        assert_eq!(scenario.take_runs(), ["only"]);
    }
}

/// `history` up to its first request, which the user has allowed since. The second call was not asked
/// about yet. Returns the call that was.
fn first_is_approved(history: &[SessionEvent]) -> (Vec<SessionEvent>, String) {
    let mut stored = until(history, asks);
    let mut event = stored.last().unwrap().clone();
    let SessionEventKind::PermissionRequested {
        permission_id,
        tool_call_id,
        ..
    } = event.kind
    else {
        unreachable!("the history ends with a request");
    };
    event.sequence += 1;
    event.kind = SessionEventKind::PermissionResolved {
        permission_id,
        approved: true,
    };
    stored.push(event);
    (stored, tool_call_id)
}

#[tokio::test]
async fn no_call_runs_in_another_directory_than_it_was_requested_for() {
    let scenario = Scenario::new(&[Call::Allowed("one"), Call::Allowed("two")]);
    let live = scenario.run().await;
    scenario.take_runs();
    let (stored, _) = first_is_approved(&live.history);
    let session = stored[0].session_id;
    // The other call is allowed by a rule.
    let settings = Settings {
        commands: "allow",
        began_with: true,
    };
    let other = scenario.directory.path().join("other");
    std::fs::create_dir(&other).unwrap();
    for moves in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let state = scenario.stopped(root.path(), &stored, settings).await;
        if moves {
            crate::session_operations::change_working_directory(&state, session, other.clone())
                .await
                .unwrap();
        }
        recover_abandoned_session_runtime_work(&state, session)
            .await
            .unwrap();
        let finished = scenario.answer(&state, session).await;
        state.request_shutdown();
        drop(state);
        assert!(finished.asked.is_empty(), "{:?}", finished.asked);
        assert!(!is_open(&finished.history));
        assert!(!other.join("runs").exists());
        let results = results(&finished.history);
        if moves {
            assert_eq!(finished.outcome, ModelTurnOutcome::Error);
            assert_eq!(scenario.take_runs(), Vec::<String>::new());
            assert!(said(&finished.history, "configuration or directory"));
        } else {
            assert_eq!(finished.outcome, ModelTurnOutcome::Completed);
            assert_eq!(scenario.take_runs(), ["one", "two"]);
        }
        for call in ["one", "two"] {
            assert!(matches!(results[call].as_slice(), [(_, failed)] if *failed == moves));
        }
    }
}

#[tokio::test]
async fn a_cancellation_during_recovery_leaves_no_open_round() {
    let scenario = Scenario::new(&[Call::Allowed("only")]);
    let live = scenario.run().await;
    scenario.take_runs();
    let stored = until(&live.history, asks);
    let session = stored[0].session_id;
    let turn = stored
        .iter()
        .find_map(|event| match &event.kind {
            SessionEventKind::TurnRoundChanged { turn_id, .. } => Some(turn_id.clone()),
            _ => None,
        })
        .unwrap();
    let root = tempfile::tempdir().unwrap();
    let state = scenario.stopped(root.path(), &stored, ASK).await;
    let lock = crate::restart_answers::recovery_lock(&state, session).await;
    let recovering = lock.lock().await;
    let cancelling = tokio::spawn({
        let state = Arc::clone(&state);
        let client = scenario.client;
        async move {
            SessionApplicationHandle::new(&state, client)
                .cancel_session_turn(session, false, Some(turn))
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let history = state.sessions.session_history(session).await.unwrap();
    assert_eq!(history.len(), stored.len(), "it waits for the recovery");
    recover_abandoned_session_runtime_work(&state, session)
        .await
        .unwrap();
    drop(recovering);
    assert!(cancelling.await.unwrap().unwrap());
    let finished = scenario.answer(&state, session).await;
    assert_eq!(finished.outcome, ModelTurnOutcome::Cancelled);
    assert!(finished.asked.is_empty(), "{:?}", finished.asked);
    assert_eq!(scenario.take_runs(), Vec::<String>::new());
    assert_eq!(results(&finished.history)["only"].len(), 1);
    assert!(!is_open(&finished.history));
    state.request_shutdown();
}

#[tokio::test]
async fn an_interrupted_turn_is_not_ended_while_a_recovery_goes_on_with_it() {
    let scenario = Scenario::new(&[Call::Allowed("only")]);
    let live = scenario.run().await;
    scenario.take_runs();
    let stored = until(&live.history, asks);
    let session = stored[0].session_id;
    let root = tempfile::tempdir().unwrap();
    let state = scenario.stopped(root.path(), &stored, ASK).await;
    let turn = crate::turn_rounds::kept_turn(&state, session)
        .await
        .expect("the stored round is open");
    let lock = crate::restart_answers::recovery_lock(&state, session).await;
    let recovering = lock.lock().await;
    let ending = tokio::spawn({
        let state = Arc::clone(&state);
        async move {
            crate::submission_recovery::end_interrupted_turn(&state, session, &turn)
                .await
                .unwrap_or(false)
        }
    });
    tokio::time::sleep(Duration::from_secs(1)).await;
    let history = state.sessions.session_history(session).await.unwrap();
    assert_eq!(history.len(), stored.len(), "it waits for the recovery");
    recover_abandoned_session_runtime_work(&state, session)
        .await
        .unwrap();
    drop(recovering);
    assert!(!ending.await.unwrap(), "the turn is live again");
    let finished = scenario.answer(&state, session).await;
    assert_eq!(finished.outcome, ModelTurnOutcome::Completed);
    assert_eq!(finished.asked, ["only"]);
    assert!(!finished.history.iter().any(|event| cancels(&event.kind)));
    assert!(!is_open(&finished.history));
    state.request_shutdown();
}

#[tokio::test]
async fn an_interrupted_child_does_not_go_on_with_its_open_round() {
    let scenario = Scenario::new(&[Call::Allowed("only")]);
    let live = scenario.run().await;
    scenario.take_runs();
    let mut stored = until(&live.history, asks);
    provided_by_an_application(&mut stored);
    let session = stored[0].session_id;
    // Before and after this daemon has recovered the session, whose application is away.
    for recovered in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let state = scenario.stopped(root.path(), &stored, ASK).await;
        if recovered {
            recover_abandoned_session_runtime_work(&state, session)
                .await
                .unwrap();
            assert!(crate::turn_rounds::is_kept(&state, session));
        }
        SessionApplicationHandle::new(&state, scenario.client)
            .submit_prompt(
                session,
                SubmissionId("later".into()),
                "later".into(),
                SubmissionPlacement::FollowUp,
                false,
                TurnAdmissionMetadata::default(),
            )
            .await
            .unwrap();
        assert!(
            crate::native_delegation::interrupt_child(&state, session)
                .await
                .unwrap()
        );
        let finished = scenario.answer(&state, session).await;
        assert_eq!(finished.outcome, ModelTurnOutcome::Cancelled);
        let kept = crate::turn_rounds::kept_turn(&state, session).await;
        assert_eq!(kept, None);
        assert!(matches!(
            results(&finished.history)["only"].as_slice(),
            [(_, true)]
        ));
        recover_abandoned_session_runtime_work(&state, session)
            .await
            .unwrap();
        assert!(
            !crate::native_delegation::interrupt_child(&state, session)
                .await
                .unwrap(),
            "nothing is left to interrupt"
        );
        let history = state.sessions.session_history(session).await.unwrap();
        let activated = |event: &&SessionEvent| {
            matches!(event.kind, SessionEventKind::SubmissionActivated { .. })
        };
        assert_eq!(history.iter().filter(activated).count(), 1);
        state.request_shutdown();
        drop(state);
        assert_eq!(scenario.take_runs(), Vec::<String>::new());
    }
}

#[tokio::test]
async fn a_round_that_found_its_runtime_busy_can_be_cancelled_and_goes_on_later() {
    let scenario = Scenario::new(&[Call::Allowed("only")]);
    let live = scenario.run().await;
    scenario.take_runs();
    let stored = until(&live.history, asks);
    let session = stored[0].session_id;
    let root = tempfile::tempdir().unwrap();
    let state = scenario.stopped(root.path(), &stored, ASK).await;
    let handle = crate::session_runtime_handle(&state, session).await;
    let taken = crate::FollowupReservation::of_empty_queue(&handle).expect("nothing is queued");
    recover_abandoned_session_runtime_work(&state, session)
        .await
        .unwrap();
    assert!(crate::turn_rounds::is_kept(&state, session));
    let history = state.sessions.session_history(session).await.unwrap();
    assert!(said(&history, "the session is busy"), "the user is told");
    drop(taken);
    recover_abandoned_session_runtime_work(&state, session)
        .await
        .unwrap();
    assert!(!crate::turn_rounds::is_kept(&state, session));
    let finished = scenario.answer(&state, session).await;
    assert_eq!(finished.outcome, ModelTurnOutcome::Completed);
    assert_eq!(finished.asked, ["only"]);
    assert_eq!(scenario.take_runs(), ["only"]);
    state.request_shutdown();
}

#[tokio::test]
async fn a_call_first_asked_about_after_a_restart_is_not_asked_about_again() {
    let scenario = Scenario::new(&[Call::Allowed("one"), Call::Allowed("two")]);
    let live = scenario.run().await;
    let (mut stored, first) = first_is_approved(&live.history);
    change_round(&mut stored, |round| {
        for call in &mut round.calls {
            if call.tool_call_id != first {
                call.checked = Some("0".repeat(64));
            }
        }
    });
    let recovered = scenario.resume(&stored, ASK).await;
    assert_eq!(recovered.asked.len(), 1);
    assert_ne!(recovered.asked[0], first);
    let answered = stored.len()
        + recovered.history[stored.len()..]
            .iter()
            .position(|event| allows(&event.kind))
            .unwrap();
    scenario.take_runs();
    let finished = scenario.resume(&recovered.history[..=answered], ASK).await;
    assert_eq!(finished.outcome, ModelTurnOutcome::Completed);
    assert!(finished.asked.is_empty(), "{:?}", finished.asked);
    assert_eq!(scenario.take_runs(), ["one", "two"]);
}

/// What a daemon stored that stopped while a turn and a child tied to it waited for permission.
struct Family {
    parent: Vec<SessionEvent>,
    turn: String,
    delegation: bcode_session_models::SessionSpawnRequest,
    child: Vec<SessionEvent>,
}

impl Family {
    async fn new(scenario: &Scenario) -> Self {
        let waits = |history: &[SessionEvent]| history.iter().any(|event| asks(&event.kind));
        let root = tempfile::tempdir().unwrap();
        let state = Box::pin(scenario.daemon(root.path(), ASK)).await;
        let parent = scenario.submit(&state).await;
        let parent = stored_until(&state, parent, waits).await;
        let turn = crate::turn_rounds::kept_turn(&state, parent[0].session_id)
            .await
            .expect("the parent's round is open");
        let child = SessionId::new();
        let delegation = delegated(
            parent[0].session_id,
            child,
            scenario.work(),
            Some(turn.clone()),
        );
        state
            .sessions
            .create_spawning_session(delegation.clone())
            .await
            .unwrap();
        scenario.prompt(&state, child).await;
        let child = stored_until(&state, child, waits).await;
        state.request_shutdown();
        drop(state);
        Self {
            parent,
            turn,
            delegation,
            child,
        }
    }

    /// The daemon that comes next, before it recovers one of the sessions.
    async fn stopped(&self, scenario: &Scenario, root: &Path) -> Arc<ServerState> {
        let sessions = root.join("sessions");
        store(&sessions, &self.parent).await;
        // Its creation also lists it as a child of its parent. The other events follow.
        SessionManager::persistent(&sessions)
            .unwrap()
            .create_spawning_session(self.delegation.clone())
            .await
            .unwrap();
        let created = self
            .child
            .iter()
            .position(|event| matches!(event.kind, SessionEventKind::ChildSessionCreated { .. }))
            .expect("the child was created");
        store(&sessions, &self.child[created + 1..]).await;
        Box::pin(scenario.daemon(root, ASK)).await
    }

    /// The child's turn is over, and nothing goes on with it.
    async fn child_is_cancelled(&self, scenario: &Scenario, state: &Arc<ServerState>) {
        let child = self.child[0].session_id;
        let history = stored_until(state, child, |history| {
            history
                .iter()
                .any(|event| matches!(event.kind, SessionEventKind::ModelTurnFinished { .. }))
        })
        .await;
        assert!(history.iter().any(|event| matches!(
            event.kind,
            SessionEventKind::ModelTurnFinished {
                outcome: ModelTurnOutcome::Cancelled,
                ..
            }
        )));
        // The end of the turn ends its round as well.
        assert_eq!(crate::turn_rounds::kept_turn(state, child).await, None);
        recover_abandoned_session_runtime_work(state, child)
            .await
            .unwrap();
        assert!(
            interaction_operations::list_permissions(state)
                .await
                .iter()
                .all(|permission| permission.session_id != child)
        );
        assert_eq!(scenario.take_runs(), Vec::<String>::new());
    }
}

#[tokio::test]
async fn a_child_that_was_not_recovered_ends_with_its_parents_turn() {
    let scenario = Scenario::new(&[Call::Allowed("only")]);
    let family = Family::new(&scenario).await;
    let root = tempfile::tempdir().unwrap();
    let state = family.stopped(&scenario, root.path()).await;
    let (parent, child) = (family.parent[0].session_id, family.child[0].session_id);
    crate::native_delegation::cancel_turn_dependents(&state, parent, "another-turn").await;
    assert!(
        crate::turn_rounds::kept_turn(&state, child).await.is_some(),
        "it is not tied to another turn"
    );
    crate::native_delegation::cancel_turn_dependents(&state, parent, &family.turn).await;
    family.child_is_cancelled(&scenario, &state).await;
    state.request_shutdown();
}

#[tokio::test]
async fn cancelling_a_waiting_turn_ends_the_children_tied_to_it() {
    let scenario = Scenario::new(&[Call::Allowed("only")]);
    let family = Family::new(&scenario).await;
    let (parent, child) = (family.parent[0].session_id, family.child[0].session_id);
    for recovered in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let state = family.stopped(&scenario, root.path()).await;
        if recovered {
            recover_abandoned_session_runtime_work(&state, child)
                .await
                .unwrap();
        }
        assert!(
            SessionApplicationHandle::new(&state, scenario.client)
                .cancel_session_turn(parent, false, None)
                .await
                .unwrap()
        );
        family.child_is_cancelled(&scenario, &state).await;
        state.request_shutdown();
    }
}

#[tokio::test]
async fn a_cancellation_that_an_earlier_daemon_stored_reaches_the_children() {
    let scenario = Scenario::new(&[Call::Allowed("only")]);
    let family = Family::new(&scenario).await;
    let parent = family.parent[0].session_id;
    let root = tempfile::tempdir().unwrap();
    let state = family.stopped(&scenario, root.path()).await;
    crate::turn_rounds::cancel_kept(&state, parent, &family.turn)
        .await
        .unwrap();
    recover_abandoned_session_runtime_work(&state, parent)
        .await
        .unwrap();
    family.child_is_cancelled(&scenario, &state).await;
    state.request_shutdown();
}

#[tokio::test]
async fn a_resumed_turn_that_has_not_begun_can_be_cancelled() {
    let scenario = Scenario::new(&[Call::Allowed("only")]);
    let live = scenario.run().await;
    scenario.take_runs();
    let stored = until(&live.history, asks);
    let session = stored[0].session_id;
    for interrupt in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let state = scenario.stopped(root.path(), &stored, ASK).await;
        // A runtime that does not get to the turn.
        let (followup_commands, mut followups) = tokio::sync::mpsc::channel(1);
        let (steering_commands, _) = tokio::sync::mpsc::channel(1);
        let (cancel_commands, _) = tokio::sync::mpsc::channel(1);
        state.session_runtimes.lock().await.insert(
            session,
            crate::SessionRuntimeHandle {
                followup_commands,
                steering_commands,
                cancel_commands,
                queued_followups: Arc::new(crate::ActivityCounter::new(0)),
                queued_steering: Arc::new(crate::ActivityCounter::new(0)),
                phase: Arc::new(crate::ActivityMutex::new(
                    crate::SessionRuntimePhase::default(),
                )),
                current_turn: Arc::default(),
            },
        );
        recover_abandoned_session_runtime_work(&state, session)
            .await
            .unwrap();
        // The second request finds the cancellation of the first.
        for _ in 0..2 {
            let cancelled = if interrupt {
                crate::native_delegation::interrupt_child(&state, session)
                    .await
                    .unwrap()
            } else {
                SessionApplicationHandle::new(&state, scenario.client)
                    .cancel_session_turn(session, false, None)
                    .await
                    .unwrap()
            };
            assert!(cancelled);
        }
        let history = state.sessions.session_history(session).await.unwrap();
        let cancellations = history.iter().filter(|event| cancels(&event.kind));
        assert_eq!(cancellations.count(), 1);
        let Some(crate::FollowupCommand::ExecuteTurn {
            cancel_state: Some(turn),
            ..
        }) = followups.recv().await
        else {
            panic!("the turn was handed over");
        };
        assert!(turn.is_cancelled(), "it begins as cancelled");
        state.request_shutdown();
        drop(state);
        // This daemon stops before the turn begins. The next one does not go on with its calls.
        let finished = scenario.resume(&history, ASK).await;
        assert_eq!(finished.outcome, ModelTurnOutcome::Cancelled);
        assert_eq!(
            finished
                .history
                .iter()
                .filter(|event| cancels(&event.kind))
                .count(),
            1
        );
        assert_eq!(scenario.take_runs(), Vec::<String>::new());
    }
}

/// Stop on either side of the durable dispatch boundary, with and without a job
/// reporting its exit while the call is pending. Only the live owner may run it.
#[tokio::test]
async fn a_job_exit_does_not_hide_an_interrupted_shell_call() {
    use crate::session_notifications::{Delivery, SessionNotification, deliver};
    use crate::test_pause::{Point, arm};
    let settings = Settings {
        commands: "allow",
        began_with: false,
    };
    for point in [Point::ToolRequested, Point::DispatchRecorded] {
        // The notification is also a user message. Only the original prompt should
        // make the fake provider ask for another shell call.
        let mut scenario = Scenario::new(&[Call::Allowed("pending")]);
        scenario.prompt_marker = Some("work");
        let root = tempfile::tempdir().unwrap();
        let state = Box::pin(scenario.daemon(root.path(), settings)).await;
        let session = state
            .sessions
            .create_session(None, scenario.work())
            .await
            .unwrap()
            .id;
        let (paused, resume) = arm(point, session);
        scenario.prompt(&state, session).await;
        tokio::time::timeout(Duration::from_secs(15), paused)
            .await
            .unwrap()
            .unwrap();
        for notify in [false, true] {
            if notify {
                let delivery = deliver(
                    &state,
                    session,
                    SessionNotification {
                        producer: "bcode.shell".into(),
                        idempotency_key: "job-exit".into(),
                        text: "Cargo exited with status 101".into(),
                        display_label: "Background command".into(),
                    },
                )
                .await
                .unwrap();
                assert_eq!(delivery, Delivery::Steered);
            }
            recover_abandoned_session_runtime_work(&state, session)
                .await
                .unwrap();
            let history = state.sessions.session_history(session).await.unwrap();
            assert!(results(&history).is_empty());
            assert!(
                activity(&state, session)
                    .await
                    .own
                    .states
                    .contains(&bcode_session_models::SessionActivityState::Running)
            );
            let replacement = tempfile::tempdir().unwrap();
            let next = scenario
                .stopped(replacement.path(), &history, settings)
                .await;
            Box::pin(check_lost_call(
                &next,
                session,
                point == Point::DispatchRecorded,
                notify,
            ))
            .await;
            next.request_shutdown();
            drop(next);
            assert_eq!(scenario.take_runs(), Vec::<String>::new());
        }
        resume.send(()).unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(30), scenario.answer(&state, session))
                .await
                .unwrap()
                .outcome,
            ModelTurnOutcome::Completed
        );
        assert_eq!(scenario.take_runs(), ["pending"]);
        state.request_shutdown();
    }
}

async fn activity(
    state: &ServerState,
    session: SessionId,
) -> bcode_session_models::SessionActivityPage {
    crate::session_operations::activity(
        state,
        session,
        bcode_session_models::SessionActivityQuery {
            scope: bcode_session_models::SessionActivityScope::Own,
            after: None,
            limit: 1,
        },
    )
    .await
    .unwrap()
}

async fn check_lost_call(
    state: &Arc<ServerState>,
    session: SessionId,
    dispatched: bool,
    notify: bool,
) {
    use bcode_session_models::{SessionActivityState, SessionGlanceOutcome};
    let before = activity(state, session).await;
    assert_eq!(before.own.states, [SessionActivityState::Unknown]);
    assert!(
        before
            .issues
            .iter()
            .any(|issue| issue.contains("queue-status"))
    );
    for _ in 0..2 {
        recover_abandoned_session_runtime_work(state, session)
            .await
            .unwrap();
    }
    let history = state.sessions.session_history(session).await.unwrap();
    let calls = results(&history);
    let [(message, true)] = calls["pending"].as_slice() else {
        panic!("expected one error result")
    };
    assert_eq!(message.contains("No dispatch was recorded"), !dispatched);
    assert_eq!(message.contains("may have run"), dispatched);
    assert_eq!(started(&history).contains("pending"), dispatched);
    assert_eq!(
        history
            .iter()
            .filter(|event| matches!(event.kind, SessionEventKind::ModelTurnFinished { .. }))
            .count(),
        1
    );
    assert_eq!(
        crate::session_notifications::already_delivered(state, session, "bcode.shell", "job-exit")
            .await
            .unwrap(),
        notify
    );
    assert_eq!(
        activity(state, session).await.own.states,
        [SessionActivityState::Failed],
        "dispatched={dispatched}, notification={notify}"
    );
    let glance = crate::session_glance::glance(state, session).await.unwrap();
    assert_eq!(glance.activity.states, [SessionActivityState::Failed]);
    assert!(
        matches!(glance.work.outcome, Some(SessionGlanceOutcome::Failed { reason: Some(reason) }) if reason.contains("tool effects"))
    );
}

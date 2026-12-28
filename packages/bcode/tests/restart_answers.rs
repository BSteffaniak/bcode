#![cfg(all(
    unix,
    feature = "app",
    feature = "daemon-client",
    feature = "static-bundled-fake-provider-plugin",
    feature = "static-bundled-default-agents-plugin",
    feature = "static-bundled-question-plugin",
    feature = "static-bundled-shell-plugin"
))]
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! A daemon is killed while a tool waits for the user. The answer given to the next daemon lets the
//! session go on, and no tool runs twice.

#[path = "support/private_directory.rs"]
mod private_directory;

use bcode_client::{BcodeClient, InteractionControllerConsumer};
use bcode_daemon_lifecycle::DaemonTarget;
use bcode_plugin_sdk::interaction_application::{
    DurableInteractionInput, DurableInteractionQuery, InteractionApplication as _,
    InteractionControllerInput,
};
use bcode_session_models::{
    CreateSessionRequest, ModelTurnOutcome, PermissionSummary, SessionApplication, SessionEvent,
    SessionEventKind, SessionId, TurnAdmission, TurnAdmissionMetadata,
};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const CHILD: &str = "BCODE_RESTART_ANSWERS_CHILD";
const PROFILE: &str = "restart-answers";
const PLUGINS: [&str; 4] = [
    "bcode.fake-provider",
    "bcode.default-agents",
    "bcode.question",
    "bcode.shell",
];
/// Each run of the command leaves one line in `runs`.
const RUN: &str = r#"shell.run {"command":"echo ran >> runs"}"#;

/// Run the calling test again in a process whose environment has a home of its own.
fn isolated(test: &str, body: impl Future<Output = ()>) {
    if std::env::var_os(CHILD).is_some() {
        tokio::runtime::Runtime::new().unwrap().block_on(body);
        return;
    }
    let root = private_directory::private_directory();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env_clear()
        .env(CHILD, "1")
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", root.path())
        .env("BCODE_STATE_DIR", root.path().join("state"))
        .env("XDG_CONFIG_HOME", root.path().join("config"))
        .env("XDG_DATA_HOME", root.path().join("data"))
        .current_dir(root.path())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(120);
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().unwrap() {
            if !status.success() {
                let log = std::fs::read_to_string(root.path().join("daemon.log"));
                panic!("{status}; daemon log:\n{}", log.unwrap_or_default());
            }
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.kill().unwrap();
    child.wait().unwrap();
    panic!("the restart scenario did not finish");
}

/// One daemon process. Dropping it kills it without any chance to clean up.
struct Daemon {
    process: Child,
    client: BcodeClient,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Daemon {
    /// Ask the daemon to stop as a user does. Returns whether it exited within `limit`.
    async fn stop(&mut self, limit: Duration) -> bool {
        self.client.server_stop().await.unwrap();
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            if self.process.try_wait().unwrap().is_some() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }
}

fn configuration() -> bcode_config::BcodeConfig {
    let ids = PLUGINS.map(str::to_owned);
    let mut config = bcode_config::BcodeConfig::default();
    config.model.provider_plugin_id = Some("bcode.fake-provider".into());
    config.model.model_id = Some("fake-echo".into());
    config.model.profile = Some(PROFILE.into());
    config.model.profiles.insert(
        PROFILE.into(),
        bcode_config::ModelProfileConfig {
            provider_plugin_id: "bcode.fake-provider".into(),
            model_id: Some("fake-echo".into()),
            ..Default::default()
        },
    );
    config
        .model
        .settings
        .insert("fake_prompt_tool_directives".into(), "true".into());
    config.model.prompt_cache.mode = serde_json::from_value(serde_json::json!("off")).unwrap();
    let ask = || serde_json::from_value(serde_json::json!("ask")).unwrap();
    let permission = &mut config.agent.entry("build".into()).or_default().permission;
    permission.command.insert("*".into(), ask());
    permission.write.insert("runs".into(), ask());
    config.plugins.default = bcode_config::PluginDefaultMode::None;
    config.plugins.enabled = ids.iter().cloned().collect();
    config.plugins.disabled = bcode_config::plugin_selection_with_default_plugin_ids(&config, &ids)
        .enabled
        .difference(&config.plugins.enabled)
        .cloned()
        .collect();
    config
}

/// Start a daemon on the state of the current directory and connect to it.
async fn start_daemon() -> Daemon {
    start_daemon_with(&configuration()).await
}

/// [`start_daemon`] with another configuration than the usual one.
async fn start_daemon_with(config: &bcode_config::BcodeConfig) -> Daemon {
    let directory = std::env::current_dir().unwrap();
    let executable = PathBuf::from(env!("CARGO_BIN_EXE_bcode"));
    let config_file = directory.join("bcode.toml");
    std::fs::write(
        &config_file,
        bcode_config::encode_effective_config(config).unwrap(),
    )
    .unwrap();
    let config_directory = bcode_config::default_config_dir();
    std::fs::create_dir_all(&config_directory).unwrap();
    let location = bcode_config::resolve_state_location_set(
        &config.state,
        &bcode_config::StateLocationSelection {
            root: Some(directory.join("state")),
            profile: None,
        },
    )
    .unwrap()
    .primary()
    .clone();
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(directory.join("daemon.log"))
        .unwrap();
    let mut process = Command::new(&executable)
        .env("BCODE_STATE_DIR", location.root())
        .arg("--config-only")
        .arg(&config_file)
        .args(["--profile", PROFILE])
        .arg("--state-root")
        .arg(location.root())
        .args(["server", "run"])
        .stdin(Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .unwrap();
    let digest = bcode_daemon_lifecycle::executable_sha256(&executable).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let target = loop {
        assert!(
            process.try_wait().unwrap().is_none(),
            "the daemon exited while starting"
        );
        match DaemonTarget::verify(
            executable.clone(),
            digest.clone(),
            location.clone(),
            config_directory.clone(),
        )
        .await
        {
            Ok(target) => break target,
            Err(error) => assert!(Instant::now() < deadline, "no daemon answers: {error}"),
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let (loaded, launch) = bcode_config::recovery::load_config_with_recovery_context(
        &bcode_config::ProcessConfigEnvironment,
        &bcode_config::ConfigLoadOverrides {
            exclusive_config_path: Some(config_file),
            cli_config_toml: Some(bcode_config::model_profile_override_toml(PROFILE)),
            ..Default::default()
        },
    )
    .unwrap();
    let client =
        BcodeClient::for_daemon_with_launch(target, &loaded, launch, directory.clone()).unwrap();
    Daemon { process, client }
}

/// Poll `probe` until it finds something.
async fn eventually<T, F: Future<Output = Option<T>>>(
    what: &str,
    mut probe: impl FnMut() -> F,
) -> T {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(found) = probe().await {
            return found;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn submit(client: &BcodeClient, session: SessionId, text: &str) -> String {
    let admission = SessionApplication::submit_turn(
        client,
        session,
        text.into(),
        TurnAdmissionMetadata::default(),
    )
    .await
    .unwrap();
    let TurnAdmission::Accepted(receipt) = admission else {
        panic!("the message was not accepted: {admission:?}");
    };
    receipt.turn_id.to_string()
}

async fn history(client: &BcodeClient, session: SessionId) -> Vec<SessionEvent> {
    client.session_history(session).await.unwrap()
}

/// Wait until `turn` completes.
async fn completes(client: &BcodeClient, session: SessionId, turn: &str) {
    let (outcome, message) = eventually("the end of a turn", || async {
        history(client, session)
            .await
            .into_iter()
            .find_map(|event| match event.kind {
                SessionEventKind::ModelTurnFinished {
                    turn_id,
                    outcome,
                    message,
                } if turn_id == turn => Some((outcome, message)),
                _ => None,
            })
    })
    .await;
    assert_eq!(outcome, ModelTurnOutcome::Completed, "{message:?}");
}

/// A session with some finished turns: the fake provider numbers its calls from one in every
/// process, so the calls of the first daemon must start later than those of the second.
async fn session(client: &BcodeClient) -> SessionId {
    let session = SessionApplication::create_session(
        client,
        CreateSessionRequest {
            origin: None,
            name: Some("restart answers".into()),
            working_directory: std::env::current_dir().unwrap(),
        },
    )
    .await
    .unwrap()
    .id;
    SessionApplication::set_session_agent(client, session, "build".into())
        .await
        .unwrap();
    SessionApplication::set_session_model(
        client,
        session,
        Some("bcode.fake-provider".into()),
        "fake-echo".into(),
        None,
    )
    .await
    .unwrap();
    for _ in 0..4 {
        let turn = submit(client, session, "hello").await;
        completes(client, session, &turn).await;
    }
    session
}

async fn permission(client: &BcodeClient, tool: &str) -> PermissionSummary {
    eventually("a permission request", || async {
        client
            .list_permissions()
            .await
            .unwrap()
            .into_iter()
            .find(|permission| permission.tool_name == tool)
    })
    .await
}

/// The results the history has for the calls of `turn`, in request order.
async fn results(client: &BcodeClient, session: SessionId, turn: &str) -> Vec<Vec<String>> {
    let events = history(client, session).await;
    events
        .iter()
        .filter_map(|event| match &event.kind {
            SessionEventKind::PositionedToolCallRequested {
                turn_id,
                tool_call_id,
                ..
            } if turn_id == turn => Some(tool_call_id),
            _ => None,
        })
        .map(|call| {
            events
                .iter()
                .filter_map(|event| match &event.kind {
                    SessionEventKind::ToolInvocationResultRecorded { record }
                        if record.invocation_id == *call =>
                    {
                        Some(record.model_output.clone())
                    }
                    _ => None,
                })
                .collect()
        })
        .collect()
}

fn runs() -> usize {
    std::fs::read_to_string(Path::new("runs")).map_or(0, |runs| runs.lines().count())
}

/// Open the session as a client does, which recovers it.
async fn open(client: &BcodeClient, session: SessionId) {
    let mut connection = client.connect("restart-answers").await.unwrap();
    let _ = connection.attach_session_recent(session, 32).await.unwrap();
}

#[test]
fn an_approval_after_a_restart_runs_the_call_once() {
    isolated("an_approval_after_a_restart_runs_the_call_once", async {
        let first = start_daemon().await;
        let session = session(&first.client).await;
        let turn = submit(&first.client, session, &format!("tool-call {RUN}")).await;
        let asked = permission(&first.client, "shell.run").await;
        drop(first);

        // A daemon that is killed while the request waits again changes nothing.
        let second = start_daemon().await;
        open(&second.client, session).await;
        let restored = permission(&second.client, "shell.run").await;
        assert_eq!(restored.permission_id, asked.permission_id);
        drop(second);

        let third = start_daemon().await;
        let client = &third.client;
        open(client, session).await;
        let restored = permission(client, "shell.run").await;
        assert_eq!(restored.permission_id, asked.permission_id);
        assert_eq!(restored.arguments_json, asked.arguments_json);
        assert_eq!(runs(), 0);
        let queued = submit(client, session, "after").await;
        for (approved, counts) in [(true, true), (false, false)] {
            let answered = client
                .resolve_permission(asked.permission_id.clone(), approved)
                .await
                .unwrap();
            assert_eq!(answered, counts);
        }
        for turn in [&turn, &queued] {
            completes(client, session, turn).await;
        }
        assert_eq!(runs(), 1);
        let results = results(client, session, &turn).await;
        assert_eq!(results.len(), 1, "{results:?}");
        assert_eq!(results[0].len(), 1, "{results:?}");
        assert!(!results[0][0].contains("not executed"), "{results:?}");
    });
}

/// The model called the tool through `tool.call`, but the request for permission and the history
/// name the tool itself. The next daemon goes on with it, and one that sends all definitions opens
/// the session.
#[test]
fn a_call_made_on_demand_names_its_tool_and_goes_on_after_a_restart() {
    isolated(
        "a_call_made_on_demand_names_its_tool_and_goes_on_after_a_restart",
        async {
            let mut on_demand = configuration();
            on_demand.tools.loading = bcode_config::ToolLoadingConfig {
                mode: bcode_config::ToolLoadingMode::OnDemand,
                always: std::collections::BTreeSet::new(),
            };
            let first = start_daemon_with(&on_demand).await;
            let session = session(&first.client).await;
            let (name, arguments) = RUN.split_once(' ').unwrap();
            let envelope = format!(r#"{{"name":"{name}","arguments":{arguments}}}"#);
            let prompt = format!("tool-call tool.call {envelope}");
            let turn = submit(&first.client, session, &prompt).await;
            let asked = permission(&first.client, "shell.run").await;
            let command = |arguments: &str| {
                let arguments: serde_json::Value = serde_json::from_str(arguments).unwrap();
                assert!(arguments.get("arguments").is_none(), "{arguments}");
                arguments["command"].clone()
            };
            assert_eq!(command(&asked.arguments_json), "echo ran >> runs");
            let events = history(&first.client, session).await;
            let recorded = events.iter().find_map(|event| match &event.kind {
                SessionEventKind::PositionedToolCallRequested {
                    tool_name,
                    arguments_json,
                    ..
                } => Some((tool_name.as_str(), command(arguments_json))),
                _ => None,
            });
            assert_eq!(recorded, Some(("shell.run", "echo ran >> runs".into())));
            assert_eq!(runs(), 0);
            drop(first);

            let second = start_daemon_with(&on_demand).await;
            let client = &second.client;
            open(client, session).await;
            let restored = permission(client, "shell.run").await;
            assert_eq!(restored.permission_id, asked.permission_id);
            assert!(
                client
                    .resolve_permission(asked.permission_id, true)
                    .await
                    .unwrap()
            );
            completes(client, session, &turn).await;
            assert_eq!(runs(), 1);
            assert_eq!(results(client, session, &turn).await.len(), 1);
            drop(second);

            let eager = start_daemon().await;
            open(&eager.client, session).await;
            let later = submit(&eager.client, session, "hello").await;
            completes(&eager.client, session, &later).await;
            assert_eq!(runs(), 1);
        },
    );
}

#[test]
fn a_denial_after_a_clean_stop_lets_the_session_go_on() {
    isolated(
        "a_denial_after_a_clean_stop_lets_the_session_go_on",
        async {
            let mut first = start_daemon().await;
            let session = session(&first.client).await;
            let turn = submit(
                &first.client,
                session,
                &format!("tool-call-expect-error permission denied :: {RUN}"),
            )
            .await;
            let asked = permission(&first.client, "shell.run").await;
            assert!(
                first.stop(Duration::from_secs(30)).await,
                "the daemon does not stop"
            );
            drop(first);

            let second = start_daemon().await;
            let client = &second.client;
            open(client, session).await;
            let restored = permission(client, "shell.run").await;
            assert_eq!(restored.permission_id, asked.permission_id);
            assert!(
                client
                    .resolve_permission(asked.permission_id, false)
                    .await
                    .unwrap()
            );
            let later = submit(client, session, "after").await;
            for turn in [&turn, &later] {
                completes(client, session, turn).await;
            }
            assert_eq!(runs(), 0);
            let results = results(client, session, &turn).await;
            assert_eq!(results.len(), 1, "{results:?}");
            assert_eq!(results[0].len(), 1, "{results:?}");
            assert!(results[0][0].contains("permission denied"), "{results:?}");
        },
    );
}

/// How a client answers the question after the restart.
#[derive(Clone, Copy)]
enum Answer {
    /// With the choices of its semantic controller.
    Controller,
    /// Through its saved state, as the terminal does.
    Durable,
}

/// Choose the second option through the semantic controller.
async fn choose_two_with_controller(controller: &InteractionControllerConsumer, exchange: &str) {
    let opened = controller.open(1, exchange).await.unwrap();
    let input = |revision, input| InteractionControllerInput {
        version: 1,
        exchange_id: exchange.into(),
        expected_revision: revision,
        input: serde_json::from_value(input).unwrap(),
    };
    let selected = controller
        .input(input(
            opened.revision,
            serde_json::json!({"type":"activate","control_id":"question-0.option-1"}),
        ))
        .await
        .unwrap();
    controller
        .input(input(
            selected.revision,
            serde_json::json!({"type":"submit"}),
        ))
        .await
        .unwrap();
}

/// Choose the second option through the saved state, and submit it twice.
async fn choose_two_durably(controller: &InteractionControllerConsumer, session: SessionId) {
    let page = controller
        .durable_controllers(
            session.to_string(),
            DurableInteractionQuery {
                limit: 8,
                after_event_sequence: None,
                expected_generation: None,
            },
        )
        .await
        .unwrap();
    let [waiting] = &page.views[..] else {
        panic!("one question waits: {page:?}");
    };
    let opened = controller
        .open_durable(waiting.version, waiting.binding.clone())
        .await
        .unwrap();
    let input = |id: &str, revision, input| DurableInteractionInput {
        version: opened.version,
        binding: opened.binding.clone(),
        operation: bcode_plugin_models::interaction_controller::DurableInteractionOperation {
            operation_id: id.into(),
            expected_revision: revision,
        },
        input: serde_json::from_value(input).unwrap(),
    };
    let selected = controller
        .durable_input(input(
            "select",
            opened.revision,
            serde_json::json!({"type":"activate","control_id":"question-0.option-1"}),
        ))
        .await
        .unwrap();
    let submit = input(
        "submit",
        selected.view.revision,
        serde_json::json!({"type":"submit"}),
    );
    let receipt = controller.durable_input(submit.clone()).await.unwrap();
    assert_eq!(controller.durable_input(submit).await.unwrap(), receipt);
}

async fn answer_after_restart(answer: Answer, stop_first: bool) {
    let mut first = start_daemon().await;
    let session = session(&first.client).await;
    let question = r#"question {"wait":true,"questions":[{"header":"Pick","question":"Pick one","required":true,"custom":false,"control":"radio","selection_mode":"single","options":[{"label":"One","value":"one","description":"First"},{"label":"Two","value":"two","description":"Second"}]}]}"#;
    let turn = submit(
        &first.client,
        session,
        &format!("tool-call {question}\ntool-call {RUN}"),
    )
    .await;
    let controller = first
        .client
        .interaction_controller_consumer()
        .await
        .unwrap();
    let asked = eventually("the question", || async {
        for permission in controller.pending_permissions(session).await.unwrap() {
            assert_eq!(permission.tool_name, "question");
            controller
                .resolve_permission(session, &permission.permission_id, true, false)
                .await
                .unwrap();
        }
        controller
            .pending_exchanges(session)
            .await
            .unwrap()
            .into_iter()
            .next()
    })
    .await;
    // The wait is durable before it is listed.
    drop(controller);
    if stop_first {
        // The plugin still waits for the answer, which may keep the daemon from exiting.
        first.stop(Duration::from_secs(3)).await;
    }
    drop(first);

    let second = start_daemon().await;
    let client = &second.client;
    open(client, session).await;
    let controller = client.interaction_controller_consumer().await.unwrap();
    let restored = eventually("the restored question", || async {
        controller
            .pending_exchanges(session)
            .await
            .unwrap()
            .into_iter()
            .next()
    })
    .await;
    assert_eq!(restored.request, asked.request);
    let exchange = restored.request.exchange_id.clone();
    // The host accepts a message for a turn that waits for an answer only once it has it.
    let queued = tokio::spawn({
        let client = client.clone();
        async move { submit(&client, session, "after").await }
    });
    match answer {
        Answer::Controller => choose_two_with_controller(&controller, &exchange).await,
        Answer::Durable => choose_two_durably(&controller, session).await,
    }
    let next = permission(client, "shell.run").await;
    assert!(
        client
            .resolve_permission(next.permission_id, true)
            .await
            .unwrap()
    );
    let later = queued.await.unwrap();
    for turn in [&turn, &later] {
        completes(client, session, turn).await;
    }
    assert_eq!(runs(), 1);
    let results = results(client, session, &turn).await;
    assert_eq!(results.len(), 2, "{results:?}");
    assert_eq!(results[0].len(), 1, "{results:?}");
    assert!(results[0][0].to_lowercase().contains("two"), "{results:?}");
}

#[test]
fn a_question_answered_after_a_restart_continues_its_turn() {
    isolated(
        "a_question_answered_after_a_restart_continues_its_turn",
        answer_after_restart(Answer::Controller, false),
    );
}

#[test]
fn a_durable_answer_after_a_restart_continues_its_turn() {
    isolated(
        "a_durable_answer_after_a_restart_continues_its_turn",
        answer_after_restart(Answer::Durable, false),
    );
}

#[test]
fn a_question_outlives_a_requested_stop() {
    isolated(
        "a_question_outlives_a_requested_stop",
        answer_after_restart(Answer::Durable, true),
    );
}

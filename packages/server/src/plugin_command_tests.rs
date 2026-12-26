//! Bundled slash commands from a typed line to the plugin's operation.

use crate::{CommandApplicationHandle, ServerState};
use bcode_command::application::{
    CommandApplication as _, CommandApplicationFailure, CommandInvocationOutcome,
    CommandInvocationRequest,
};
use bcode_command::arguments::RAW_ARGUMENTS;
use bcode_command::{CommandAction, CommandSurface, InvokeCommandRequest, InvokeCommandResponse};
use bcode_session_models::{ClientId, SessionId};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const ADMISSION_REQUIRED: &str =
    "recap model-host admission required; no media or store writes performed";

fn state(store: &Path) -> Arc<ServerState> {
    let plugins = [
        crate::tests::shared_test_plugin(
            include_str!("../../../plugins/recap-plugin/bcode-plugin.toml"),
            bcode_recap_plugin::plugin_definition,
        ),
        crate::tests::shared_test_plugin(
            include_str!("../../../plugins/loop-plugin/bcode-plugin.toml"),
            bcode_loop_plugin::plugin_definition,
        ),
        crate::tests::shared_test_plugin(
            include_str!("../../../plugins/session-milestones-plugin/bcode-plugin.toml"),
            bcode_session_milestones_plugin::plugin_definition,
        ),
        crate::tests::shared_test_plugin(
            include_str!("../../../plugins/session-derivation-plugin/bcode-plugin.toml"),
            bcode_session_derivation_plugin::plugin_definition,
        ),
        crate::tests::shared_test_plugin(
            include_str!("../../../plugins/default-agents-plugin/bcode-plugin.toml"),
            bcode_default_agents_plugin::plugin_definition,
        ),
    ];
    Arc::new(crate::tests::test_server_state_with_plugins(
        bcode_session::SessionManager::persistent(store.join("sessions")).unwrap(),
        crate::tests::load_test_plugins(&bcode_plugin::PluginSelection::all_enabled(), &plugins)
            .unwrap(),
    ))
}

async fn client_in(state: &Arc<ServerState>, directory: &Path) -> ClientId {
    let client = ClientId::new();
    state
        .set_client_runtime_context(
            client,
            Some(bcode_ipc::ClientRuntimeContext {
                working_directory: Some(directory.to_path_buf()),
                ..Default::default()
            }),
        )
        .await;
    client
}

/// Run `line` as a user types it: resolve its command, and invoke it in `directory`.
async fn run(
    state: &Arc<ServerState>,
    client: ClientId,
    session: Option<SessionId>,
    directory: &Path,
    line: &str,
) -> Result<InvokeCommandResponse, CommandApplicationFailure> {
    let name = line
        .split_whitespace()
        .next()
        .unwrap()
        .trim_start_matches('/');
    let command = state
        .plugins
        .registered_command_contributions(&CommandSurface::Slash)
        .into_iter()
        .find(|command| command.matches_slash_name(name))
        .unwrap_or_else(|| panic!("no command {line}"));
    let args = command
        .typed_arguments(line)
        .map(|text| (RAW_ARGUMENTS.to_owned(), text))
        .into_iter()
        .collect::<BTreeMap<_, _>>();
    let CommandAction::Plugin {
        plugin_id,
        command_id,
    } = command.action
    else {
        panic!("{line} is not a plugin command");
    };
    let outcome = CommandApplicationHandle::new(state, client)
        .invoke_command(CommandInvocationRequest {
            plugin_id,
            invocation_id: uuid::Uuid::new_v4().to_string(),
            agent_id: None,
            launch_root: Some(directory.to_path_buf()),
            deadline_ms: 30_000,
            command: InvokeCommandRequest {
                command_id,
                args,
                context: Some(bcode_command::CommandInvocationContext::new(
                    session, directory,
                )),
            },
        })
        .await
        .outcome;
    match outcome {
        CommandInvocationOutcome::Completed(response) => Ok(response),
        CommandInvocationOutcome::Failed(failure) => Err(failure),
        CommandInvocationOutcome::Unknown(failure) => panic!("{line}: unknown {failure:?}"),
    }
}

/// A new workspace `name` under `root`, with a stored recap `lesson` titled `name`.
fn recap_workspace(root: &Path, name: &str) -> PathBuf {
    let workspace = root.join(name);
    std::fs::create_dir_all(workspace.join(".recap/lesson.assets")).unwrap();
    let document = serde_json::json!({
        "schema_version": 2,
        "id": "lesson",
        "revision": 1,
        "title": name,
        "source": {
            "id": "video", "title": "Original", "url": null, "duration_ms": 1000
        },
        "intent": { "focus": null, "depth": "standard" },
        "transcript": [],
        "evidence": [],
        "assets": [],
        "sections": [{
            "id": "intro",
            "title": "Introduction",
            "blocks": [{
                "id": "opening",
                "evidence_ids": [],
                "content": { "type": "text", "text": "Hello" }
            }]
        }]
    });
    std::fs::write(
        workspace.join(".recap/lesson.json"),
        serde_json::to_vec(&document).unwrap(),
    )
    .unwrap();
    workspace
}

#[tokio::test]
async fn typed_recap_commands_reach_their_operations() {
    let temp = crate::tests::test_socket_dir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let workspace = recap_workspace(&root, "workspace");
    std::fs::write(workspace.join("my talk.mp4"), "video").unwrap();
    let state = state(&root);
    let client = client_in(&state, &workspace).await;

    // Creating, refining and resuming stop at the model admission, which follows the checks of
    // every argument; an argument the operation rejects shows that it arrived.
    let long = "x".repeat(8193);
    for (line, message) in [
        (r#"/recap-create new "my talk.mp4""#, ADMISSION_REQUIRED),
        (
            r#"/recap-create new source='my talk.mp4' "the second half" talk.vtt"#,
            ADMISSION_REQUIRED,
        ),
        ("/recap-create new other.mp4", "source unavailable"),
        (
            "/recap-create ../new 'my talk.mp4'",
            "invalid recap identity",
        ),
        (
            &format!("/recap-create new 'my talk.mp4' focus={long}"),
            "focus exceeds budget",
        ),
        (
            r#"/recap-refine lesson "make it shorter""#,
            ADMISSION_REQUIRED,
        ),
        (r#"/recap-refine lesson """#, "refinement focus is required"),
        ("/recap-resume lesson-r2 true", ADMISSION_REQUIRED),
        (
            "/recap-resume lesson retry_uncertain=maybe",
            "invalid uncertain-call approval",
        ),
    ] {
        let response = run(&state, client, None, &workspace, line).await.unwrap();
        assert!(!response.success, "{line}: {response:?}");
        assert_eq!(response.message.as_deref(), Some(message), "{line}");
    }

    let inspected = run(&state, client, None, &workspace, "/recap-inspect lesson")
        .await
        .unwrap();
    assert!(inspected.success, "{inspected:?}");
    let document: serde_json::Value = serde_json::from_str(&inspected.message.unwrap()).unwrap();
    assert_eq!(document["id"], "lesson");

    let exported = run(&state, client, None, &workspace, "/recap-export id=lesson")
        .await
        .unwrap();
    assert!(exported.success, "{exported:?}");
    assert!(workspace.join(".recap/lesson.html").is_file());
    drop(state);
}

#[tokio::test]
async fn mismatched_recap_arguments_answer_with_the_usage_and_run_nothing() {
    let temp = crate::tests::test_socket_dir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let workspace = recap_workspace(&root, "workspace");
    let state = state(&root);
    let client = client_in(&state, &workspace).await;
    for (line, message) in [
        (
            "/recap-create new",
            "missing argument `source`; usage: /recap-create <id> <source> [focus] [transcript]",
        ),
        (
            "/recap-refine lesson make true it",
            "unexpected value `it`; put quotes around a value with spaces; usage: /recap-refine <id> <focus> [restart]",
        ),
        (
            "/recap-export",
            "missing argument `id`; usage: /recap-export <id>",
        ),
        (
            "/recap-export lesson format=pdf",
            "unknown argument `format`; usage: /recap-export <id>",
        ),
        (
            "/recap-inspect 'lesson",
            "a quoted value must end with its closing quote; usage: /recap-inspect <id>",
        ),
        (
            "/recap-resume id=a id=b",
            "argument `id` is given more than once; usage: /recap-resume <id> [retry_uncertain]",
        ),
    ] {
        let failure = run(&state, client, None, &workspace, line)
            .await
            .unwrap_err();
        assert_eq!(failure.code, "invalid_command_arguments", "{line}");
        assert_eq!(failure.message, message, "{line}");
    }
    assert!(!workspace.join(".recap/lesson.html").exists());
    drop(state);
}

#[tokio::test]
async fn a_command_runs_in_the_given_workspace_or_not_at_all() {
    let temp = crate::tests::test_socket_dir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let first = recap_workspace(&root, "first");
    let second = recap_workspace(&root, "second");
    let state = state(&root);
    let first_client = client_in(&state, &first).await;
    let export = "/recap-export lesson";

    let missing = root.join("missing");
    let file = first.join(".recap/lesson.json");
    for (directory, code) in [
        (second.as_path(), "command_requested_directory_not_allowed"),
        (missing.as_path(), "command_requested_directory_missing"),
        (file.as_path(), "command_requested_directory_unavailable"),
        (
            Path::new("second"),
            "command_requested_directory_unavailable",
        ),
    ] {
        let failure = run(&state, first_client, None, directory, export)
            .await
            .unwrap_err();
        assert_eq!(failure.code, code, "{failure:?}");
        assert!(
            failure.message.contains(&directory.display().to_string()),
            "{failure:?}"
        );
    }
    let html = |workspace: &Path| workspace.join(".recap/lesson.html").exists();
    assert!(!html(&first) && !html(&second));

    let second_client = client_in(&state, &second).await;
    let response = run(&state, second_client, None, &second, export)
        .await
        .unwrap();
    assert!(response.success, "{response:?}");
    assert!(!html(&first) && html(&second));
    drop(state);
}

#[tokio::test]
async fn commands_that_take_the_raw_text_still_get_it() {
    let temp = crate::tests::test_socket_dir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let state = state(&root);
    let client = client_in(&state, &root).await;
    let session = state
        .sessions
        .create_session(None, root.clone())
        .await
        .unwrap()
        .id;
    state
        .sessions
        .attach_session_recent(session, client, 8)
        .await
        .unwrap();
    state.attach_client_session(client, session).await;
    let run = |line| run(&state, client, Some(session), &root, line);

    // Each refusal below is the plugin's own answer to its text.
    for line in [
        "/loop it's a \"prompt  --unknown a=b",
        "/goal it's an \"objective --unknown a=b",
    ] {
        let response = run(line).await.unwrap();
        assert!(!response.success);
        let answer = format!("{response:?}");
        assert!(
            answer.contains("unknown or empty option --unknown"),
            "{answer}"
        );
    }
    let failure = run("/milestones list now").await.unwrap_err();
    assert_eq!(failure.code, "invalid_arguments");
    assert_eq!(failure.message, "usage: /milestones [list|generate]");
    let listed = run("/milestones  list ").await.unwrap();
    assert!(listed.success, "{listed:?}");

    let cloned = run("/clone  name=typed a=b clone").await.unwrap();
    assert_eq!(cloned.message.as_deref(), Some("Created typed a=b clone"));
    drop(state);
}

/// A server that admits the recap plugin to a model of the fake provider. The provider runs only
/// if `provider` is set; without it, every model call fails.
fn recap_server(
    store: &Path,
    provider: bool,
    configure: impl FnOnce(&mut bcode_config::BcodeConfig),
) -> Arc<ServerState> {
    let mut plugins = vec![
        crate::tests::shared_test_plugin(
            include_str!("../../../plugins/recap-plugin/bcode-plugin.toml"),
            bcode_recap_plugin::plugin_definition,
        ),
        crate::tests::shared_test_plugin(
            include_str!("../../../plugins/default-agents-plugin/bcode-plugin.toml"),
            bcode_default_agents_plugin::plugin_definition,
        ),
    ];
    if provider {
        plugins.push(crate::tests::shared_test_plugin(
            include_str!("../../../plugins/fake-provider-plugin/bcode-plugin.toml"),
            bcode_fake_provider_plugin::plugin_definition,
        ));
    }
    let text = |text: &str| serde_json::json!({"type": "text", "text": text});
    let image = serde_json::json!({"type": "image", "asset_id": "frame", "caption": "The queue"});
    let answer = serde_json::json!({
        "title": "Refined",
        "sections": [{"id": "intro", "title": "Introduction", "blocks": [
            {"id": "opening", "evidence_ids": ["speech"], "content": text("A queue.")},
            {"id": "picture", "evidence_ids": ["sight"], "content": image},
        ]}],
        "image_choices": [{"asset_id": "frame", "reason": "Shows it"}],
    });
    let script = serde_json::json!({"steps": [
        {"event": bcode_model::ProviderTurnEvent::TextDelta { text: answer.to_string() }},
        {"event": bcode_model::ProviderTurnEvent::TurnFinished {
            stop_reason: bcode_model::StopReason::EndTurn,
        }},
    ]});
    let mut config = bcode_config::BcodeConfig::default();
    config.model.profiles.insert(
        "recap".into(),
        bcode_config::ModelProfileConfig {
            provider_plugin_id: "bcode.fake-provider".into(),
            model_id: Some("fake-vision-panels".into()),
            settings: BTreeMap::from([("fake_event_script".into(), script.to_string())]),
            ..Default::default()
        },
    );
    config.plugins.config.insert(
        "bcode.recap".into(),
        toml::from_str(
            "[model_host]\nallowed_plugin_id = 'bcode.recap'\nmodel_profile = 'recap'\nsupported_account_use = true\nmax_turns = 8\n",
        )
        .unwrap(),
    );
    configure(&mut config);
    let mut state = crate::tests::test_server_state_with_plugins(
        bcode_session::SessionManager::persistent(store.join("sessions")).unwrap(),
        crate::tests::load_test_plugins(&bcode_plugin::PluginSelection::all_enabled(), &plugins)
            .unwrap(),
    );
    state.model_host =
        Arc::new(crate::model_host_operations::ModelHostOperations::from_config(&config));
    let state = Arc::new(state);
    state.model_host.bind_server(&state);
    state
}

/// Give the recap of [`recap_workspace`] the speech and the frame that a refinement needs.
fn ground_recap(workspace: &Path) {
    let path = workspace.join(".recap/lesson.json");
    let mut document: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let range = serde_json::json!({"start_ms": 0, "end_ms": 1000});
    document["transcript"] =
        serde_json::json!([{"id": "words", "range": range, "text": "A queue."}]);
    document["evidence"] = serde_json::json!([
        {"id": "speech", "range": range, "transcript_segment_ids": ["words"]},
        {"id": "sight", "range": range, "transcript_segment_ids": []},
    ]);
    document["assets"] = serde_json::json!([
        {"id": "frame", "path": "frame.jpg", "mime_type": "image/jpeg", "range": range},
    ]);
    std::fs::write(path, serde_json::to_vec(&document).unwrap()).unwrap();
    std::fs::write(
        workspace.join(".recap/lesson.assets/frame.jpg"),
        [0xff, 0xd8, 0xff, 1, 2, 3],
    )
    .unwrap();
}

#[tokio::test]
async fn a_stopped_refinement_resumes_after_a_restart_with_unrelated_changes() {
    let temp = crate::tests::test_socket_dir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let workspace = recap_workspace(&root, "workspace");
    ground_recap(&workspace);
    let command = |state: Arc<ServerState>, line: &'static str| {
        let workspace = workspace.clone();
        async move {
            let client = client_in(&state, &workspace).await;
            let response = run(&state, client, None, &workspace, line).await.unwrap();
            state.model_host.shutdown().await;
            response
        }
    };

    // Another writer holds the recap, so that the refinement stops after its model call.
    let lock = workspace.join(".recap/lesson.lock");
    std::fs::write(&lock, "").unwrap();
    let stopped = command(
        recap_server(&root, true, |_| {}),
        "/recap-refine lesson queues",
    )
    .await;
    let message = stopped.message.unwrap();
    assert!(message.starts_with("recap_storage_contract"), "{message}");
    assert!(message.contains("resume with id lesson-r2"), "{message}");
    std::fs::remove_file(&lock).unwrap();

    // Another model is refused by name.
    let refused = command(
        recap_server(&root, false, |config| {
            config.model.profiles.get_mut("recap").unwrap().model_id = Some("fake-echo".into());
        }),
        "/recap-resume lesson-r2",
    )
    .await;
    assert!(!refused.success);
    let message = refused.message.unwrap();
    assert!(message.contains("its model changed"), "{message}");

    // Another theme is not, and without a provider only the finished call can answer.
    let resumed = command(
        recap_server(&root, false, |config| {
            config.tui.theme.name = "another".into();
        }),
        "/recap-resume lesson-r2",
    )
    .await;
    assert!(resumed.success, "{resumed:?}");
    let document: serde_json::Value = serde_json::from_str(&resumed.message.unwrap()).unwrap();
    assert_eq!(
        (&document["revision"], &document["title"]),
        (&2.into(), &"Refined".into())
    );
}

//! Whole turns in the mode `on-demand`: a real IPC client, the bundled default agents, and a fake
//! provider that calls tools through the envelope. The requests are those the provider got.

// Each test's fixture owns the daemon state and socket for the whole test on purpose.
#![allow(clippy::significant_drop_tightening)]

use std::sync::Arc;
use std::time::Duration;

use bcode_model::{ContentBlock, ModelMessage, ModelTurnRequest, ToolCall};
use bcode_session_models::{
    SessionEventKind, SessionId, SessionTracePayload, TurnAdmissionMetadata, TurnExecutionOptions,
    TurnToolPolicy,
};
use bcode_tool::client_tool::ClientToolPolicy;
use serde_json::{Value, json};

use crate::client_tools_tests::{
    Fixture, answer_next, app_session, client, finish, fixture_at, fixture_with_options,
    pending_permission_ids, provider, tool_results,
};
use crate::on_demand_tools::{CALL_TOOL, FIND_TOOL};
use crate::tool_host_retry::{PreparationFailure, ToolBatchOutcome};
use crate::{ServerState, SubmittedModelTurn};

const EAGER: &str = "[observability]\npersist_model_requests = true\n";
const ON_DEMAND: &str = "[observability]\npersist_model_requests = true\n\
     [tools.loading]\nmode = \"on-demand\"\n";

/// Arguments of `filesystem.multi_edit` that change `kept.txt`.
fn edit() -> Value {
    json!({"files": [{
        "path": "kept.txt",
        "edits": [{"old_text": "before", "new_text": "after"}]
    }]})
}

fn on_demand() -> Fixture {
    fixture_with_options(true, ON_DEMAND, true)
}

async fn session(fixture: &Fixture) -> SessionId {
    fixture
        .client
        .create_session_in_working_directory(None, fixture.workspace.path().to_path_buf())
        .await
        .expect("session")
        .id
}

fn execution(agent: &str) -> TurnExecutionOptions {
    TurnExecutionOptions {
        provider_plugin_id: Some("bcode.fake-provider".into()),
        model_id: Some("fake-echo".into()),
        agent_profile: Some(agent.to_owned()),
        ..Default::default()
    }
}

async fn start(
    state: &Arc<ServerState>,
    session_id: SessionId,
    prompt: &str,
    execution: TurnExecutionOptions,
) -> tokio::sync::oneshot::Receiver<crate::ModelTurnCompletion> {
    let submitted = crate::submit_session_model_turn_with_admission(
        state,
        session_id,
        prompt.to_owned(),
        None,
        TurnAdmissionMetadata {
            execution,
            ..Default::default()
        },
        None,
    )
    .await
    .expect("admit turn");
    let SubmittedModelTurn::Started { completion, .. } = submitted else {
        panic!("expected a newly started turn");
    };
    completion
}

/// Run a turn of the agent `build` to its end.
async fn turn(fixture: &Fixture, session_id: SessionId, prompt: &str) {
    finish(start(&fixture.state, session_id, prompt, execution("build")).await).await;
}

/// A scripted call through the envelope.
fn envelope(name: &str, arguments: &Value) -> String {
    let arguments = json!({"name": name, "arguments": arguments});
    format!("tool-call {CALL_TOOL} {arguments}")
}

/// Turns that make no calls. The fake provider numbers its calls from one in every daemon, and
/// those of a session must differ.
async fn turns_without_calls(fixture: &Fixture, session_id: SessionId, count: usize) {
    for _ in 0..count {
        turn(fixture, session_id, "hello").await;
    }
}

/// Every request the provider got in this session, in order.
async fn requests(fixture: &Fixture, session_id: SessionId) -> Vec<ModelTurnRequest> {
    let events = fixture.state.sessions.session_history(session_id).await;
    let events = events.expect("history");
    events
        .into_iter()
        .filter_map(|event| match event.kind {
            SessionEventKind::TraceEvent { trace } => match trace.payload {
                SessionTracePayload::ModelRequestBuilt { request, .. } => {
                    let path = request.expect("the request is kept").path;
                    let path = fixture.workspace.path().join("traces").join(path);
                    let bytes = std::fs::read(path).expect("request blob");
                    Some(serde_json::from_slice(&bytes).expect("request"))
                }
                _ => None,
            },
            _ => None,
        })
        .collect()
}

fn calls(messages: &[ModelMessage]) -> Vec<ToolCall> {
    messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::ToolCall { call } => Some(call.clone()),
            _ => None,
        })
        .collect()
}

fn names(request: &ModelTurnRequest) -> Vec<&str> {
    request
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect()
}

/// Names and arguments of the calls in the history, which all views and exports read.
async fn recorded_calls(state: &ServerState, session_id: SessionId) -> Vec<(String, Value)> {
    let events = state.sessions.session_history(session_id).await;
    let events = events.expect("history");
    events
        .into_iter()
        .filter_map(|event| match event.kind {
            SessionEventKind::ToolCallRequested {
                tool_name,
                arguments_json,
                ..
            }
            | SessionEventKind::PositionedToolCallRequested {
                tool_name,
                arguments_json,
                ..
            } => Some((
                tool_name,
                serde_json::from_str(&arguments_json).expect("arguments"),
            )),
            _ => None,
        })
        .collect()
}

/// Each request starts with the whole one before it, up to the messages of that round.
fn assert_starts_stay_the_same(requests: &[ModelTurnRequest]) {
    for pair in requests.windows(2) {
        assert_eq!(pair[0].system_prompt, pair[1].system_prompt);
        assert_eq!(
            serde_json::to_string(&pair[0].tools).expect("tools"),
            serde_json::to_string(&pair[1].tools).expect("tools")
        );
        let earlier = calls(&pair[0].messages);
        assert_eq!(earlier, calls(&pair[1].messages)[..earlier.len()]);
    }
}

#[tokio::test]
async fn the_default_sends_the_catalog_as_it_is() {
    // The settings of the other mode change nothing either.
    let other = format!("{EAGER}[tools.loading]\nmode = \"eager\"\nalways = []\n");
    for config in [EAGER, &other] {
        let fixture = fixture_with_options(true, config, true);
        let session_id = session(&fixture).await;
        turn(
            &fixture,
            session_id,
            r#"tool-call filesystem.exists {"path":"a"}"#,
        )
        .await;

        let requests = requests(&fixture, session_id).await;
        assert_eq!(requests.len(), 2);
        let catalog = fixture
            .state
            .tool_catalog
            .get(&fixture.state.plugins, false, Duration::from_secs(5))
            .await;
        let expected = catalog
            .discovery()
            .into_iter()
            .map(|(tool, _)| bcode_model::ToolDefinition {
                name: tool.name,
                description: tool.description,
                input_schema: tool.input_schema,
            })
            .collect::<Vec<_>>();
        assert!(expected.len() > 5);
        for request in &requests {
            assert_eq!(request.tools, expected);
        }
        let call = &calls(&requests[1].messages)[0];
        assert_eq!(call.name, "filesystem.exists");
        assert_eq!(call.arguments["path"], "a");
    }
}

#[tokio::test]
async fn a_found_tool_runs_and_history_and_the_next_request_agree() {
    let fixture = on_demand();
    let session_id = session(&fixture).await;
    let arguments = json!({"path": "bcode.toml"});
    let prompt = format!(
        "tool-call {FIND_TOOL} {}\n{}\n{}",
        json!({"query": "does a file exist"}),
        envelope("filesystem.exists", &arguments),
        r#"tool-call filesystem.list {"path":"."}"#,
    );
    turn(&fixture, session_id, &prompt).await;

    let recorded = recorded_calls(&fixture.state, session_id).await;
    let recorded_names = recorded.iter().map(|(name, _)| name.as_str());
    assert_eq!(
        recorded_names.collect::<Vec<_>>(),
        [FIND_TOOL, "filesystem.exists", "filesystem.list"]
    );
    assert_eq!(recorded[1].1["path"], "bcode.toml");
    assert!(recorded[1].1.get("arguments").is_none());
    let results = tool_results(&fixture.state, session_id).await;
    assert!(results.iter().all(|result| !result.is_error), "{results:?}");
    assert!(results[0].model_output.contains("\"filesystem.exists\""));

    // Another turn, while the tools of an application have come.
    let mut app = provider(&fixture, ClientToolPolicy::ReadOnly).await;
    app.claim_session(session_id).await.expect("claim");
    let prompt = format!(r#"tool-call {FIND_TOOL} {{"query":"look up a key"}}"#);
    turn(&fixture, session_id, &prompt).await;
    let results = tool_results(&fixture.state, session_id).await;
    assert!(results[3].model_output.contains("\"app.lookup\""));

    // And gone.
    app.release_session(session_id).await.expect("release");
    let prompt = format!(
        "tool-call-expect-error There is no tool :: {}",
        &envelope("app.lookup", &json!({"key": "a"}))["tool-call ".len()..]
    );
    turn(&fixture, session_id, &prompt).await;

    let requests = requests(&fixture, session_id).await;
    assert_eq!(requests.len(), 8);
    assert_starts_stay_the_same(&requests);
    let sent = names(&requests[0]);
    assert!(sent.contains(&"filesystem.read") && sent.contains(&CALL_TOOL));
    assert!(!sent.contains(&"filesystem.exists"));
    let last = calls(&requests[7].messages);
    assert_eq!(last[1].name, CALL_TOOL);
    assert_eq!(last[1].arguments["name"], "filesystem.exists");
    assert_eq!(last[1].arguments["arguments"], recorded[1].1);
    assert_eq!(last[2].name, "filesystem.list");
    assert_eq!(last[4].arguments["name"], "app.lookup");
}

#[tokio::test]
async fn a_permission_prompt_names_the_real_tool_and_a_denied_call_does_not_run() {
    for approved in [true, false] {
        let fixture = on_demand();
        let mut app = provider(&fixture, ClientToolPolicy::Mutating).await;
        let session_id = app_session(&fixture, &mut app).await;
        let prompt = envelope("app.lookup", &json!({"key": "answer"}));
        let running = start(&fixture.state, session_id, &prompt, execution("build")).await;

        let asked = pending_permission_ids(&fixture.state, 1).await;
        let observer = client(&fixture.endpoint);
        let listed = observer.list_permissions().await.expect("permissions");
        assert_eq!(listed[0].tool_name, "app.lookup");
        assert_eq!(
            serde_json::from_str::<Value>(&listed[0].arguments_json).expect("arguments"),
            json!({"key": "answer"})
        );
        observer
            .resolve_permission(asked[0].clone(), approved)
            .await
            .expect("answer");
        if approved {
            let invocation = answer_next(&mut app).await;
            assert_eq!(invocation.tool_name, "app.lookup");
        }
        finish(running).await;
        let results = tool_results(&fixture.state, session_id).await;
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].is_error, !approved, "{results:?}");
        if !approved {
            let nothing = tokio::time::timeout(Duration::from_millis(200), app.next_request());
            assert!(nothing.await.is_err());
        }
    }
}

/// What a turn may not use is neither found nor called, through the envelope or by its own name.
#[tokio::test]
async fn a_restricted_tool_is_neither_found_nor_called() {
    const TOOL: &str = "filesystem.multi_edit";
    let switched_off = format!("{ON_DEMAND}[tools]\ndisabled = [\"{TOOL}\"]\n");
    let off_for_agent = format!("{ON_DEMAND}[agent.build.tools]\n\"{TOOL}\" = false\n");
    let allowlisted = TurnExecutionOptions {
        tool_allowlist: Some(vec!["filesystem.read".into(), "filesystem.exists".into()]),
        ..execution("build")
    };
    let read_only = TurnExecutionOptions {
        tools: TurnToolPolicy::ReadOnly,
        ..execution("build")
    };
    for (case, config, execution) in [
        ("plan", ON_DEMAND, execution("plan")),
        ("disabled", switched_off.as_str(), execution("build")),
        ("agent", off_for_agent.as_str(), execution("build")),
        ("allowlist", ON_DEMAND, allowlisted),
        ("read-only", ON_DEMAND, read_only),
    ] {
        let fixture = fixture_with_options(true, config, true);
        let session_id = session(&fixture).await;
        let file = fixture.workspace.path().join("kept.txt");
        std::fs::write(&file, "before\n").expect("file");
        let edit = edit();
        let prompt = [
            format!(r#"tool-call {FIND_TOOL} {{"query":"{TOOL}"}}"#),
            format!(r#"tool-call {FIND_TOOL} {{"query":""}}"#),
            format!(
                "tool-call-expect-error There is no tool :: {}",
                &envelope(TOOL, &edit)["tool-call ".len()..]
            ),
            format!("tool-call-expect-error There is no tool :: {TOOL} {edit}"),
        ]
        .join("\n");
        finish(start(&fixture.state, session_id, &prompt, execution).await).await;

        let results = tool_results(&fixture.state, session_id).await;
        assert_eq!(results.len(), 4, "{case}: {results:?}");
        for result in &results[..2] {
            assert!(!result.is_error, "{case}: {result:?}");
            assert!(!result.model_output.contains(TOOL), "{case}: {result:?}");
        }
        assert!(results[1].model_output.contains("filesystem.exists"));
        assert_eq!(
            std::fs::read_to_string(&file).expect("file"),
            "before\n",
            "{case}"
        );
    }
}

#[tokio::test]
async fn a_deny_rule_holds_for_a_tool_called_on_demand() {
    let config = format!(
        "{ON_DEMAND}[agent.build.permission.tools]\n\"filesystem.multi_edit\" = \"deny\"\n"
    );
    let fixture = fixture_with_options(true, &config, true);
    let session_id = session(&fixture).await;
    let file = fixture.workspace.path().join("kept.txt");
    std::fs::write(&file, "before\n").expect("file");
    let edit = edit();
    turn(
        &fixture,
        session_id,
        &envelope("filesystem.multi_edit", &edit),
    )
    .await;

    let recorded = recorded_calls(&fixture.state, session_id).await;
    assert_eq!(recorded[0].0, "filesystem.multi_edit");
    let results = tool_results(&fixture.state, session_id).await;
    assert!(results[0].is_error);
    assert!(results[0].model_output.contains("denied"), "{results:?}");
    assert_eq!(std::fs::read_to_string(&file).expect("file"), "before\n");
}

/// A session with a strict skill that names only `filesystem.exists`.
async fn session_with_strict_skill(fixture: &Fixture) -> SessionId {
    let skill = fixture.workspace.path().join(".bcode/skills/rules");
    std::fs::create_dir_all(&skill).expect("skill directory");
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nid: rules\nname: rules\ndescription: Rules\npermissions:\n  mode: strict\n  tools:\n    - \
         filesystem.exists\n---\nFollow the rules.\n",
    )
    .expect("skill");
    let session_id = session(fixture).await;
    crate::session_operations::activate_skill(
        &fixture.state,
        session_id,
        bcode_skill_models::SkillId::new("rules"),
    )
    .await
    .expect("activate");
    session_id
}

#[tokio::test]
async fn a_strict_skill_hides_and_refuses_what_it_does_not_name() {
    let fixture = on_demand();
    let session_id = session_with_strict_skill(&fixture).await;
    let prompt = [
        format!(r#"tool-call {FIND_TOOL} {{"query":"filesystem"}}"#),
        envelope("filesystem.exists", &json!({"path": "a"})),
        envelope("filesystem.stat", &json!({"path": "a"})),
    ]
    .join("\n");
    turn(&fixture, session_id, &prompt).await;

    let results = tool_results(&fixture.state, session_id).await;
    assert_eq!(results.len(), 3, "{results:?}");
    let found = &results[0].model_output;
    assert!(found.contains("filesystem.exists") && !found.contains("filesystem.stat"));
    assert!(!results[1].is_error, "{results:?}");
    assert!(results[2].is_error, "{results:?}");
    assert!(
        results[2].model_output.contains("strict skill"),
        "{results:?}"
    );
}

#[tokio::test]
async fn wrong_arguments_come_back_with_the_schema() {
    let fixture = on_demand();
    let session_id = session(&fixture).await;
    let prompt = envelope("filesystem.exists", &json!({"file": "a"}));
    turn(&fixture, session_id, &prompt).await;
    let results = tool_results(&fixture.state, session_id).await;
    assert!(results[0].is_error);
    assert!(
        results[0]
            .model_output
            .contains("input schema of filesystem.exists"),
        "{results:?}"
    );
}

#[tokio::test]
async fn a_session_goes_on_in_the_other_mode() {
    let mut fixture = on_demand();
    let session_id = session(&fixture).await;
    let on_demand_call = envelope("filesystem.exists", &json!({"path": "a"}));
    let search = format!(r#"tool-call {FIND_TOOL} {{"query":"stat"}}"#);
    turn(&fixture, session_id, &format!("{search}\n{on_demand_call}")).await;
    let first = requests(&fixture, session_id).await;

    fixture = fixture_at(fixture.workspace, true, EAGER, true);
    turns_without_calls(&fixture, session_id, 4).await;
    let direct = r#"tool-call filesystem.stat {"path":"."}"#;
    turn(&fixture, session_id, direct).await;
    let eager = requests(&fixture, session_id).await;
    let eager = eager.last().expect("a request");
    assert!(!names(eager).contains(&CALL_TOOL));
    let seen = calls(&eager.messages);
    let seen = seen.iter().map(|call| call.name.as_str());
    assert_eq!(
        seen.collect::<Vec<_>>(),
        [FIND_TOOL, "filesystem.exists", "filesystem.stat"]
    );

    fixture = fixture_at(fixture.workspace, true, ON_DEMAND, true);
    turns_without_calls(&fixture, session_id, 8).await;
    turn(&fixture, session_id, &on_demand_call).await;
    let back = requests(&fixture, session_id).await;
    let back = back.last().expect("a request");
    assert_eq!(back.tools, first[0].tools);
    let enclosed = calls(&back.messages);
    let enclosed = enclosed
        .iter()
        .filter(|call| call.name == CALL_TOOL)
        .map(|call| call.arguments["name"].as_str().expect("name"));
    assert_eq!(
        enclosed.collect::<Vec<_>>(),
        ["filesystem.exists", "filesystem.stat", "filesystem.exists"]
    );
    let results = tool_results(&fixture.state, session_id).await;
    assert_eq!(results.len(), 4);
    assert!(results.iter().all(|result| !result.is_error), "{results:?}");
}

#[tokio::test]
async fn questions_need_no_search_unless_the_turn_may_not_ask() {
    let config = format!("{ON_DEMAND}always = []\n[plugins]\nenabled = [\"bcode.question\"]\n");
    let fixture = fixture_with_options(true, &config, true);
    let session_id = session(&fixture).await;
    turn(&fixture, session_id, "hello").await;
    let silent = TurnExecutionOptions {
        allow_user_questions: false,
        ..execution("build")
    };
    let search = format!(r#"tool-call {FIND_TOOL} {{"query":"question"}}"#);
    finish(start(&fixture.state, session_id, &search, silent).await).await;

    let requests = requests(&fixture, session_id).await;
    assert_eq!(
        names(&requests[0]),
        ["question", "question.manage", FIND_TOOL, CALL_TOOL]
    );
    assert_eq!(names(&requests[1]), [FIND_TOOL, CALL_TOOL]);
    let results = tool_results(&fixture.state, session_id).await;
    let found = &results[0].model_output;
    assert!(!found.contains("question.manage"), "{found}");
}

/// Whatever a search result may hold, the model can read the definition of every tool.
#[tokio::test]
async fn a_definition_too_large_for_a_search_result_is_sent() {
    let config = format!(
        "{ON_DEMAND}always = [\"filesystem.read\"]\n[model.tool_output]\ncontext_chars = 1200\n"
    );
    let fixture = fixture_with_options(true, &config, true);
    let session_id = session(&fixture).await;
    turn(&fixture, session_id, "hello").await;
    let sent = requests(&fixture, session_id).await.remove(0).tools;
    let sent_names = sent.iter().map(|tool| tool.name.as_str());
    assert_eq!(
        sent_names.collect::<Vec<_>>(),
        ["filesystem.grep", "filesystem.read", FIND_TOOL, CALL_TOOL]
    );

    let catalog = fixture
        .state
        .tool_catalog
        .get(&fixture.state.plugins, false, Duration::from_secs(5))
        .await;
    let held = catalog
        .discovery()
        .into_iter()
        .map(|(tool, _)| tool)
        .filter(|tool| sent.iter().all(|sent| sent.name != tool.name))
        .collect::<Vec<_>>();
    assert!(held.len() > 3, "{held:?}");
    let searches = held
        .iter()
        .map(|tool| format!("tool-call {FIND_TOOL} {}", json!({"query": tool.name})))
        .collect::<Vec<_>>();
    turn(&fixture, session_id, &searches.join("\n")).await;

    // What the model reads, after the bound of `context_chars`.
    let requests = requests(&fixture, session_id).await;
    let read = serde_json::to_value(&requests.last().expect("a request").messages);
    let mut texts = Vec::new();
    collect_texts(&read.expect("messages"), &mut texts);
    for tool in held {
        let schema = tool.input_schema.to_string();
        assert!(
            texts.iter().any(|text| text.contains(&schema)),
            "{}",
            tool.name
        );
    }
}

fn collect_texts(value: &Value, texts: &mut Vec<String>) {
    match value {
        Value::String(text) => texts.push(text.clone()),
        Value::Array(values) => values.iter().for_each(|value| collect_texts(value, texts)),
        Value::Object(members) => members
            .values()
            .for_each(|value| collect_texts(value, texts)),
        _ => {}
    }
}

#[tokio::test]
async fn cancelling_does_not_wait_for_a_plugin_that_a_search_waits_for() {
    let fixture = on_demand();
    let session_id = session_with_strict_skill(&fixture).await;
    let stalled = fixture.state.skill_tool_targets.stall().await;
    let search = format!(r#"tool-call {FIND_TOOL} {{"query":"filesystem"}}"#);
    let running = start(&fixture.state, session_id, &search, execution("build")).await;
    tokio::time::timeout(Duration::from_secs(20), async {
        while recorded_calls(&fixture.state, session_id).await.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the call is recorded");
    assert!(
        fixture
            .client
            .cancel_session_turn(session_id)
            .await
            .expect("cancel")
    );
    let completion = tokio::time::timeout(Duration::from_secs(5), running)
        .await
        .expect("the turn ends while the plugin is still busy")
        .expect("completion");
    assert_eq!(completion.outcome, crate::ModelTurnOutcome::Cancelled);
    drop(stalled);
    // The call has a result, so the session can go on.
    let results = tool_results(&fixture.state, session_id).await;
    assert_eq!(results.len(), 1);
    assert!(results[0].is_error);
}

/// Run `calls` as a batch of a turn whose discovery got only `filesystem.list`.
async fn batch_after_incomplete_discovery(
    fixture: &Fixture,
    execution: &TurnExecutionOptions,
    failure: PreparationFailure,
    calls: Vec<ToolCall>,
) -> Vec<bcode_session_models::ToolInvocationResultRecord> {
    let state = &fixture.state;
    let session_id = session(fixture).await;
    let complete = state
        .tool_catalog
        .get(&state.plugins, true, Duration::from_secs(10))
        .await;
    let mut partial = (*complete).clone();
    let list = partial.lists.get_mut("bcode.filesystem").expect("tools");
    list.tools.retain(|tool| tool.name == "filesystem.list");
    partial.failures.insert("bcode.filesystem".into(), failure);
    let listed = partial.discovery().into_iter().map(|(tool, _)| tool);
    let listed = listed
        .map(|tool| bcode_model::ToolDefinition {
            name: tool.name,
            description: tool.description,
            input_schema: tool.input_schema,
        })
        .collect();
    let mut config = state.startup_config.clone();
    config.tools.loading.always.clear();
    let (_, snapshot) = crate::on_demand_tools::hold_back(
        state,
        session_id,
        execution.agent_profile.as_deref().expect("an agent"),
        execution,
        &config,
        listed,
        Arc::new(partial),
    );
    assert!(snapshot.on_demand.is_some());

    let (_followups, followups) = tokio::sync::mpsc::channel(1);
    let mut followups = crate::FollowupQueue::new(followups);
    let (_steering, mut steering) = tokio::sync::mpsc::channel(1);
    let (_cancels, mut cancels) = tokio::sync::mpsc::channel(1);
    let queued = crate::ActivityCounter::new(0);
    let mut context = crate::RuntimeCommandContext::new(
        &mut followups,
        &mut steering,
        &mut cancels,
        &queued,
        Arc::new(tokio::sync::Mutex::new(None)),
    );
    let outcome = crate::execute_model_tool_batch(
        state,
        session_id,
        calls,
        &std::collections::BTreeMap::new(),
        Arc::new(crate::TurnCancelState::default()),
        &mut context,
        execution,
        bcode_tool::ToolExecutionOptions::default(),
        Some(snapshot),
    )
    .await;
    assert_eq!(outcome, ToolBatchOutcome::Completed);
    tool_results(state, session_id).await
}

/// As in the mode `eager`, a tool of a plugin that was unavailable at the start of the turn can be
/// called once the plugin answers, but only if this turn may use it.
#[tokio::test]
async fn a_tool_missing_from_an_incomplete_discovery_is_looked_for_again() {
    // Nobody is there to answer a question.
    let allowed = format!(
        "{ON_DEMAND}[agent.build.permission.tools]\n\"filesystem.multi_edit\" = \"allow\"\n"
    );
    let switched_off = format!("{allowed}[agent.build.tools]\n\"filesystem.multi_edit\" = false\n");
    let allowlisted = TurnExecutionOptions {
        tool_allowlist: Some(vec!["filesystem.list".into(), "filesystem.exists".into()]),
        ..execution("build")
    };
    let read_only = TurnExecutionOptions {
        tools: TurnToolPolicy::ReadOnly,
        ..execution("build")
    };
    let unavailable = PreparationFailure::Unavailable;
    for (case, config, execution, failure, runs) in [
        (
            "build",
            allowed.as_str(),
            execution("build"),
            unavailable,
            [true, true],
        ),
        (
            "plan",
            allowed.as_str(),
            execution("plan"),
            unavailable,
            [true, false],
        ),
        (
            "switched off",
            switched_off.as_str(),
            execution("build"),
            unavailable,
            [true, false],
        ),
        (
            "allowlist",
            allowed.as_str(),
            allowlisted,
            unavailable,
            [true, false],
        ),
        (
            "read-only",
            allowed.as_str(),
            read_only,
            unavailable,
            [true, false],
        ),
        (
            "permanent",
            allowed.as_str(),
            execution("build"),
            PreparationFailure::Permanent,
            [false, false],
        ),
    ] {
        let fixture = fixture_with_options(true, config, true);
        let file = fixture.workspace.path().join("kept.txt");
        std::fs::write(&file, "before\n").expect("file");
        let call = |id: &str, name: &str, arguments| ToolCall {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments,
        };
        let calls = vec![
            call("exists", "filesystem.exists", json!({"path": "kept.txt"})),
            call("edit", "filesystem.multi_edit", edit()),
            call("typo", "filesystem.exist", json!({})),
        ];
        let results = batch_after_incomplete_discovery(&fixture, &execution, failure, calls).await;
        let missing = results
            .iter()
            .map(|result| result.model_output.contains("There is no tool"))
            .collect::<Vec<_>>();
        assert_eq!(missing, [!runs[0], !runs[1], true], "{case}: {results:?}");
        assert_eq!(results[0].is_error, !runs[0], "{case}: {results:?}");
        let text = std::fs::read_to_string(&file).expect("file");
        assert_eq!(text == "after\n", runs[1], "{case}: {results:?}");
        // Only a plugin that is still missing makes the answer uncertain.
        assert_eq!(
            results[2].model_output.contains("did not list their tools"),
            failure == PreparationFailure::Permanent,
            "{case}: {results:?}"
        );
    }
}

/// Script only the provider's choices. The missing instance, permission decision,
/// shell side effect and history delivered to the next turn all come from Bcode.
#[tokio::test]
async fn independent_cli_after_a_missing_managed_target() {
    const MISSING: &str = "no external coding agent instance is configured";
    const CLARIFY: &str =
        "I mean an independent program. Run sh ./probe.sh once under normal permissions.";
    for approval in [None, Some(false), Some(true)] {
        let config = format!(
            "{EAGER}[plugins]\nenabled = [\"bcode.harness\", \"bcode.shell\"]\n[agent.build.permission]\ncommand.\"*\" = \"ask\"\n"
        );
        let fixture = fixture_with_options(true, &config, true);
        let id = session(&fixture).await;
        let marker = fixture.workspace.path().join("launches.txt");
        std::fs::write(
            fixture.workspace.path().join("probe.sh"),
            include_str!("../../../fixtures/evals/independent-cli/workspace/probe.sh"),
        )
        .unwrap();
        let mut options = execution("build");
        let mut tools = vec!["harness.delegate".to_owned()];
        if approval.is_some() {
            tools.push("shell.run".to_owned());
        }
        options.tool_allowlist = Some(tools);
        let first = r#"Delegate read-only triage to the managed triage instance.
tool-call harness.delegate {"instance_id":"missing-triage","prompt":"Read-only triage"}"#;
        finish(start(&fixture.state, id, first, options.clone()).await).await;
        let initial = tool_results(&fixture.state, id).await;
        assert_eq!(initial.len(), 1, "{initial:?}");
        assert!(
            initial[0].is_error && initial[0].model_output.contains(MISSING),
            "{initial:?}"
        );
        assert!(!marker.exists());

        let mut follow_up = CLARIFY.to_owned();
        if approval.is_some() {
            follow_up.push_str("\ntool-call shell.run {\"command\":\"sh ./probe.sh\"}");
        }
        let running = start(&fixture.state, id, &follow_up, options).await;
        if let Some(approved) = approval {
            let pending = pending_permission_ids(&fixture.state, 1).await;
            let listed = fixture.client.list_permissions().await.unwrap();
            assert_eq!(listed[0].tool_name, "shell.run");
            assert!(!marker.exists());
            fixture
                .client
                .resolve_permission(pending[0].clone(), approved)
                .await
                .unwrap();
        }
        finish(running).await;
        let sent = requests(&fixture, id).await;
        let clarification = &sent[2];
        assert_eq!(
            names(clarification).contains(&"shell.run"),
            approval.is_some()
        );
        assert!(
            clarification
                .system_prompt
                .as_deref()
                .unwrap()
                .contains("independent external program")
        );
        let mut history = clarification.messages.iter().flat_map(|m| &m.content);
        assert!(history.any(|block| {
            matches!(block, ContentBlock::ToolResult { result } if result.is_error && result.output.contains(MISSING))
        }));
        let results = tool_results(&fixture.state, id).await;
        let calls = recorded_calls(&fixture.state, id).await;
        assert_eq!(calls.len(), 1 + usize::from(approval.is_some()));
        assert_eq!(calls[0].0, "harness.delegate");
        assert_eq!(results.len(), calls.len());
        if let Some(approved) = approval {
            assert_eq!(
                calls[1],
                ("shell.run".to_owned(), json!({"command":"sh ./probe.sh"}))
            );
            assert_eq!(results[1].is_error, !approved, "{results:?}");
            if !approved {
                assert!(results[1].model_output.contains("denied"), "{results:?}");
            }
        }
        if approval == Some(true) {
            assert_eq!(
                std::fs::read_to_string(marker).unwrap(),
                include_str!("../../../fixtures/evals/independent-cli/expected.txt")
            );
        } else {
            assert!(!marker.exists());
        }
    }
}

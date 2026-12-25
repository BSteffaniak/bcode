//! The agent tools against a hosted engine: who the caller is, child runs, spawned tasks,
//! context reads, signals and their limits.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use bcode_tool::ToolInvocationResponse;
use bcode_workflow::models::RunId;
use bcode_workflow_plugin_models::ListRunsRequest;
use bmux_plugin_sdk::ServiceCancellation;
use serde_json::{Value, json};

use super::{Fixture, REVIEW, agent_session, client, watch_until};
use crate::config::WorkflowConfig;
use crate::host::WorkflowHost;
use crate::tools::{Descriptor, ToolCall};

/// Call `tool` as `session` would.
async fn call(
    host: &Arc<WorkflowHost>,
    session: Option<&str>,
    workspace: &std::path::Path,
    tool: &str,
    arguments: Value,
) -> ToolInvocationResponse {
    let call = ToolCall {
        tool_call_id: "call-1".into(),
        name: tool.into(),
        arguments,
        descriptor: Descriptor {
            session_id: session.map(str::to_owned),
            working_directory: Some(workspace.to_path_buf()),
        },
    };
    host.call_tool(call, &ServiceCancellation::default()).await
}

fn ok(response: &ToolInvocationResponse) -> Value {
    assert!(!response.is_error, "{}", response.output);
    serde_json::from_str(&response.output).expect("json output")
}

/// Start `review` and wait for its agent step's session; returns the run and the session.
async fn running_review(fixture: &Fixture, host: &Arc<WorkflowHost>) -> (RunId, String) {
    let client = client(host);
    let run = client
        .start(&fixture.start("review"))
        .await
        .expect("start")
        .run_id;
    let running = watch_until(&client, &run, |snapshot| {
        agent_session(snapshot, "review").is_some()
    })
    .await;
    let session = agent_session(&running, "review").expect("session");
    (run, session)
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_steps_session_reads_its_own_run_and_step() {
    let fixture = Fixture::new();
    fixture.definition("review", REVIEW);
    let host = fixture.host("daemon-a");
    let (run, session) = running_review(&fixture, &host).await;

    let overview = ok(&call(
        &host,
        Some(&session),
        &fixture.workspace,
        "workflow.context",
        Value::Null,
    )
    .await);
    assert_eq!(overview["run"], json!(run));
    assert_eq!(overview["workflow"], "review");
    assert_eq!(overview["status"], "active");
    assert_eq!(overview["you"]["step"], "review");

    let tasks = ok(&call(
        &host,
        Some(&session),
        &fixture.workspace,
        "workflow.context",
        json!({ "view": "tasks", "limit": 1 }),
    )
    .await);
    assert_eq!(tasks["items"].as_array().map(Vec::len), Some(1));
    assert_eq!(tasks["next_offset"], 1);

    let stranger = call(
        &host,
        Some("someone-else"),
        &fixture.workspace,
        "workflow.context",
        Value::Null,
    )
    .await;
    assert!(stranger.is_error);
    assert!(
        stranger.output.contains("name the `run`"),
        "{}",
        stranger.output
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn spawned_agents_run_under_the_calling_step_and_join() {
    let fixture = Fixture::new();
    fixture.definition("review", REVIEW);
    let host = fixture.host("daemon-a");
    let (run, session) = running_review(&fixture, &host).await;

    let started = ok(&call(
        &host,
        Some(&session),
        &fixture.workspace,
        "workflow.spawn",
        json!({
            "tasks": [
                { "key": "security", "kind": "agent", "prompt": "Check security." },
                { "key": "files", "kind": "map", "items": ["a.rs", "b.rs"], "prompt": "Review one file." },
            ],
            "wait": false,
        }),
    )
    .await);
    let keys: Vec<&str> = started["tasks"]
        .as_array()
        .expect("tasks")
        .iter()
        .filter_map(|task| task["key"].as_str())
        .collect();
    assert_eq!(keys, ["security", "files"]);

    let children = ok(&call(
        &host,
        Some(&session),
        &fixture.workspace,
        "workflow.context",
        json!({ "view": "children" }),
    )
    .await);
    let steps: Vec<&str> = children["items"]
        .as_array()
        .expect("children")
        .iter()
        .filter_map(|child| child["step"].as_str())
        .collect();
    assert_eq!(steps, ["review/security", "review/files"]);

    fixture.sessions.finish.store(true, Ordering::SeqCst);
    let joined = ok(&call(
        &host,
        Some(&session),
        &fixture.workspace,
        "workflow.spawn",
        json!({
            "tasks": [{ "key": "summary", "kind": "agent", "prompt": "Summarize." }],
            "join": "all_settled",
        }),
    )
    .await);
    assert_eq!(joined["tasks"][0]["status"], "completed", "{joined}");
    assert_eq!(
        joined["tasks"][0]["output"]["text"], "reviewed: Summarize.",
        "{joined}"
    );

    let done = watch_until(&client(&host), &run, |snapshot| {
        snapshot.summary.status.is_terminal()
    })
    .await;
    assert_eq!(
        done.summary.status,
        bcode_workflow::models::RunStatus::Completed,
        "{:?}",
        done.error
    );
    assert!(
        done.graph
            .nodes
            .iter()
            .any(|node| node.step_key.as_str() == "review/files[1]"),
        "the fan-out shows in the run graph"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn spawning_past_the_configured_depth_is_refused() {
    let fixture = Fixture::new();
    fixture.definition("review", REVIEW);
    let host = fixture.host_with("daemon-a", &[], |config: &mut WorkflowConfig| {
        config.tools.max_spawn_depth = 1;
    });
    let (_, session) = running_review(&fixture, &host).await;
    let refused = call(
        &host,
        Some(&session),
        &fixture.workspace,
        "workflow.spawn",
        json!({ "tasks": [{ "key": "deeper", "kind": "agent", "prompt": "Go on." }] }),
    )
    .await;
    assert!(refused.is_error);
    assert!(
        refused.output.contains("tools.max_spawn_depth"),
        "{}",
        refused.output
    );
    let outside = call(
        &host,
        Some("plain-session"),
        &fixture.workspace,
        "workflow.spawn",
        json!({ "tasks": [{ "key": "x", "kind": "agent", "prompt": "Go." }] }),
    )
    .await;
    assert!(outside.is_error);
    assert!(
        outside.output.contains("workflow.run"),
        "{}",
        outside.output
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn runs_started_from_a_step_are_its_child_runs() {
    let fixture = Fixture::new();
    fixture.definition("review", REVIEW);
    fixture.sessions.finish.store(false, Ordering::SeqCst);
    let host = fixture.host("daemon-a");
    let (run, session) = running_review(&fixture, &host).await;
    let inline = json!({
        "name": "inline-echo",
        "steps": [{ "key": "wait", "kind": "sleep", "duration_ms": 1 }],
        "output_from": "input",
    });
    let started = ok(&call(
        &host,
        Some(&session),
        &fixture.workspace,
        "workflow.run",
        json!({ "definition": inline, "input": { "n": 1 }, "wait": true, "timeout_ms": 20000 }),
    )
    .await);
    assert_eq!(started["status"], "completed", "{started}");
    assert_eq!(started["output"], json!({ "n": 1 }));
    let child = RunId::from(started["run"].as_str().expect("run id"));
    let child_overview = ok(&call(
        &host,
        Some(&session),
        &fixture.workspace,
        "workflow.context",
        json!({ "run": child.as_str() }),
    )
    .await);
    assert_eq!(child_overview["parent_run"], json!(run));
}

#[tokio::test(flavor = "multi_thread")]
async fn sessions_start_their_own_runs_and_signal_only_those() {
    let fixture = Fixture::new();
    fixture.definition(
        "gated",
        r#"
name = "gated"
output_from = "steps.gate.output"

[[steps]]
key = "gate"
kind = "wait"
signal = "approval"
schema = { type = "object", properties = { approved = { type = "boolean" } } }
"#,
    );
    let host = fixture.host("daemon-a");
    let started = ok(&call(
        &host,
        Some("chat-1"),
        &fixture.workspace,
        "workflow.run",
        json!({ "workflow": "gated" }),
    )
    .await);
    let run = started["run"].as_str().expect("run").to_owned();
    assert_eq!(started["status"], "active");

    let refused = call(
        &host,
        Some("chat-2"),
        &fixture.workspace,
        "workflow.signal",
        json!({ "run": run, "step": "gate", "signal": "approval", "value": { "approved": true } }),
    )
    .await;
    assert!(refused.is_error);
    assert!(refused.output.contains("neither"), "{}", refused.output);

    // The gate may not be waiting yet; deliver until it is.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let delivered = ok(&call(
            &host,
            Some("chat-1"),
            &fixture.workspace,
            "workflow.signal",
            json!({ "run": run, "step": "gate", "signal": "approval", "value": { "approved": true } }),
        )
        .await);
        if delivered["delivery"] == "delivered" {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{delivered}");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let done = watch_until(&client(&host), &RunId::new(&run), |snapshot| {
        snapshot.summary.status.is_terminal()
    })
    .await;
    assert_eq!(done.output, Some(json!({ "approved": true })));
    assert_eq!(done.summary.session.as_deref(), Some("chat-1"));
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_a_call_ends_its_wait_for_a_run() {
    let fixture = Fixture::new();
    fixture.definition(
        "ask",
        r#"
name = "ask"

[[steps]]
key = "ask"
kind = "wait"
signal = "answer"
schema = { type = "string" }
"#,
    );
    let host = fixture.host("daemon-a");
    let cancellation = ServiceCancellation::default();
    let call = host.call_tool(
        ToolCall {
            tool_call_id: "call-1".into(),
            name: "workflow.run".into(),
            // The run waits for a signal nothing sends, longer than any test runs.
            arguments: json!({ "workflow": "ask", "wait": true }),
            descriptor: Descriptor {
                session_id: Some("someone".into()),
                working_directory: Some(fixture.workspace.clone()),
            },
        },
        &cancellation,
    );
    // Cancel once the run waits for its signal; a call that ends before that shows why.
    let client = client(&host);
    let started = async {
        let request = ListRunsRequest {
            status: None,
            limit: None,
            before: None,
        };
        while client
            .list_runs(&request)
            .await
            .expect("runs")
            .list
            .runs
            .is_empty()
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    };
    let mut call = std::pin::pin!(call);
    let response = tokio::select! {
        response = &mut call => response,
        () = started => {
            cancellation.cancel();
            call.await
        }
    };
    assert!(response.is_error);
    assert_eq!(response.output, "cancelled", "the call ended on its own");
}

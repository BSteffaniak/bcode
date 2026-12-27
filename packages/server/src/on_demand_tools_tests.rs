//! Tools on demand driven end to end: a fake-provider turn finds a tool that it did not get, calls
//! it through the envelope, and the shared permission policy sees the real tool.

// Each test's fixture owns the daemon state and socket for the whole test on purpose.
#![allow(clippy::significant_drop_tightening)]

use bcode_session_models::{SessionEventKind, TurnAdmissionMetadata, TurnExecutionOptions};
use bcode_tool::client_tool::ClientToolPolicy;

use crate::SubmittedModelTurn;
use crate::client_tools_tests::{
    Fixture, answer_next, app_session, finish, fixture_with_options, pending_permission_ids,
    provider, tool_results,
};
use crate::on_demand_tools::{CALL_TOOL, FIND_TOOL};

const ON_DEMAND: &str = "[tools.loading]\nmode = \"on-demand\"\nalways = [\"filesystem.read\"]\n";

async fn start(
    fixture: &Fixture,
    session_id: bcode_session_models::SessionId,
    prompt: &str,
) -> tokio::sync::oneshot::Receiver<crate::ModelTurnCompletion> {
    let submitted = crate::submit_session_model_turn_with_admission(
        &fixture.state,
        session_id,
        prompt.to_owned(),
        None,
        TurnAdmissionMetadata {
            execution: TurnExecutionOptions {
                provider_plugin_id: Some("bcode.fake-provider".into()),
                model_id: Some("fake-echo".into()),
                ..Default::default()
            },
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

#[tokio::test]
async fn a_found_tool_asks_under_its_own_name_and_runs_only_when_approved() {
    for approved in [true, false] {
        let fixture = fixture_with_options(false, ON_DEMAND, true);
        let mut provider = provider(&fixture, ClientToolPolicy::Mutating).await;
        let session_id = app_session(&fixture, &mut provider).await;
        let completion = start(
            &fixture,
            session_id,
            "tool-call tool.find {\"query\":\"look up live state\"}\n\
             tool-call tool.call {\"name\":\"app.lookup\",\"arguments\":{\"key\":\"answer\"}}",
        )
        .await;

        // The search does not ask. The call does, and names the tool in the envelope.
        let permissions = pending_permission_ids(&fixture.state, 1).await;
        let listed = fixture.client.list_permissions().await.expect("listed");
        assert_eq!(listed[0].tool_name, "app.lookup");
        assert!(listed[0].arguments_json.contains("answer"));
        assert!(!listed[0].arguments_json.contains("app.lookup"));
        fixture
            .client
            .resolve_permission(permissions[0].clone(), approved)
            .await
            .expect("resolved");
        if approved {
            let invocation = answer_next(&mut provider).await;
            assert_eq!(invocation.tool_name, "app.lookup");
        }
        finish(completion).await;

        let results = tool_results(&fixture.state, session_id).await;
        assert_eq!(results.len(), 2, "{results:?}");
        assert!(results[0].model_output.contains("\"name\":\"app.lookup\""));
        assert_eq!(results[1].is_error, !approved, "{results:?}");
        // The model's own calls come back to it as it made them.
        let requested = fixture
            .state
            .sessions
            .session_events_range(session_id, 0, u64::MAX, 4096)
            .await
            .expect("history")
            .into_iter()
            .filter_map(|event| match event.kind {
                SessionEventKind::ToolCallRequested { tool_name, .. }
                | SessionEventKind::PositionedToolCallRequested { tool_name, .. } => {
                    Some(tool_name)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(requested, [FIND_TOOL, CALL_TOOL]);
    }
}

#[tokio::test]
async fn an_envelope_cannot_reach_a_disabled_tool() {
    let config = format!("[tools]\ndisabled = [\"app.lookup\"]\n{ON_DEMAND}");
    let fixture = fixture_with_options(false, &config, true);
    let mut provider = provider(&fixture, ClientToolPolicy::ReadOnly).await;
    let session_id = app_session(&fixture, &mut provider).await;
    let completion = start(
        &fixture,
        session_id,
        "tool-call tool.call {\"name\":\"app.lookup\",\"arguments\":{\"key\":\"answer\"}}",
    )
    .await;
    finish(completion).await;
    let results = tool_results(&fixture.state, session_id).await;
    assert_eq!(results.len(), 1, "{results:?}");
    assert!(results[0].is_error, "{results:?}");
}

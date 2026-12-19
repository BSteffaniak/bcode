use std::sync::atomic::{AtomicUsize, Ordering};

use bcode_workflow_ui::HOST_ERROR_FAILED;
use bcode_workflow_ui::models::RunStatus;
use bcode_workflow_ui::ui_models::RunSummary;

use super::*;

#[test]
fn refusals_become_rejections() {
    for code in [
        error::REJECTED,
        error::NOT_FOUND,
        error::INVALID_REQUEST,
        error::NOT_OWNER,
    ] {
        assert!(service_error(code, "no").is_rejection(), "{code}");
    }
    let failure = service_error(error::UNAVAILABLE, "starting");
    assert!(!failure.is_rejection());
    assert_eq!(failure.code, error::UNAVAILABLE);
}

/// Answers the run-list watch: fails `failures` times, then lists one run per call.
struct Flaky {
    failures: usize,
    calls: AtomicUsize,
}

#[async_trait]
impl WorkflowService for Flaky {
    async fn call(&self, operation: &str, payload: Vec<u8>) -> Result<Vec<u8>, HostError> {
        type Watch = bcode_workflow_plugin_models::contract::client::WatchRunsEndpoint;
        assert_eq!(
            operation,
            bcode_workflow_plugin_models::contract::OP_WATCH_RUNS.as_str()
        );
        let request = bcode_plugin_sdk::decode_endpoint_request_payload::<Watch>(&payload)
            .expect("request")
            .request;
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call < self.failures {
            return Err(HostError::failed("daemon away"));
        }
        let summary = RunSummary {
            run_id: RunId::from(format!("run-{call}")),
            definition: bcode_workflow_ui::models::DefinitionRef::new("d", "h"),
            status: RunStatus::Active,
            created_at: Timestamp(0),
            ended_at: None,
            open_gates: 0,
            failed_tasks: 0,
            blocked_on_person: 0,
            session: None,
            parent: None,
            working_directory: None,
            pre_approved_tools: Vec::new(),
        };
        let revision = format!("r{call}");
        let response = WatchRunsResponse {
            list: (request.after_revision.as_deref() != Some(&revision)).then(|| RunList {
                runs: vec![summary],
            }),
            revision,
        };
        Ok(bcode_plugin_sdk::endpoint_response::<Watch>(&response).payload)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_feed_reports_disconnection_and_resynchronizes() {
    let service = Arc::new(Flaky {
        failures: 1,
        calls: AtomicUsize::new(0),
    });
    let host = ServiceHost::new(
        WorkflowClient::new(service),
        ServiceHostOptions::default(),
        tokio::runtime::Handle::current(),
    );
    let mut feed = host.subscribe_runs().expect("feed");
    let first = feed.events.recv().await.expect("event");
    assert!(
        matches!(first, FeedEvent::State(FeedState::Disconnected { .. })),
        "{first:?}"
    );
    assert_eq!(
        feed.events.recv().await,
        Some(FeedEvent::State(FeedState::Resynchronizing))
    );
    let Some(FeedEvent::Snapshot(list)) = feed.events.recv().await else {
        panic!("a snapshot after resynchronizing");
    };
    assert_eq!(list.runs[0].run_id, RunId::from("run-1"));
}

#[tokio::test(flavor = "multi_thread")]
async fn hosts_without_session_openers_reject_opening_sessions() {
    let host = ServiceHost::new(
        WorkflowClient::new(Arc::new(Flaky {
            failures: 0,
            calls: AtomicUsize::new(0),
        })),
        ServiceHostOptions::default(),
        tokio::runtime::Handle::current(),
    );
    let error = host.open_session("s".into()).await.unwrap_err();
    assert!(error.is_rejection());
    assert_eq!(
        host.copy_to_clipboard("x").unwrap_err().code,
        HOST_ERROR_FAILED
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_terminal_host_hands_its_terminal_to_bcode_for_sessions() {
    let host = ServiceHost::new(
        WorkflowClient::new(Arc::new(Flaky {
            failures: 0,
            calls: AtomicUsize::new(0),
        })),
        ServiceHostOptions::default(),
        tokio::runtime::Handle::current(),
    )
    .on_terminal(PathBuf::from("/opt/bcode/bin/bcode"));
    let handoff = host.take_handoff();
    assert!(handoff.is_some(), "the UI's loop takes the handoff");
    assert!(host.take_handoff().is_none(), "once");
    // Without a loop to hand the terminal to, opening a session fails rather than hangs.
    drop(handoff);
    let error = host
        .open_session("0b6e9c0e-1d6b-4f0e-9a51-5c2f1d3e4a7b".into())
        .await
        .unwrap_err();
    assert!(!error.is_rejection(), "{error}");
}

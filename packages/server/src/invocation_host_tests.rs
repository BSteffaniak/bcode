//! The host calls of one tool invocation.
use super::*;
use bcode_plugin_sdk::definition::invocation_services::ResponsePolicy;

const PROMPT: Duration = Duration::from_secs(5);

struct Fixture {
    state: Arc<ServerState>,
    call: bcode_model::ToolCall,
    policy_metadata: ToolPolicyAuthorizationMetadata,
    inputs: Mutex<mpsc::Receiver<ToolInvocationInput>>,
    send: mpsc::Sender<ToolInvocationInput>,
    cancel_state: TurnCancelState,
}

impl Fixture {
    fn new() -> Self {
        let (send, inputs) = mpsc::channel(4);
        Self {
            state: Arc::new(crate::tests::test_server_state(
                bcode_session::SessionManager::default(),
            )),
            call: bcode_model::ToolCall {
                id: "call".to_owned(),
                name: "example".to_owned(),
                arguments: serde_json::Value::Null,
            },
            policy_metadata: ToolPolicyAuthorizationMetadata {
                requires_permission: false,
                aliases: Vec::new(),
                compatibility_aliases: Vec::new(),
                capabilities: Vec::new(),
                permission_category: None,
                operation: bcode_agent_profile::ToolPolicyOperation::ReadOnly,
                summary: None,
            },
            inputs: Mutex::new(inputs),
            send,
            cancel_state: TurnCancelState::default(),
        }
    }

    /// The output of `work`, while the invocation's host calls are answered.
    async fn serving<T>(&self, work: impl AsyncFnOnce(Arc<ToolHost>) -> T) -> T {
        let (host, calls) = tool_host();
        let serving = serve(
            ToolInvocation {
                state: &self.state,
                session_id: SessionId::new(),
                plugin_id: "example.tool",
                call: &self.call,
                policy_metadata: &self.policy_metadata,
                inputs: &self.inputs,
                cancel_state: &self.cancel_state,
            },
            calls,
        );
        let both = async { tokio::join!(work(host), serving) };
        tokio::time::timeout(PROMPT, both).await.expect("settles").0
    }

    async fn send(&self, input_id: &str) {
        let input = ToolInvocationInput {
            invocation_id: self.call.id.clone(),
            input_id: input_id.to_owned(),
            producer_id: "test".to_owned(),
            schema: "test".to_owned(),
            schema_version: 1,
            payload: serde_json::Value::Null,
        };
        self.send.send(input).await.expect("input is queued");
    }
}

fn received(resolution: ToolInvocationInputResolution) -> String {
    match resolution {
        ToolInvocationInputResolution::Received { input } => input.input_id,
        other => panic!("an input was expected, got {other:?}"),
    }
}

#[tokio::test]
async fn an_input_belongs_to_a_wait_that_is_still_awaited() {
    let fixture = Fixture::new();
    fixture
        .serving(async |host| {
            // The abandoned wait must not take the input the next one is waiting for.
            let mut abandoned = host.receive_input(None);
            assert!(futures::poll!(&mut abandoned).is_pending());
            tokio::task::yield_now().await;
            drop(abandoned);
            tokio::task::yield_now().await;
            fixture.send("first").await;
            assert_eq!(received(host.receive_input(None).await), "first");
            assert_eq!(
                host.receive_input(Some(Duration::from_millis(5))).await,
                ToolInvocationInputResolution::TimedOut
            );
            // The wait that timed out took nothing either.
            fixture.send("second").await;
            assert_eq!(received(host.receive_input(Some(PROMPT)).await), "second");
        })
        .await;
    drop(fixture);
}

#[tokio::test]
async fn a_pending_input_wait_delays_no_other_answer() {
    let fixture = Fixture::new();
    fixture
        .serving(async |host| {
            let mut input = host.receive_input(None);
            assert!(futures::poll!(&mut input).is_pending());
            let written = host
                .write_artifact(Artifact {
                    artifact_id: "artifact".to_owned(),
                    content_type: "text/plain".to_owned(),
                    content: vec![0; 5],
                    metadata: serde_json::Value::Null,
                    part: None,
                })
                .await;
            assert!(!matches!(written, ToolArtifactWriteResolution::Cancelled));
            fixture.send("late").await;
            assert_eq!(received(input.await), "late");
        })
        .await;
    drop(fixture);
}

#[tokio::test]
async fn a_cancelled_turn_ends_every_wait() {
    let fixture = Fixture::new();
    fixture
        .serving(async |host| {
            let mut input = host.receive_input(None);
            assert!(futures::poll!(&mut input).is_pending());
            fixture.cancel_state.cancel().await;
            assert_eq!(input.await, ToolInvocationInputResolution::Cancelled);
            assert_eq!(
                host.exchange(question()).await,
                ToolExchangeResolution::Cancelled
            );
        })
        .await;
    drop(fixture);
}

fn question() -> Exchange {
    Exchange {
        exchange_id: "exchange".to_owned(),
        producer_id: "test".to_owned(),
        schema: "test".to_owned(),
        schema_version: 1,
        payload: serde_json::Value::Null,
        response_policy: ResponsePolicy::Required,
    }
}

#[tokio::test]
async fn a_host_whose_loop_ended_cancels_its_calls() {
    let (host, calls) = tool_host();
    let mut waiting = host.receive_input(None);
    assert!(futures::poll!(&mut waiting).is_pending());
    drop(calls);
    assert_eq!(waiting.await, ToolInvocationInputResolution::Cancelled);
    assert_eq!(
        host.exchange(question()).await,
        ToolExchangeResolution::Cancelled
    );
}

#[tokio::test]
async fn a_tool_reaches_no_service_of_a_command() {
    use bcode_plugin_sdk::session_derivation::contract::{self, client};
    let fixture = Fixture::new();
    let snapshot = NestedCall::new::<client::SnapshotEndpoint>(&client::SnapshotRequest {
        request: contract::SnapshotRequest {
            session_id: SessionId::new().into(),
        },
    })
    .expect("request encodes");
    let outcome = fixture
        .serving(async |host| host.call_service(snapshot).await)
        .await;
    assert_eq!(outcome, ServiceOutcome::Unsupported);
    drop(fixture);
}

#[tokio::test]
async fn a_cancelled_turn_ends_a_tools_judgement() {
    use bcode_model::judgement::{self, application_contract::client};
    let fixture = Fixture::new();
    let judge = || {
        NestedCall::new::<client::OptionalJudgeEndpoint>(&client::OptionalJudgeRequest {
            request: judgement::OptionalRequest {
                feature: judgement::Feature::Recommendations,
                selection: None,
                route: judgement::OptionalRoute::Judgement,
                request: judgement::Request {
                    model_id: "auto".to_owned(),
                    state: judgement::State::Text("bounded".to_owned()),
                    questions: std::collections::BTreeMap::new(),
                },
            }
            .into(),
        })
        .expect("request encodes")
    };
    fixture
        .serving(async |host| {
            let judged = host.call_service(judge()).await;
            assert!(matches!(judged, ServiceOutcome::Responded { .. }));
            fixture.cancel_state.cancel().await;
            assert_eq!(host.call_service(judge()).await, ServiceOutcome::Cancelled);
        })
        .await;
    drop(fixture);
}

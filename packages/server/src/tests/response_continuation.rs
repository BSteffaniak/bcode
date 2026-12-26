//! Whole turns against a provider that continues stored responses and, like the APIs that do,
//! refuses a continuation that leaves a call of the stored response unanswered.
use super::*;
use crate::test_model_provider::{TurnEvents, TurnFixture, bundled};
use bcode_model::{ProviderOutputEvent, RunTurnResponse};
use bmux_plugin_sdk::author::{self, Call};
use std::collections::VecDeque;

/// One session's side of the conversation, as the provider sees it.
#[derive(Default)]
struct Conversation {
    /// Calls each coming response makes; a response without calls ends the turn.
    rounds: VecDeque<Vec<bcode_model::ToolCall>>,
    /// Calls of every stored response, by response id.
    responses: BTreeMap<String, BTreeSet<String>>,
    requests: Vec<ModelTurnRequest>,
}

static CONVERSATIONS: std::sync::Mutex<BTreeMap<SessionId, Conversation>> =
    std::sync::Mutex::new(BTreeMap::new());

fn with_conversation<T>(session: SessionId, act: impl FnOnce(&mut Conversation) -> T) -> T {
    act(CONVERSATIONS.lock().unwrap().entry(session).or_default())
}

#[derive(Default)]
struct ContinuingProvider;

impl TurnFixture for ContinuingProvider {
    const MANIFEST: &'static str = "id='bcode.fake-provider'\nname='Continuation fixture'\nversion='0.0.1'\n[[services]]\ninterface_id='model-provider/v1'\nname='Fixture model provider'\n[runtime]\ntype='native'\nabi_version=5\nlibrary='unused.dylib'\n";

    fn adjust_models(list: &mut bcode_model::ModelList) {
        for model in &mut list.models {
            model.cache.capabilities =
                bcode_model::sorted_set([bcode_model::ModelCacheCapability::PreviousResponseId]);
        }
    }

    async fn run_turn(
        &self,
        _: &bcode_fake_provider_plugin::FakeProviderPlugin,
        _: &Call,
        request: ModelTurnRequest,
        events: TurnEvents,
        _: bmux_plugin_sdk::ServiceCancellation,
    ) -> author::Result<RunTurnResponse> {
        let (emitted, stop_reason) = with_conversation(request.session_id.into(), |conversation| {
            respond(conversation, request)
        });
        for event in emitted {
            events.emit(event).await.unwrap();
        }
        Ok(RunTurnResponse::stopped(stop_reason))
    }
}

fn respond(
    conversation: &mut Conversation,
    request: ModelTurnRequest,
) -> (Vec<ProviderTurnEvent>, bcode_model::StopReason) {
    let unanswered = request
        .conversation_reuse
        .previous_provider_response_id
        .as_ref()
        .is_some_and(|id| {
            let answered = answered_calls(new_messages(&request));
            !conversation.responses[id].is_subset(&answered)
        });
    conversation.requests.push(request);
    if unanswered {
        let error = bcode_model::ProviderError {
            code: "http_400".into(),
            category: bcode_model::ProviderErrorCategory::InvalidRequest,
            message: "No tool output found for function call.".into(),
            retryable: false,
            provider_message: None,
            failure: None,
            request_id: None,
            diagnostic_context: BTreeMap::new(),
            sources: Vec::new(),
            retry: None,
        };
        return (
            vec![ProviderTurnEvent::Error { error }],
            bcode_model::StopReason::Error,
        );
    }
    let calls = conversation.rounds.pop_front().unwrap_or_default();
    let response_id = format!("resp_{}", conversation.requests.len());
    conversation.responses.insert(
        response_id.clone(),
        calls.iter().map(|call| call.id.clone()).collect(),
    );
    let stop_reason = if calls.is_empty() {
        bcode_model::StopReason::EndTurn
    } else {
        bcode_model::StopReason::ToolCall
    };
    // Bundled providers number their output through the provider runtime.
    let mut output = vec![ProviderOutputEvent::TextDelta {
        text: if calls.is_empty() { "done" } else { "looking" }.into(),
    }];
    for call in calls {
        output.push(ProviderOutputEvent::ToolCallStarted {
            call_id: call.id.clone(),
            name: call.name.clone(),
        });
        output.push(ProviderOutputEvent::ToolCallFinished { call });
    }
    let mut events = (0..)
        .zip(output)
        .map(|(position, event)| ProviderTurnEvent::Output { position, event })
        .collect::<Vec<_>>();
    events.push(ProviderTurnEvent::ProviderMetadata {
        metadata: bcode_model::ProviderMetadata {
            key: "provider_response_id".into(),
            value: response_id,
        },
    });
    events.push(ProviderTurnEvent::TurnFinished { stop_reason });
    (events, stop_reason)
}

/// The messages a continued request adds to the response it continues.
fn new_messages(request: &ModelTurnRequest) -> &[ModelMessage] {
    let start = request
        .conversation_reuse
        .new_messages_start_index
        .expect("a continued request says where its new messages start");
    &request.messages[usize::try_from(start).unwrap()..]
}

fn answered_calls(messages: &[ModelMessage]) -> BTreeSet<String> {
    messages
        .iter()
        .flat_map(|message| CanonicalMessage::from(message).answered_calls)
        .collect()
}

fn message_text(message: &ModelMessage) -> &str {
    match &message.content[0] {
        ContentBlock::Text { text } => text,
        other => panic!("expected text, got {other:?}"),
    }
}

/// A server whose models continue stored responses, without tools or with the filesystem ones.
pub fn continuing_state(sessions: SessionManager) -> ServerState {
    let plugins = load_test_plugins(
        &bcode_plugin::PluginSelection {
            mode: bcode_plugin::PluginSelectionMode::Explicit,
            enabled: BTreeSet::from(["bcode.fake-provider".into(), "bcode.filesystem".into()]),
            disabled: BTreeSet::new(),
        },
        &[
            bundled::<ContinuingProvider>(),
            shared_test_plugin(
                include_str!("../../../../plugins/filesystem-plugin/bcode-plugin.toml"),
                bcode_filesystem_plugin::plugin_definition,
            ),
        ],
    )
    .unwrap();
    let mut state = test_server_state_with_plugins(sessions, plugins);
    judgement_quality::configure_normal_turn(&mut state);
    state
}

struct Fixture {
    state: Arc<ServerState>,
    session: SessionId,
    root: tempfile::TempDir,
}

impl Fixture {
    async fn new(configure: impl FnOnce(&mut ServerState)) -> Self {
        let root = tempfile::tempdir().unwrap();
        let mut state = continuing_state(SessionManager::default());
        configure(&mut state);
        let state = Arc::new(state);
        let session = judgement_quality::create_capture_session(&state, root.path()).await;
        Self {
            state,
            session,
            root,
        }
    }

    fn known_call(&self, id: &str) -> bcode_model::ToolCall {
        bcode_model::ToolCall {
            id: id.into(),
            name: "filesystem.list".into(),
            arguments: serde_json::json!({"path": self.root.path(), "max_entries": 10}),
        }
    }

    /// Run one turn in which the provider makes the calls of `rounds`.
    async fn turn(
        &self,
        text: &str,
        rounds: Vec<Vec<bcode_model::ToolCall>>,
        execution: bcode_session_models::TurnExecutionOptions,
    ) -> (ModelTurnCompletion, Vec<ModelTurnRequest>) {
        let before = with_conversation(self.session, |conversation| {
            conversation.rounds = rounds.into();
            conversation.requests.len()
        });
        let completion = Box::pin(judgement_quality::run_capture_turn_with_execution(
            &self.state,
            self.session,
            text.into(),
            execution,
        ))
        .await;
        let requests = with_conversation(self.session, |conversation| {
            conversation.requests[before..].to_vec()
        });
        (completion, requests)
    }
}

#[tokio::test]
async fn a_call_that_fails_in_preparation_is_answered_next_to_its_sibling() {
    let fixture = Box::pin(Fixture::new(|_| {})).await;
    let unknown = bcode_model::ToolCall {
        id: "unknown".into(),
        name: "future.unknown".into(),
        arguments: serde_json::json!({}),
    };
    let rejected = bcode_model::ToolCall {
        id: "rejected".into(),
        name: "filesystem.list".into(),
        arguments: serde_json::json!(["not", "an", "object"]),
    };
    let (completion, requests) = fixture
        .turn(
            "look around",
            vec![vec![unknown, fixture.known_call("known"), rejected]],
            bcode_session_models::TurnExecutionOptions::default(),
        )
        .await;
    assert_eq!(
        completion.outcome,
        ModelTurnOutcome::Completed,
        "{completion:?}"
    );
    let [_, continued] = &requests[..] else {
        panic!("expected two requests, got {}", requests.len());
    };
    assert_eq!(
        continued
            .conversation_reuse
            .previous_provider_response_id
            .as_deref(),
        Some("resp_1")
    );
    let results = new_messages(continued)
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::ToolResult { result } => Some((result.call_id.as_str(), result.is_error)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        results,
        [("unknown", true), ("known", false), ("rejected", true)]
    );
    // Providers without stored responses see every call and its result as well.
    let called = continued
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::ToolCall { call } => Some(call.id.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(called, ["unknown", "known", "rejected"]);

    let (completion, requests) = fixture
        .turn(
            "and again",
            Vec::new(),
            bcode_session_models::TurnExecutionOptions::default(),
        )
        .await;
    drop(fixture);
    assert_eq!(completion.outcome, ModelTurnOutcome::Completed);
    assert_eq!(
        requests[0]
            .conversation_reuse
            .previous_provider_response_id
            .as_deref(),
        Some("resp_2")
    );
    assert_eq!(message_text(&new_messages(&requests[0])[0]), "and again");
}

#[tokio::test]
async fn calls_the_round_limit_left_unanswered_are_not_continued() {
    let fixture = Box::pin(Fixture::new(|state| {
        state.startup_config.model.max_tool_rounds = Some(1);
    }))
    .await;
    let (completion, requests) = fixture
        .turn(
            "look around",
            vec![
                vec![fixture.known_call("first")],
                vec![fixture.known_call("beyond-the-limit")],
            ],
            bcode_session_models::TurnExecutionOptions::default(),
        )
        .await;
    assert_eq!(completion.outcome, ModelTurnOutcome::ToolRoundLimitReached);
    assert_eq!(requests.len(), 2);

    // The stored response holds a call that never ran, so the whole history is sent.
    let (completion, requests) = fixture
        .turn(
            "go on",
            vec![vec![fixture.known_call("second")]],
            bcode_session_models::TurnExecutionOptions::default(),
        )
        .await;
    drop(fixture);
    assert_eq!(
        completion.outcome,
        ModelTurnOutcome::Completed,
        "{completion:?}"
    );
    let [full, continued] = &requests[..] else {
        panic!("expected two requests, got {}", requests.len());
    };
    assert_eq!(full.conversation_reuse.previous_provider_response_id, None);
    assert_eq!(full.conversation_reuse.new_messages_start_index, None);
    assert!(answered_calls(&full.messages).contains("first"));

    // From there on the conversation is continued again.
    assert_eq!(
        continued
            .conversation_reuse
            .previous_provider_response_id
            .as_deref(),
        Some("resp_3")
    );
    assert_eq!(
        answered_calls(&new_messages(continued)[..1]),
        BTreeSet::from(["second".to_owned()])
    );
}

#[tokio::test]
async fn supplemental_evidence_does_not_move_the_first_new_message() {
    let fixture = Box::pin(Fixture::new(|_| {})).await;
    let append = |kind| fixture.state.sessions.append_event(fixture.session, kind);
    let evidence = append(SessionEventKind::AssistantMessage {
        text: "historical parser evidence".into(),
    })
    .await
    .unwrap();
    append(SessionEventKind::ContextCompacted {
        summary: "Earlier work".into(),
        compacted_through_sequence: evidence.sequence,
    })
    .await
    .unwrap();
    let execution = bcode_session_models::TurnExecutionOptions {
        historical_context: vec![bcode_session_models::HistoricalContextReference {
            session_id: fixture.session,
            sequence: evidence.sequence,
        }],
        ..Default::default()
    };
    let is_evidence =
        |message: &ModelMessage| message_text(message).contains("historical parser evidence");

    // Evidence stands before the task, in the part the stored response covers.
    let (completion, requests) = fixture
        .turn(
            "explain the parser",
            vec![
                vec![fixture.known_call("a"), fixture.known_call("b")],
                vec![fixture.known_call("c")],
            ],
            execution.clone(),
        )
        .await;
    assert_eq!(
        completion.outcome,
        ModelTurnOutcome::Completed,
        "{completion:?}"
    );
    assert_eq!(requests.len(), 3);
    for (request, first_new_call) in requests[1..].iter().zip(["a", "c"]) {
        let new = new_messages(request);
        let covered = &request.messages[..request.messages.len() - new.len()];
        assert!(
            covered
                .iter()
                .filter(|message| message.role == MessageRole::User)
                .any(is_evidence)
        );
        assert!(answered_calls(&new[..1]).contains(first_new_call));
    }

    // In a new turn it stands before the new task and is new itself.
    let (completion, requests) = fixture.turn("and the lexer", Vec::new(), execution).await;
    drop(fixture);
    assert_eq!(completion.outcome, ModelTurnOutcome::Completed);
    let new = new_messages(&requests[0]);
    assert!(is_evidence(&new[0]));
    assert_eq!(message_text(&new[1]), "and the lexer");
}

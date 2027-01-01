//! A conversation whose agent starts slowly: what happens in which order, on a simulated clock.

use super::{BcodeRuntimeMessage, BcodeRuntimeModel};
use crate::agent_start::{AgentStart, ChosenAgent, StartedAgent};
use crate::between_views::{BetweenViews, LeftBehind};
use crate::chat_loop::{ChatLoopState, TuiRuntimeSettings};
use crate::effects::{
    ComposerReceipt, SubmitMessageRequest, SubmitMessageResult, TuiEffect, TuiEffectResult,
};
use crate::managed_progress_tests::GENERATION;
use crate::pending_submission::PendingSubmissionState;
use crate::session_flow::{ActiveChat, AgentCatalog, ChatSessionAttachment};
use bcode_session_models::{SessionEvent, SessionEventKind, SessionId};
use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_tui::event::Event;
use bmux_tui::geometry::Rect;
use bmux_tui::terminal::Terminal;
use bmux_tui_runtime::{Program as _, RuntimeEvent};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const SLOW: Duration = Duration::from_secs(5);

/// The terminal, readable while the root draws on it.
#[derive(Clone, Default)]
struct Screen(Arc<Mutex<Vec<u8>>>);

impl Screen {
    fn shows(&self, text: &str) -> bool {
        String::from_utf8_lossy(&self.0.lock().unwrap()).contains(text)
    }

    /// Expect `text` within `limit` on the simulated clock. Frames are written by a thread of
    /// their own, which gets real time for every simulated millisecond.
    async fn expect(&self, text: &str, limit: Duration) {
        let begun = tokio::time::Instant::now();
        while !self.shows(text) {
            assert!(
                begun.elapsed() < limit,
                "{text:?} is not shown: {:?}",
                String::from_utf8_lossy(&self.0.lock().unwrap())
            );
            std::thread::sleep(Duration::from_millis(10));
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
}

impl std::io::Write for Screen {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn chat(session_id: Option<SessionId>) -> ActiveChat {
    let (event_sender, event_receiver) = crate::history_flow::session_stream_channel();
    ActiveChat {
        app: crate::app::BmuxApp::new_with_history(session_id, &[], &[]),
        agents: AgentCatalog::default(),
        attachment: session_id.map_or(ChatSessionAttachment::Draft, |session_id| {
            ChatSessionAttachment::Attached { session_id }
        }),
        event_sender,
        event_receiver,
        event_task: None,
        opening_session_progress: None,
        pending_effects: crate::effects::TuiEffectQueue::default(),
    }
}

fn chosen() -> ChosenAgent {
    ChosenAgent {
        label: "Example".into(),
        model: "Large".into(),
    }
}

/// The conversation of "Example", with no daemon behind it.
fn starting(start: Option<AgentStart>) -> BcodeRuntimeModel {
    let mut chat = chat(None);
    chat.app.begin_agent_start(chosen());
    let settings = TuiRuntimeSettings::bootstrap(std::path::PathBuf::from("."), &[]);
    chat.app
        .set_effective_keymap(settings.keymap().shared_registry());
    let mut state = ChatLoopState::new_access(None, None, None, false);
    state.agent_start = start;
    BcodeRuntimeModel::new(chat, settings, state)
}

/// A keyboard whose last keys are read at the very moment at which the reading stops.
#[derive(Clone)]
struct Keyboard {
    root: bmux_tui_runtime::RuntimeHandle<BcodeRuntimeMessage>,
    last: Arc<Mutex<Vec<Event>>>,
}

impl Keyboard {
    fn new(root: &bmux_tui_runtime::RuntimeHandle<BcodeRuntimeMessage>, last: Vec<Event>) -> Self {
        Self {
            root: root.clone(),
            last: Arc::new(Mutex::new(last)),
        }
    }
}

impl super::TerminalReader for Keyboard {
    async fn finish(&mut self) {
        let last = std::mem::take(&mut *self.last.lock().unwrap());
        for event in last {
            let _ = self.root.send_terminal(event).await;
        }
    }

    async fn shutdown(&mut self) {}
}

/// The start for which `model` waits ended so.
fn settled(
    model: &BcodeRuntimeModel,
    outcome: Result<StartedAgent, String>,
) -> BcodeRuntimeMessage {
    let start = model.chat.app.starting_agent().expect("it starts").start;
    BcodeRuntimeMessage::AgentStartSettled { start, outcome }
}

fn enter() -> Event {
    Event::Key(KeyStroke::simple(KeyCode::Enter))
}

fn send(model: &mut BcodeRuntimeModel, text: &str) {
    model
        .update(RuntimeEvent::Terminal(Event::Paste(text.into())))
        .unwrap();
    model.update(RuntimeEvent::Terminal(enter())).unwrap();
}

fn waiting(model: &BcodeRuntimeModel) -> Vec<String> {
    model
        .chat
        .app
        .pending_submissions()
        .iter()
        .filter(|row| row.state() == PendingSubmissionState::Waiting)
        .map(|row| row.text().to_owned())
        .collect()
}

/// Submissions that the conversation asks to be sent.
fn submissions(chat: &mut ActiveChat) -> Vec<String> {
    chat.pending_effects
        .drain_runtime()
        .0
        .into_iter()
        .filter_map(|entry| match entry.effect {
            TuiEffect::SubmitMessage { request } => Some(request.message),
            _ => None,
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn writing_goes_on_while_a_slow_agent_starts_and_goes_along_when_it_is_ready() {
    let begun = tokio::time::Instant::now();
    let started = StartedAgent {
        session_id: SessionId::new(),
        target: None,
    };
    let ready = Arc::new(Mutex::new(false));
    let start = AgentStart::begin("Example".into(), "Large".into(), {
        let (started, ready) = (started.clone(), Arc::clone(&ready));
        async move {
            tokio::time::sleep(SLOW).await;
            *ready.lock().unwrap() = true;
            Ok(started)
        }
    });
    let screen = Screen::default();
    let mut writer = screen.clone();
    let mut terminal = Terminal::new(&mut writer, Rect::new(0, 0, 100, 30));
    let (gate, (runtime, handle)) = {
        let model = starting(Some(start));
        let gate = Arc::clone(&model.loop_state.input_gate);
        (gate, super::runtime(&mut terminal, model))
    };

    let keys = handle.clone();
    let user = async {
        keys.send_terminal(Event::Paste("firstmessage".into()))
            .await
            .unwrap();
        keys.send_terminal(enter()).await.unwrap();
        let limit = Duration::from_millis(300);
        screen.expect("firstmessage", limit).await;
        screen.expect("sent when the agent is ready", limit).await;
        assert!(!*ready.lock().unwrap(), "the agent is still starting");
        keys.send_terminal(Event::Paste("secondmessage".into()))
            .await
            .unwrap();
        keys.send_terminal(enter()).await.unwrap();
        std::future::pending::<()>().await;
    };
    // The last keys are read at the very moment at which reading stops.
    let last = "notyetsent".repeat(5);
    let typed = last
        .chars()
        .map(|key| Event::Key(KeyStroke::simple(KeyCode::Char(key))));
    let reader = Keyboard::new(&handle, typed.collect());
    let read = || reader.clone();
    let run = super::run_with_input(Box::pin(runtime.run()), &handle, &gate, read);
    let output = tokio::select! {
        output = run => output,
        () = user => unreachable!("the user waits"),
    };
    assert!(begun.elapsed() >= SLOW);
    let mut model = output.unwrap_or_else(|_| panic!("the root ends")).program;
    assert_eq!(model.loop_state.handed_over, Some(started));
    assert_eq!(waiting(&model), ["firstmessage", "secondmessage"]);
    assert_eq!(model.chat.app.composer().text(), last);
    assert_eq!(submissions(&mut model.chat), [] as [&str; 0]);
    drop(model);
}

#[tokio::test]
async fn a_failed_start_tells_why_keeps_the_text_and_asks_for_another_model() {
    let mut model = starting(None);
    send(&mut model, "first");
    send(&mut model, "second");
    model
        .update(RuntimeEvent::Terminal(Event::Paste("third".into())))
        .unwrap();
    model
        .update(RuntimeEvent::Message(settled(
            &model,
            Err("the program is missing".into()),
        )))
        .unwrap();
    assert!(model.chat.app.status().contains("the program is missing"));
    assert_eq!(waiting(&model), [] as [&str; 0]);
    assert_eq!(model.chat.app.composer().text(), "first\n\nsecond\n\nthird");
    // Sending now must not reach Bcode's own agent: a model is chosen first.
    model.update(RuntimeEvent::Terminal(enter())).unwrap();
    assert!(model.loop_state.has_model_picker());
    assert_eq!(model.chat.app.composer().text(), "first\n\nsecond\n\nthird");
    assert_eq!(submissions(&mut model.chat), [] as [&str; 0]);
    drop(model);
}

#[tokio::test]
async fn a_waiting_message_can_be_taken_back_and_holds_the_conversation() {
    let mut model = starting(None);
    send(&mut model, "first");
    send(&mut model, "second");
    crate::session_flow::switch_to_draft_session(&mut model.chat);
    assert_eq!(waiting(&model), ["first", "second"], "nothing is lost");
    assert!(model.chat.app.withdraw_waiting_message(true));
    assert_eq!(model.chat.app.composer().text(), "second");
    assert!(model.chat.app.withdraw_waiting_message(false));
    assert!(!model.chat.app.withdraw_waiting_message(false));
    crate::session_flow::switch_to_draft_session(&mut model.chat);
    assert_eq!(model.chat.app.starting_agent(), None);
    drop(model);
}

#[tokio::test]
async fn commands_for_the_agent_wait_in_the_composer() {
    let mut model = starting(None);
    send(&mut model, "/skills");
    assert_eq!(model.chat.app.composer().text(), "/skills");
    assert_eq!(waiting(&model), [] as [&str; 0]);
    drop(model);
}

/// The conversation of an agent that ended and is resumed by `start`. Its history is on the screen,
/// or could not be read; before one of both it does not go over to the agent.
async fn resuming(start: AgentStart, is_readable: bool) -> BcodeRuntimeModel {
    let owner = SessionId::new();
    let mut chat = chat(Some(owner));
    chat.app.set_managed_execution(owner);
    let settings = TuiRuntimeSettings::bootstrap(std::path::PathBuf::from("."), &[]);
    chat.app
        .set_effective_keymap(settings.keymap().shared_registry());
    chat.event_task = Some(tokio::spawn(std::future::pending()));
    let state = ChatLoopState::new_access(None, None, None, false);
    let mut model = BcodeRuntimeModel::new(chat, settings, state);
    model.chat.app.begin_agent_resume();
    model.loop_state.agent_start = Some(start);
    read_history(&mut model, owner, is_readable).await;
    model
}

/// The history of `owner` is read, or cannot be.
async fn read_history(model: &mut BcodeRuntimeModel, owner: SessionId, is_readable: bool) {
    let _ = model.flush_transcript();
    assert!(!model.transcript_host_for_test().history_is_settled());
    let load = model.chat.pending_effects.queued_transcript_v2_history()[0];
    let events = vec![SessionEvent {
        schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
        sequence: 1,
        timestamp_ms: 1,
        session_id: owner,
        provenance: None,
        kind: SessionEventKind::UserMessage {
            client_id: bcode_session_models::ClientId::new(),
            text: "saidbefore".to_owned(),
            admission: bcode_session_models::TurnAdmissionMetadata::default(),
        },
    }];
    let page = bcode_session_models::SessionHistoryPage {
        session_id: owner,
        events,
        compatibility_issues: Vec::new(),
        next_cursor: None,
        has_more: false,
    };
    let result = crate::transcript_v2_host::effects::load_history(load, |_| {
        std::future::ready(if is_readable {
            Ok(page.clone())
        } else {
            Err(bcode_client::ClientError::UnexpectedResponse)
        })
    })
    .await;
    let loaded = TuiEffectResult::TranscriptV2HistoryLoaded { load, result };
    model
        .update(RuntimeEvent::Message(BcodeRuntimeMessage::EffectCompleted(
            Box::new(loaded),
        )))
        .unwrap();
    assert!(model.transcript_host_for_test().history_is_settled());
}

/// The history of an ended agent is shown at once, so that keys pressed there must count.
#[tokio::test(start_paused = true)]
async fn what_is_written_while_an_ended_agent_resumes_goes_along() {
    for outcome in [
        Ok(StartedAgent {
            session_id: SessionId::new(),
            target: None,
        }),
        Err("The agent is not signed in.".to_owned()),
    ] {
        let start = AgentStart::begin("Example".into(), "Large".into(), {
            let outcome = outcome.clone();
            async move {
                tokio::time::sleep(SLOW).await;
                outcome
            }
        });
        let screen = Screen::default();
        let mut writer = screen.clone();
        let mut terminal = Terminal::new(&mut writer, Rect::new(0, 0, 100, 30));
        let (gate, (runtime, handle)) = {
            let model = Box::pin(resuming(start, true)).await;
            // The conversation was not on the screen yet.
            let typed = &model.loop_state.typed_ahead;
            typed.push(Event::Paste("typedbefore".into()));
            typed.push(enter());
            let gate = Arc::clone(&model.loop_state.input_gate);
            (gate, super::runtime(&mut terminal, model))
        };
        let keys = handle.clone();
        let user = async {
            let limit = Duration::from_millis(300);
            screen.expect("typedbefore", limit).await;
            keys.send_terminal(Event::Paste("goonplease".into()))
                .await
                .unwrap();
            keys.send_terminal(enter()).await.unwrap();
            screen.expect("saidbefore", limit).await;
            screen.expect("goonplease", limit).await;
            std::future::pending::<()>().await;
        };
        let reader = Keyboard::new(&handle, vec![Event::Paste("lastkeys".into())]);
        let read = || reader.clone();
        let run = super::run_with_input(Box::pin(runtime.run()), &handle, &gate, read);
        let output = tokio::select! {
            output = run => output,
            () = user => unreachable!("the user waits"),
        };
        let mut model = output.unwrap_or_else(|_| panic!("the root ends")).program;
        assert_eq!(model.loop_state.handed_over, outcome.clone().ok());
        assert_eq!(model.loop_state.resume_ended, outcome.err());
        assert_eq!(waiting(&model), ["typedbefore", "goonplease"]);
        assert_eq!(model.chat.app.composer().text(), "lastkeys");
        assert_eq!(submissions(&mut model.chat), [] as [&str; 0]);
        drop(model);
    }
}

#[tokio::test]
async fn a_history_that_cannot_be_read_does_not_hold_the_resumed_agent_back() {
    let resumed = StartedAgent {
        session_id: SessionId::new(),
        target: None,
    };
    let start = AgentStart::begin("Example".into(), "Large".into(), {
        std::future::ready(Ok(resumed.clone()))
    });
    let screen = Screen::default();
    let mut writer = screen.clone();
    let mut terminal = Terminal::new(&mut writer, Rect::new(0, 0, 100, 30));
    let (gate, (runtime, handle)) = {
        let model = Box::pin(resuming(start, false)).await;
        let gate = Arc::clone(&model.loop_state.input_gate);
        (gate, super::runtime(&mut terminal, model))
    };
    handle
        .send_terminal(Event::Paste("go on".into()))
        .await
        .unwrap();
    let reader = Keyboard::new(&handle, Vec::new());
    let run = super::run_with_input(Box::pin(runtime.run()), &handle, &gate, || reader.clone());
    let output = tokio::time::timeout(SLOW, run).await.expect("it goes over");
    let model = output.unwrap_or_else(|_| panic!("the root ends")).program;
    assert_eq!(model.loop_state.handed_over, Some(resumed));
    drop(model);
}

/// Another window may be resuming the agent of a session that opens here as an ordinary one.
#[tokio::test]
async fn a_session_whose_agent_is_gone_asks_for_a_model_and_keeps_the_text() {
    let mut model = {
        let settings = TuiRuntimeSettings::bootstrap(std::path::PathBuf::from("."), &[]);
        let mut chat = chat(Some(SessionId::new()));
        chat.app
            .set_effective_keymap(settings.keymap().shared_registry());
        chat.app.begin_agent_start(chosen());
        let state = ChatLoopState::new_access(None, None, None, false);
        BcodeRuntimeModel::new(chat, settings, state)
    };
    // While that is not known yet, a message waits.
    send(&mut model, "first");
    assert_eq!(waiting(&model), ["first"]);
    model
        .update(RuntimeEvent::Message(settled(
            &model,
            Err("it could not go on".into()),
        )))
        .unwrap();
    assert!(model.chat.app.agent_is_gone());
    assert_eq!(waiting(&model), [] as [&str; 0]);
    assert_eq!(model.chat.app.composer().text(), "first");
    model.update(RuntimeEvent::Terminal(enter())).unwrap();
    assert!(model.loop_state.has_model_picker());
    assert_eq!(model.chat.app.composer().text(), "first");
    assert_eq!(submissions(&mut model.chat), [] as [&str; 0]);
    drop(model);
}

/// The conversation of a started agent, over to which `texts` were handed.
fn started(texts: &[&str]) -> BcodeRuntimeModel {
    let owner = SessionId::new();
    let mut chat = chat(Some(owner));
    chat.app.set_managed_execution(owner);
    for text in texts {
        chat.app.hold_message((*text).into());
    }
    let settings = TuiRuntimeSettings::bootstrap(std::path::PathBuf::from("."), &[]);
    chat.app
        .set_effective_keymap(settings.keymap().shared_registry());
    let state = ChatLoopState::new_access(None, None, None, false);
    // Its stream of events is open.
    chat.event_task = Some(tokio::spawn(std::future::pending()));
    let mut model = BcodeRuntimeModel::new(chat, settings, state);
    nothing_happens(&mut model);
    model
}

/// Let the conversation do what it does after every event.
fn nothing_happens(model: &mut BcodeRuntimeModel) {
    model
        .update(RuntimeEvent::Message(BcodeRuntimeMessage::Invalidations(
            Vec::new(),
        )))
        .unwrap();
}

/// The agent answers for the message on its way.
fn answer(
    model: &mut BcodeRuntimeModel,
    id: &bcode_session_models::SubmissionId,
    text: &str,
    kind: bcode_session_models::ExternalHarnessResponseKind,
) {
    let session_id = model.chat.attached_session_id().unwrap();
    let mut result = SubmitMessageResult::empty(session_id);
    result.receipt = Some(ComposerReceipt::Managed(Box::new(
        bcode_session_models::ExternalHarnessResponse {
            schema_version: bcode_harness_models::HARNESS_SCHEMA_VERSION,
            request_id: id.0.clone(),
            operation: bcode_harness_models::HarnessOperation::Submit,
            kind,
        },
    )));
    model
        .update(RuntimeEvent::Message(BcodeRuntimeMessage::EffectCompleted(
            Box::new(TuiEffectResult::SubmitMessage {
                submission_id: id.clone(),
                message: text.into(),
                result: Box::new(Ok(result)),
            }),
        )))
        .unwrap();
}

fn receipt(
    id: &bcode_session_models::SubmissionId,
    state: bcode_harness_models::HarnessDeliveryState,
) -> bcode_session_models::ExternalHarnessResponseKind {
    bcode_session_models::ExternalHarnessResponseKind::Receipt(
        bcode_harness_models::HarnessReceipt {
            submission_id: id.0.clone(),
            attempt_id: "attempt".into(),
            session_id: "session".into(),
            generation: 1,
            state,
            native_request_id: None,
        },
    )
}

const REFUSED: bcode_session_models::ExternalHarnessResponseKind =
    bcode_session_models::ExternalHarnessResponseKind::Failure(
        bcode_harness_models::HarnessFailure::Conflict,
    );

fn on_its_way(model: &BcodeRuntimeModel) -> bcode_session_models::SubmissionId {
    model.chat.app.staged_submission().unwrap().id().clone()
}

/// The record of the delivery reaches the conversation, which drops the row of the message.
fn claimed(model: &mut BcodeRuntimeModel, id: &bcode_session_models::SubmissionId, text: &str) {
    let session_id = model.chat.attached_session_id().unwrap();
    let event = crate::managed_progress_tests::delivery_claimed(session_id, &id.0, text);
    model.chat.app.absorb_session_event(&event);
    assert!(
        !model
            .chat
            .app
            .pending_submissions()
            .iter()
            .any(|row| row.id() == id)
    );
    nothing_happens(model);
}

#[tokio::test]
async fn waiting_messages_reach_the_agent_once_each_and_in_order() {
    use bcode_harness_models::HarnessDeliveryState::{Accepted, NativeAccepted};
    let mut model = started(&["one", "two", "three"]);
    assert_eq!(submissions(&mut model.chat), ["one"]);
    let first = on_its_way(&model);
    // What the agent recorded is no answer yet; it still may refuse.
    claimed(&mut model, &first, "one");
    assert_eq!(submissions(&mut model.chat), [] as [&str; 0]);
    answer(&mut model, &first, "one", receipt(&first, NativeAccepted));
    assert_eq!(submissions(&mut model.chat), ["two"]);
    // The agent works on the first, so its queue takes the second.
    let second = on_its_way(&model);
    answer(&mut model, &second, "two", receipt(&second, Accepted));
    assert_eq!(submissions(&mut model.chat), ["three"]);
    // One that is written now still goes behind the last of them.
    send(&mut model, "four");
    assert_eq!(submissions(&mut model.chat), [] as [&str; 0]);
    let third = on_its_way(&model);
    answer(&mut model, &third, "three", receipt(&third, Accepted));
    assert_eq!(submissions(&mut model.chat), ["four"]);
    drop(model);
}

#[tokio::test]
async fn a_refused_message_holds_back_the_later_ones_and_all_come_back() {
    // With the record of the delivery before the refusal, and without it.
    for recorded in [true, false] {
        let mut model = started(&["one", "two"]);
        assert_eq!(submissions(&mut model.chat), ["one"]);
        model
            .update(RuntimeEvent::Terminal(Event::Paste("three".into())))
            .unwrap();
        let first = on_its_way(&model);
        if recorded {
            claimed(&mut model, &first, "one");
        }
        answer(&mut model, &first, "one", REFUSED);
        assert_eq!(model.chat.app.composer().text(), "one\n\ntwo\n\nthree");
        assert!(model.chat.app.status().contains("back in the composer"));
        assert_eq!(model.chat.app.pending_submissions().len(), 0);
        nothing_happens(&mut model);
        assert_eq!(submissions(&mut model.chat), [] as [&str; 0]);
        // Nothing blocks another choice.
        crate::chat_loop::request_execution_picker(&mut model.chat, &mut model.loop_state);
        assert!(!model.chat.app.status().contains("being sent"));
        drop(model);
    }
}

#[tokio::test]
async fn an_uncertain_delivery_is_not_overtaken_and_blocks_nothing() {
    let mut model = started(&["one", "two"]);
    let first = on_its_way(&model);
    let state = bcode_harness_models::HarnessDeliveryState::Uncertain;
    submissions(&mut model.chat);
    answer(&mut model, &first, "one", receipt(&first, state));
    assert_eq!(submissions(&mut model.chat), [] as [&str; 0]);
    assert_eq!(model.chat.app.composer().text(), "two");
    assert!(!model.chat.app.has_waiting_messages());
    assert!(!model.chat.app.awaits_receipt());
    drop(model);
}

#[tokio::test]
async fn a_message_over_the_limit_of_open_requests_comes_back_and_blocks_nothing() {
    let mut model = started(&["one", "two"]);
    let session_id = model.chat.attached_session_id().unwrap();
    let mut request = model
        .chat
        .pending_effects
        .drain_runtime()
        .0
        .into_iter()
        .find_map(|entry| match entry.effect {
            TuiEffect::SubmitMessage { request } => Some(request),
            _ => None,
        })
        .unwrap();
    let id = request.submission_id.clone();
    let event = crate::managed_progress_tests::delivery_claimed(session_id, &id.0, "one");
    let bcode_session_models::SessionEventKind::ExternalHarnessOperation { operation } = event.kind
    else {
        panic!("expected a delivery");
    };
    let bcode_session_models::ExternalHarnessOperationRecord::DeliveryClaimed { request: prepared } =
        operation.record
    else {
        panic!("expected a claim");
    };
    for number in 0..128 {
        model
            .chat
            .app
            .managed_composer
            .requests
            .insert(format!("open-{number}"), prepared.clone());
    }
    request.managed = Some(prepared);
    let mut result = SubmitMessageResult::empty(session_id);
    result.prepared_request = Some(request);
    model
        .update(RuntimeEvent::Message(BcodeRuntimeMessage::EffectCompleted(
            Box::new(TuiEffectResult::SubmitMessage {
                submission_id: id,
                message: "one".into(),
                result: Box::new(Ok(result)),
            }),
        )))
        .unwrap();
    assert_eq!(submissions(&mut model.chat), [] as [&str; 0]);
    assert_eq!(model.chat.app.composer().text(), "one\n\ntwo");
    assert_eq!(model.chat.app.pending_submissions().len(), 0);
    crate::chat_loop::request_execution_picker(&mut model.chat, &mut model.loop_state);
    assert!(!model.chat.app.status().contains("being sent"));
    drop(model);
}

#[tokio::test]
async fn a_message_waits_until_the_agent_has_the_new_model() {
    use bcode_harness_models::HarnessServiceResponseKind as Kind;
    for accepted in [true, false] {
        let mut model = started(&[]);
        let setting = bcode_harness_models::HarnessSessionSetting::Model {
            model_id: "other".into(),
        };
        model.loop_state.set_managed_generation_for_test(1);
        crate::managed_flow::start_configure(
            &mut model.chat,
            &mut model.loop_state,
            setting.clone(),
        );
        send(&mut model, "one");
        nothing_happens(&mut model);
        assert_eq!(submissions(&mut model.chat), [] as [&str; 0]);
        assert_eq!(waiting(&model), ["one"]);
        let mutation_id = model
            .loop_state
            .managed_configure_in_flight
            .clone()
            .unwrap();
        crate::managed_flow::apply_configure_result(
            &mut model.chat,
            &mut model.loop_state,
            &mutation_id,
            &setting,
            &Ok(bcode_harness_models::HarnessServiceResponse {
                schema_version: bcode_harness_models::HARNESS_SCHEMA_VERSION,
                request_id: mutation_id.clone(),
                operation: bcode_harness_models::HarnessOperation::Configure,
                kind: if accepted {
                    Kind::Acknowledged {
                        mutation_id: mutation_id.clone(),
                    }
                } else {
                    Kind::Failure {
                        response: bcode_harness_models::HarnessFailure::InvalidRequest,
                    }
                },
            }),
        );
        nothing_happens(&mut model);
        if accepted {
            assert_eq!(submissions(&mut model.chat), ["one"]);
        } else {
            // Not to the old model either.
            assert_eq!(submissions(&mut model.chat), [] as [&str; 0]);
            assert_eq!(model.chat.app.composer().text(), "one");
        }
        drop(model);
    }
}

fn take_submission(model: &mut BcodeRuntimeModel) -> Box<SubmitMessageRequest> {
    model
        .chat
        .pending_effects
        .drain_runtime()
        .0
        .into_iter()
        .find_map(|entry| match entry.effect {
            TuiEffect::SubmitMessage { request } => Some(request),
            _ => None,
        })
        .unwrap()
}

/// Prepare the message on its way as the daemon would, with `before` ahead of what the user wrote.
fn prepared(model: &mut BcodeRuntimeModel, before: &str) -> SubmitMessageRequest {
    let session_id = model.chat.attached_session_id().unwrap();
    let mut request = take_submission(model);
    let text = format!("{before}{}", request.message);
    let id = request.submission_id.clone();
    let event = crate::managed_progress_tests::delivery_claimed(session_id, &id.0, &text);
    let bcode_session_models::SessionEventKind::ExternalHarnessOperation { operation } = event.kind
    else {
        panic!("expected a delivery");
    };
    let bcode_session_models::ExternalHarnessOperationRecord::DeliveryClaimed {
        request: mut managed,
    } = operation.record
    else {
        panic!("expected a claim");
    };
    if let bcode_session_models::ExternalHarnessRequestKind::Submit { submission, .. } =
        &mut managed.kind
    {
        submission.attempt_id.clone_from(&request.attempt_id);
    }
    request.managed = Some(managed);
    *request
}

fn settle(
    model: &mut BcodeRuntimeModel,
    id: &bcode_session_models::SubmissionId,
    message: &str,
    result: Result<SubmitMessageResult, bcode_client::ClientError>,
) {
    model
        .update(RuntimeEvent::Message(BcodeRuntimeMessage::EffectCompleted(
            Box::new(TuiEffectResult::SubmitMessage {
                submission_id: id.clone(),
                message: message.into(),
                result: Box::new(result),
            }),
        )))
        .unwrap();
}

/// The request reached the root; it dispatches it.
fn dispatch(model: &mut BcodeRuntimeModel, request: SubmitMessageRequest) {
    let id = request.submission_id.clone();
    let message = request.message.clone();
    let mut result = SubmitMessageResult::empty(request.session_id.unwrap());
    result.prepared_request = Some(Box::new(request));
    settle(model, &id, &message, Ok(result));
}

const NOTHING: [&str; 0] = [];

#[tokio::test]
async fn messages_to_a_running_agent_go_out_one_after_the_other() {
    use bcode_harness_models::HarnessDeliveryState::{Accepted, NativeAccepted};
    let mut model = started(&[]);
    for text in ["one", "two", "three"] {
        send(&mut model, text);
    }
    assert_eq!(submissions(&mut model.chat), ["one"]);
    assert_eq!(waiting(&model), ["two", "three"]);
    let first = on_its_way(&model);
    claimed(&mut model, &first, "one");
    assert_eq!(submissions(&mut model.chat), NOTHING);
    answer(&mut model, &first, "one", receipt(&first, NativeAccepted));
    assert_eq!(submissions(&mut model.chat), ["two"]);
    let second = on_its_way(&model);
    answer(&mut model, &second, "two", receipt(&second, Accepted));
    assert_eq!(submissions(&mut model.chat), ["three"]);
    drop(model);
}

#[tokio::test]
async fn a_message_that_is_tried_again_holds_back_the_later_ones() {
    use bcode_harness_models::HarnessDeliveryState::NativeAccepted;
    let mut model = started(&[]);
    send(&mut model, "one");
    let block = bcode_session_view::external_projection::with_agent_block("build", None, "");
    let request = prepared(&mut model, &block);
    let id = request.submission_id.clone();
    // The announcement before the text is no reason to try again.
    assert!(crate::effects::validate_managed_composer_request(&request).is_ok());
    dispatch(&mut model, request);
    assert_eq!(submissions(&mut model.chat), ["one"]);
    send(&mut model, "two");
    for _ in 0..3 {
        let lost = bcode_client::ClientError::Protocol("connection reset".into());
        settle(&mut model, &id, "one", Err(lost));
        let again = submissions(&mut model.chat);
        assert_eq!(again, ["one"], "the same message, without the later one");
        assert!(!model.chat.app.status().contains("connection reset"));
    }
    answer(&mut model, &id, "one", receipt(&id, NativeAccepted));
    assert_eq!(submissions(&mut model.chat), ["two"]);
    drop(model);
}

#[tokio::test]
async fn a_message_that_never_was_confirmed_comes_back_as_it_was_written_with_the_later_ones() {
    let mut model = started(&[]);
    send(&mut model, "one");
    let block = bcode_session_view::external_projection::with_agent_block("build", None, "");
    let request = prepared(&mut model, &block);
    let id = request.submission_id.clone();
    dispatch(&mut model, request);
    send(&mut model, "two");
    for _ in 0..4 {
        let lost = bcode_client::ClientError::Protocol("connection reset".into());
        settle(&mut model, &id, &format!("{block}one"), Err(lost));
    }
    assert_eq!(model.chat.app.composer().text(), "one\n\ntwo");
    assert!(!model.chat.app.awaits_receipt());
    drop(model);
}

#[tokio::test]
async fn a_request_for_another_text_is_not_sent() {
    let mut model = started(&[]);
    send(&mut model, "one");
    let mut request = prepared(&mut model, "");
    request.message = "other".into();
    assert!(crate::effects::validate_managed_composer_request(&request).is_err());
    drop(model);
}

/// A conversation with Bcode's own agent, which has no session before the first message if `None`.
fn own_agent(session_id: Option<SessionId>) -> BcodeRuntimeModel {
    let settings = TuiRuntimeSettings::bootstrap(std::path::PathBuf::from("."), &[]);
    let state = ChatLoopState::new_access(None, None, None, false);
    let mut model = BcodeRuntimeModel::new(chat(session_id), settings, state);
    model
        .chat
        .app
        .set_effective_keymap(model.settings.keymap().shared_registry());
    model.chat.event_task = Some(tokio::spawn(std::future::pending()));
    model
}

fn acknowledge_model(
    model: &mut BcodeRuntimeModel,
    session_id: SessionId,
    request: &SubmitMessageRequest,
    sequence: u64,
) {
    let mut result = arrived(session_id, request.session_id.is_none());
    result.committed_agent = request.submitted_agent();
    result.receipt = Some(ComposerReceipt::Model(
        bcode_session_models::SubmissionReceipt {
            submission_id: request.submission_id.clone(),
            accepted_event_sequence: sequence,
        },
    ));
    settle(model, &request.submission_id, &request.message, Ok(result));
}

fn draft_agent_during_first_send(choose_build: impl FnOnce(&mut BcodeRuntimeModel)) {
    let mut model = own_agent(None);
    model.chat.agents = AgentCatalog::from_agents(crate::tests::agent_infos(&[
        ("build", true),
        ("plan", false),
    ]));
    crate::chat_loop::cycle_session_agent(&mut model.chat);
    assert_eq!(model.chat.app.current_agent_id(), "plan");
    send(&mut model, "first");
    let first = take_submission(&mut model);
    assert_eq!(first.session_id, None);
    assert_eq!(first.execution.agent_profile.as_deref(), Some("plan"));

    choose_build(&mut model);
    assert_eq!(model.chat.app.display_agent_id(), "build");
    let session_id = SessionId::new();
    acknowledge_model(&mut model, session_id, &first, 1);
    assert_eq!(model.chat.app.session_id(), Some(session_id));
    assert_eq!(model.chat.app.display_agent_id(), "build");

    send(&mut model, "second");
    let second = take_submission(&mut model);
    assert_eq!(second.execution.agent_profile.as_deref(), Some("build"));
    acknowledge_model(&mut model, session_id, &second, 2);
    assert_eq!(model.chat.app.current_agent_id(), "build");
    assert_eq!(model.chat.app.pending_agent_id(), None);
    drop(model);
}

#[tokio::test]
async fn draft_agent_cycled_before_the_first_receipt_survives_it() {
    draft_agent_during_first_send(|model| crate::chat_loop::cycle_session_agent(&mut model.chat));
}

#[tokio::test]
async fn draft_agent_command_before_the_first_receipt_survives_it() {
    draft_agent_during_first_send(|model| {
        command(
            model,
            "/agent build",
            crate::slash_commands::SlashCommandOutcome::DraftAgentSelected {
                agent_id: "build".into(),
                agent_name: "Build".into(),
                agent_accent: None,
            },
        );
    });
}

#[tokio::test]
async fn waiting_turn_keeps_the_agent_shown_at_enter_across_client_updates() {
    let session_id = SessionId::new();
    let mut local = own_agent(Some(session_id));
    let mut other = own_agent(Some(session_id));
    send(&mut local, "first");
    let first = take_submission(&mut local);
    assert_eq!(first.execution.agent_profile.as_deref(), Some("build"));

    local.chat.app.set_pending_agent("plan", None);
    let mut buffer = bmux_tui::buffer::Buffer::empty(Rect::new(0, 0, 120, 10));
    let mut frame = bmux_tui::frame::Frame::new(&mut buffer);
    crate::render::render(
        &mut local.chat.app,
        &mut bmux_tui::paint::PaintCx::new(&mut frame),
    );
    assert!(buffer.row_symbols(0).unwrap().contains("plan"));
    send(&mut local, "waiting");
    assert_eq!(waiting(&local), ["waiting"]);
    other.chat.app.set_pending_agent("build", None);
    send(&mut other, "other client");
    let other_agent = other.chat.pending_effects.queued_agent_id().unwrap();
    assert_eq!(other_agent, other.chat.app.display_agent_id());
    local.chat.app.apply_runtime_selection(
        bcode_ipc::SessionRuntimeSelection {
            agent_id: Some(other_agent.into()),
            ..Default::default()
        },
        None,
    );
    local.chat.app.set_pending_agent("build", None);
    acknowledge_model(&mut local, session_id, &first, 1);
    assert_eq!(local.chat.app.pending_agent_id(), Some("build"));
    let second = take_submission(&mut local);
    assert_eq!(second.execution.agent_profile.as_deref(), Some("plan"));
    assert_eq!(second.message, "waiting");
    acknowledge_model(&mut local, session_id, &second, 2);
    assert_eq!(local.chat.app.display_agent_id(), "build");
    send(&mut local, "third");
    let third = take_submission(&mut local);
    assert_eq!(third.execution.agent_profile.as_deref(), Some("build"));
    acknowledge_model(&mut local, session_id, &third, 3);
    assert_eq!(local.chat.app.pending_agent_id(), None);
    drop(other);
    drop(local);
}

#[tokio::test]
async fn messages_to_bcodes_own_agent_go_out_one_after_the_other_too() {
    let session_id = SessionId::new();
    let mut model = own_agent(Some(session_id));
    send(&mut model, "one");
    send(&mut model, "two");
    assert_eq!(submissions(&mut model.chat), ["one"]);
    // Bcode's agent may have the first, so only the second still is a draft.
    assert_eq!(model.chat.app.unsent_text(), "two");
    let first = model.chat.app.staged_submission().unwrap().id().clone();
    settle(
        &mut model,
        &first,
        "one",
        Ok(SubmitMessageResult::empty(session_id)),
    );
    assert_eq!(submissions(&mut model.chat), ["two"]);
    drop(model);
}

#[tokio::test]
async fn a_later_message_does_not_steer_past_one_that_had_to_be_queued() {
    use bcode_harness_models::HarnessDeliveryState::Accepted;
    use bcode_ipc::PromptPlacement::{FollowUp, Steering};
    for (first, later) in [(Steering, FollowUp), (FollowUp, Steering)] {
        let mut model = started(&[]);
        let write = |model: &mut BcodeRuntimeModel, text: &str, placement| {
            model.chat.app.managed_composer.turn =
                crate::composer_flow::NativeComposerTurn::Exact("turn".into());
            model.chat.app.replace_composer_with(text);
            model.chat.app.stage_submission();
            model.stage_root_submission(placement);
        };
        write(&mut model, "one", first);
        let id = on_its_way(&model);
        answer(&mut model, &id, "one", receipt(&id, Accepted));
        let _ = model.chat.pending_effects.drain_runtime();
        // One that the user queued on purpose may be overtaken on purpose.
        write(&mut model, "two", Steering);
        assert_eq!(prepared(&mut model, "").placement, later);
        drop(model);
    }
}

#[tokio::test]
async fn a_later_message_does_not_steer_past_one_that_the_daemon_reports_as_queued() {
    use bcode_ipc::PromptPlacement::{FollowUp, Steering};
    let mut model = started(&[]);
    // After a reconnect, or when the agent could not take it and it was queued again.
    model.chat.app.sync_managed_queue(&[queued("one")]);
    model.chat.app.managed_composer.turn =
        crate::composer_flow::NativeComposerTurn::Exact("turn".into());
    model.chat.app.replace_composer_with("two");
    model.chat.app.stage_submission();
    model.stage_root_submission(Steering);
    assert_eq!(prepared(&mut model, "").placement, FollowUp);
    drop(model);
}

#[tokio::test]
async fn waiting_messages_come_back_when_the_conversation_is_paused() {
    let mut model = started(&["one", "two", "three"]);
    let owner = model.chat.attached_session_id().unwrap();
    let first = on_its_way(&model);
    model
        .update(RuntimeEvent::Message(BcodeRuntimeMessage::SessionStream(
            Box::new(
                crate::history_flow::SessionStreamUpdate::ManagedObservationRefused {
                    session_id: owner,
                    code: "example".into(),
                },
            ),
        )))
        .unwrap();
    assert_eq!(waiting(&model), NOTHING);
    assert_eq!(model.chat.app.composer().text(), "two\n\nthree");
    assert!(model.chat.app.status().contains("back in the composer"));
    // The one on its way comes before them if it was refused.
    answer(&mut model, &first, "one", REFUSED);
    assert_eq!(model.chat.app.composer().text(), "one\n\ntwo\n\nthree");
    drop(model);
}

#[tokio::test]
async fn trying_a_message_again_waits_its_turn_and_holds_back_later_ones() {
    use crate::slash_commands::SlashCommandOutcome::ManagedComposer;
    use bcode_harness_models::HarnessDeliveryState::NativeAccepted;
    let mut model = started(&["one"]);
    let mut old = prepared(&mut model, "");
    let first = old.submission_id.clone();
    let mut managed = old.managed.take().unwrap();
    if let bcode_session_models::ExternalHarnessRequestKind::Submit { submission, .. } =
        &mut managed.kind
    {
        submission.submission_id = "old".into();
        submission.text = "old".into();
    }
    model
        .chat
        .app
        .managed_composer
        .requests
        .insert("old".into(), managed);
    let retry = || ManagedComposer {
        expected_native_turn_id: None,
        retry_submission_id: Some("old".into()),
    };
    command(&mut model, "/native retry old", retry());
    assert_eq!(submissions(&mut model.chat), NOTHING, "one is on its way");
    assert_eq!(model.chat.app.composer().text(), "/native retry old");
    answer(&mut model, &first, "one", receipt(&first, NativeAccepted));

    model.update(RuntimeEvent::Terminal(enter())).unwrap();
    carried_out(&mut model, "/native retry old", retry());
    send(&mut model, "two");
    assert_eq!(submissions(&mut model.chat), ["old"]);
    let old = bcode_session_models::SubmissionId("old".into());
    answer(&mut model, &old, "old", receipt(&old, NativeAccepted));
    assert_eq!(submissions(&mut model.chat), ["two"]);
    drop(model);
}

#[tokio::test]
async fn a_placement_is_not_chosen_for_a_message_that_was_written_before() {
    let mut model = started(&["one", "two"]);
    let steer = crate::slash_commands::SlashCommandOutcome::ManagedComposer {
        expected_native_turn_id: Some("turn".into()),
        retry_submission_id: None,
    };
    command(&mut model, "/native composer steer turn", steer);
    assert_eq!(model.chat.app.managed_composer.placement, None);
    assert_eq!(
        model.chat.app.composer().text(),
        "/native composer steer turn"
    );
    drop(model);
}

/// Actions with skills that the conversation asks for, each with its session.
fn skill_actions(chat: &mut ActiveChat) -> Vec<Option<SessionId>> {
    chat.pending_effects
        .drain_runtime()
        .0
        .into_iter()
        .filter_map(|entry| match entry.effect {
            TuiEffect::SkillAction { request } => Some(request.session_id),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_skill_and_messages_go_out_one_after_the_other_in_one_session() {
    let skill = bcode_skill_models::SkillId::new("example");
    let invoke = || crate::slash_commands::SlashCommandOutcome::InvokeSkill {
        skill_id: bcode_skill_models::SkillId::new("example"),
        arguments: "now".into(),
    };
    let from_picker = |model: &mut BcodeRuntimeModel| {
        model.start_root_skill_action(
            crate::effects::SkillActionKind::Invoke,
            skill.clone(),
            "now".into(),
        );
    };
    let mut model = own_agent(None);
    send(&mut model, "one");
    assert_eq!(submissions(&mut model.chat), ["one"]);
    // The first message still creates the session; the skill must not create a second one.
    command(&mut model, "/skill example now", invoke());
    assert_eq!(skill_actions(&mut model.chat), []);
    assert_eq!(model.chat.app.composer().text(), "/skill example now");
    model.chat.app.replace_composer_with("");
    from_picker(&mut model);
    assert_eq!(skill_actions(&mut model.chat), []);
    assert_eq!(model.chat.app.composer().text(), "/skill example now");

    let first = on_its_way(&model);
    let session_id = SessionId::new();
    let sent = SubmitMessageResult::empty(session_id);
    settle(&mut model, &first, "one", Ok(sent));
    model.update(RuntimeEvent::Terminal(enter())).unwrap();
    carried_out(&mut model, "/skill example now", invoke());
    assert_eq!(skill_actions(&mut model.chat), [Some(session_id)]);
    send(&mut model, "two");
    assert_eq!(
        submissions(&mut model.chat),
        NOTHING,
        "the skill comes first"
    );
    model
        .update(RuntimeEvent::Message(BcodeRuntimeMessage::EffectCompleted(
            Box::new(TuiEffectResult::SkillAction {
                action: crate::effects::SkillActionKind::Invoke,
                skill_id: skill.clone(),
                result: Box::new(Err(bcode_client::ClientError::Protocol("no".into()))),
            }),
        )))
        .unwrap();
    assert_eq!(submissions(&mut model.chat), ["two"]);
    drop(model);
}

#[tokio::test]
async fn a_conversation_that_is_opened_again_still_waits_for_the_message_on_its_way() {
    let session_id = SessionId::new();
    let mut model = own_agent(Some(session_id));
    send(&mut model, "one");
    let first = on_its_way(&model);
    open_session(&mut model, session_id);
    assert!(model.chat.app.awaits_receipt());
    // The answer comes while it opens, which then fails: the view from before knows it too.
    let sent = SubmitMessageResult::empty(session_id);
    settle(&mut model, &first, "one", Ok(sent));
    assert!(!model.chat.app.awaits_receipt());
    let _ = model.chat.app.rollback_open().unwrap();
    assert!(!model.chat.app.awaits_receipt());
    drop(model);
}

#[tokio::test]
async fn a_message_that_only_is_prepared_still_counts_as_unsent() {
    let mut model = started(&["one", "two"]);
    model
        .update(RuntimeEvent::Terminal(Event::Paste("three".into())))
        .unwrap();
    // Closing now stores all three, in order.
    assert_eq!(model.chat.app.unsent_text(), "one\n\ntwo\n\nthree");
    drop(model);
}

fn carried_out(
    model: &mut BcodeRuntimeModel,
    message: &str,
    outcome: crate::slash_commands::SlashCommandOutcome,
) {
    model
        .update(RuntimeEvent::Message(BcodeRuntimeMessage::EffectCompleted(
            Box::new(TuiEffectResult::SlashCommandExecuted {
                message: message.into(),
                result: Ok(outcome),
            }),
        )))
        .unwrap();
}

/// Type a command, which leads to `outcome`.
fn command(
    model: &mut BcodeRuntimeModel,
    message: &str,
    outcome: crate::slash_commands::SlashCommandOutcome,
) {
    send(model, message);
    carried_out(model, message, outcome);
}

fn agent_ready(model: &mut BcodeRuntimeModel) {
    let ready = settled(
        model,
        Ok(StartedAgent {
            session_id: SessionId::new(),
            target: None,
        }),
    );
    model.update(RuntimeEvent::Message(ready)).unwrap();
}

fn stopping(model: &BcodeRuntimeModel) -> bool {
    let gate = &model.loop_state.input_gate;
    gate.stopping.load(std::sync::atomic::Ordering::Acquire)
}

fn input_stopped(model: &mut BcodeRuntimeModel) {
    model
        .update(RuntimeEvent::Message(BcodeRuntimeMessage::InputStopped))
        .unwrap();
}

fn open_session(model: &mut BcodeRuntimeModel, session_id: SessionId) {
    crate::session_flow::start_switch_session(
        &mut model.chat,
        session_id,
        crate::history_flow::initial_transcript_window_request(Rect::new(0, 0, 80, 24)),
    );
}

#[tokio::test]
async fn a_session_that_is_opened_meanwhile_wins_over_the_agent() {
    let mut model = starting(None);
    command(
        &mut model,
        "/sessions",
        crate::slash_commands::SlashCommandOutcome::PickSession,
    );
    assert_eq!(model.screen, super::BcodeRuntimeScreen::SessionPicker);
    // The agent does not break into the list of sessions.
    agent_ready(&mut model);
    assert!(model.loop_state.started_agent.is_some());
    assert!(!stopping(&model));

    let other = SessionId::new();
    model
        .update(RuntimeEvent::Terminal(Event::Key(KeyStroke::simple(
            KeyCode::Escape,
        ))))
        .unwrap();
    open_session(&mut model, other);
    nothing_happens(&mut model);
    assert_eq!(model.chat.viewing_session_id(), Some(other));
    assert_eq!(model.loop_state.started_agent, None);
    assert!(model.chat.app.status().contains("Sessions"));
    input_stopped(&mut model);
    assert_eq!(model.loop_state.handed_over, None);
    assert!(!model.leaving());
    drop(model);
}

#[tokio::test]
async fn a_session_that_is_opened_just_before_the_handover_wins_too() {
    let mut model = starting(None);
    agent_ready(&mut model);
    assert!(stopping(&model));
    // This was typed before the reading stopped.
    let other = SessionId::new();
    open_session(&mut model, other);
    model
        .update(RuntimeEvent::Terminal(Event::Paste("for the other".into())))
        .unwrap();
    input_stopped(&mut model);
    assert_eq!(model.loop_state.handed_over, None);
    assert_eq!(model.chat.viewing_session_id(), Some(other));
    assert_eq!(model.chat.app.composer().text(), "for the other");
    assert!(!model.leaving());
    // The terminal is read again.
    let resumed = model.loop_state.input_gate.resume.notified();
    assert!(futures_now(resumed).await, "the reading goes on");
    drop(model);
}

/// Whether `future` is ready without waiting.
async fn futures_now(future: impl Future<Output = ()>) -> bool {
    tokio::select! {
        biased;
        () = future => true,
        () = std::future::ready(()) => false,
    }
}

#[tokio::test]
async fn leaving_bcode_just_before_the_handover_wins() {
    let mut model = starting(None);
    agent_ready(&mut model);
    // The command still is carried out when everything typed was handled.
    send(&mut model, "/exit");
    input_stopped(&mut model);
    assert_eq!(model.loop_state.handed_over, None);
    assert!(!stopping(&model), "the agent waits for the command");
    carried_out(
        &mut model,
        "/exit",
        crate::slash_commands::SlashCommandOutcome::Exit,
    );
    assert!(model.leaving());
    input_stopped(&mut model);
    assert_eq!(model.loop_state.handed_over, None);
    drop(model);
}

#[tokio::test(start_paused = true)]
async fn the_terminal_is_read_again_when_the_last_key_leads_elsewhere() {
    let start = AgentStart::begin("Example".into(), "Large".into(), async {
        Ok(StartedAgent {
            session_id: SessionId::new(),
            target: None,
        })
    });
    let mut writer = Screen::default();
    let mut terminal = Terminal::new(&mut writer, Rect::new(0, 0, 100, 30));
    let (gate, (runtime, handle)) = {
        let model = starting(Some(start));
        let gate = Arc::clone(&model.loop_state.input_gate);
        (gate, super::runtime(&mut terminal, model))
    };
    let begun = Arc::new(Mutex::new(0));
    // The last key opens the list of commands, over which the conversation does not go away.
    let palette = KeyStroke {
        key: KeyCode::Char('p'),
        modifiers: bmux_keyboard::Modifiers {
            ctrl: true,
            ..bmux_keyboard::Modifiers::NONE
        },
    };
    let keyboard = Keyboard::new(&handle, vec![Event::Key(palette)]);
    let read = || {
        *begun.lock().unwrap() += 1;
        keyboard.clone()
    };
    let user = async {
        while *begun.lock().unwrap() < 2 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        // Read again. Closing the list leaves nothing in the way of the agent.
        let escape = Event::Key(KeyStroke::simple(KeyCode::Escape));
        handle.send_terminal(escape).await.unwrap();
        std::future::pending::<()>().await;
    };
    let run = super::run_with_input(Box::pin(runtime.run()), &handle, &gate, read);
    let output = tokio::select! {
        output = run => output,
        () = user => unreachable!("the user waits"),
    };
    let model = output.unwrap_or_else(|_| panic!("the root ends")).program;
    assert!(model.loop_state.handed_over.is_some());
    assert_eq!(*begun.lock().unwrap(), 2);
    drop(model);
}

#[tokio::test]
async fn text_without_an_agent_is_never_sent_to_another_one() {
    let mut model = starting(None);
    send(&mut model, "first");
    model
        .update(RuntimeEvent::Message(settled(
            &model,
            Err("it is not signed in".into()),
        )))
        .unwrap();
    // Setup, as the reason advises, and then no choice after all.
    crate::chat_loop::request_execution_picker(&mut model.chat, &mut model.loop_state);
    model
        .update(RuntimeEvent::Terminal(Event::Key(KeyStroke::simple(
            KeyCode::F(2),
        ))))
        .unwrap();
    let request = model.loop_state.execution_picker.take().unwrap();
    assert_eq!(request.draft, "first");
    let crate::terminal_shell::Opening::Unstarted(chosen) = request.origin() else {
        panic!("a choice still is missing");
    };
    drop(model);

    // The conversation that opens then asks for a model on Enter and sends nothing.
    let mut model = starting(None);
    model.chat.app.await_agent_choice(chosen);
    model.chat.app.replace_composer_with(&request.draft);
    model.update(RuntimeEvent::Terminal(enter())).unwrap();
    assert!(model.loop_state.has_model_picker());
    assert_eq!(model.chat.app.composer().text(), "first");
    assert_eq!(submissions(&mut model.chat), [] as [&str; 0]);
    drop(model);
}

#[tokio::test]
async fn the_stored_draft_does_not_double_a_waiting_message() {
    let mut model = starting(None);
    let draft_read = |model: &mut BcodeRuntimeModel, draft: &str| {
        model
            .update(RuntimeEvent::Message(BcodeRuntimeMessage::EffectCompleted(
                Box::new(TuiEffectResult::DraftStatusLoaded {
                    daemon_connected: true,
                    model: None,
                    composer_draft: Some(draft.into()),
                    error: None,
                }),
            )))
            .unwrap();
    };
    draft_read(&mut model, "from last time");
    assert_eq!(model.chat.app.composer().text(), "from last time");
    model.update(RuntimeEvent::Terminal(enter())).unwrap();
    assert_eq!(waiting(&model), ["from last time"]);
    // Clearing the theme reads the configuration and the draft again.
    draft_read(&mut model, "from last time");
    assert_eq!(model.chat.app.composer().text(), "");
    drop(model);
}

#[tokio::test]
async fn text_is_saved_only_after_the_stored_draft_was_read() {
    let mut model = starting(None);
    let saved = |model: &mut BcodeRuntimeModel| {
        crate::chat_loop::start_draft_save(&mut model.chat, &mut model.draft_autosave);
        let effects = model.chat.pending_effects.drain_runtime().0;
        effects.into_iter().find_map(|entry| match entry.effect {
            TuiEffect::SaveDraft { text, .. } => Some(text),
            _ => None,
        })
    };
    send(&mut model, "one");
    // The read still runs. It would find the text and bring it back beside the waiting message.
    assert_eq!(saved(&mut model), None);
    model
        .update(RuntimeEvent::Message(BcodeRuntimeMessage::EffectCompleted(
            Box::new(TuiEffectResult::DraftStatusLoaded {
                daemon_connected: true,
                model: None,
                composer_draft: Some("from last time".into()),
                error: None,
            }),
        )))
        .unwrap();
    assert_eq!(model.chat.app.composer().text(), "from last time");
    assert!(model.draft_autosave.next_save_at().is_some());
    assert_eq!(saved(&mut model).as_deref(), Some("one\n\nfrom last time"));
    drop(model);
}

#[tokio::test]
async fn a_start_that_ends_without_an_answer_is_not_called_failed_for_sure() {
    let start = AgentStart::begin("Example".into(), "Large".into(), async {
        panic!("the start breaks off");
    });
    let reason = start.settled().await.unwrap_err();
    assert!(reason.contains("Sessions"), "{reason}");
}

/// A daemon's answer to an attach.
fn attached(
    session_id: SessionId,
    history: Vec<bcode_session_models::SessionEvent>,
) -> bcode_client::AttachedSessionHistory {
    bcode_client::AttachedSessionHistory {
        submissions: Vec::new(),
        session: summary(session_id),
        history,
        input_history: Vec::new(),
        input_history_older_before: None,
        usage_summary: bcode_session_models::SessionUsageSummary::default(),
        import_warnings: Vec::new(),
        draft: Some("stored long ago".into()),
        runtime_selection: bcode_session_models::SessionRuntimeSelection::default(),
        projection_window: None,
    }
}

fn summary(session_id: SessionId) -> bcode_session_models::SessionSummary {
    serde_json::from_value(
        serde_json::json!({"id": session_id, "name": null, "client_count": 1,
        "created_at_ms": 0, "updated_at_ms": 0, "working_directory": "/workspace"}),
    )
    .unwrap()
}

/// A view of `session_id`, on an agent that runs as `generation`, as every such view begins.
fn view(
    session_id: SessionId,
    between: &BetweenViews,
    history: Vec<bcode_session_models::SessionEvent>,
    generation: u64,
    read_only: Option<&str>,
) -> BcodeRuntimeModel {
    let mut chat = chat(None);
    chat.attachment = ChatSessionAttachment::Opening {
        session_id,
        anchor_sequence: None,
    };
    chat.app = crate::app::BmuxApp::new_with_history(Some(session_id), &[], &[]);
    chat.app.set_managed_execution(session_id);
    let settings = TuiRuntimeSettings::bootstrap(std::path::PathBuf::from("."), &[]);
    let mut state = ChatLoopState::new_access(None, None, None, false);
    state.set_managed_generation_for_test(generation);
    state.typed_ahead = between.typed.clone();
    let view = crate::runtime::ManagedView {
        attached: attached(session_id, history),
        event_task: tokio::spawn(std::future::pending()),
        left: between.carried.take(),
        status: None,
        read_only: read_only.map(str::to_owned),
        change: None,
        resumed: false,
    };
    let mut model = crate::runtime::managed_root_model(chat, settings, state, view);
    nothing_happens(&mut model);
    model
}

/// The next view of an agent that still runs.
fn next_view(
    session_id: SessionId,
    between: &BetweenViews,
    history: Vec<bcode_session_models::SessionEvent>,
    generation: u64,
) -> BcodeRuntimeModel {
    view(session_id, between, history, generation, None)
}

/// The view of `model` ends, and returns the draft that it has the daemon store.
fn end(model: &mut BcodeRuntimeModel, between: &BetweenViews) -> Option<String> {
    let (left, unsaved) = crate::runtime::leave_behind(model);
    between.carried.put(left);
    unsaved
}

/// The daemon is gone, or this owner is not the last any more.
fn lose_the_daemon(model: &mut BcodeRuntimeModel, session_id: SessionId, lost: bool) {
    let update = if lost {
        crate::history_flow::SessionStreamUpdate::ManagedOwnershipLost { session_id }
    } else {
        crate::history_flow::SessionStreamUpdate::ResyncStarted { session_id }
    };
    model
        .update(RuntimeEvent::Message(BcodeRuntimeMessage::SessionStream(
            Box::new(update),
        )))
        .unwrap();
}

/// The daemon tells what it holds, or that it cannot.
fn queue_read(model: &mut BcodeRuntimeModel, held: Result<&[&str], ()>) {
    let result = held
        .map(
            |held| bcode_plugin_sdk::managed_session::ManagedQueuedInput {
                queued: held.iter().map(|id| queued(id).into()).collect(),
                withdrawn: false,
            },
        )
        .map_err(|()| bcode_client::ClientError::Protocol("unavailable".into()));
    model
        .update(RuntimeEvent::Message(BcodeRuntimeMessage::EffectCompleted(
            Box::new(TuiEffectResult::ManagedQueueLoaded {
                withdrawal: None,
                result,
                limit_wait: crate::effects::LimitWaitRead::Unknown,
            }),
        )))
        .unwrap();
}

fn queued(id: &str) -> bcode_session_models::external_harness::QueuedNativeInput {
    bcode_session_models::external_harness::QueuedNativeInput {
        submission_id: id.into(),
        attempt_id: "attempt".into(),
        text: id.into(),
        queued_at_ms: 0,
    }
}

/// A view that gave "one" to the daemon, while "two" waits, ends without an answer.
fn left_with_one_in_doubt() -> (SessionId, BetweenViews, bcode_session_models::SubmissionId) {
    let mut model = started(&[]);
    let session_id = model.chat.attached_session_id().unwrap();
    send(&mut model, "one");
    let request = prepared(&mut model, "");
    let id = request.submission_id.clone();
    dispatch(&mut model, request);
    send(&mut model, "two");
    lose_the_daemon(&mut model, session_id, false);
    let between = BetweenViews::default();
    end(&mut model, &between);
    drop(model);
    (session_id, between, id)
}

fn paste(text: &str) -> Event {
    Event::Paste(text.into())
}

#[tokio::test]
async fn text_goes_into_the_next_view_once_and_newer_text_replaces_it() {
    let session_id = SessionId::new();
    let between = BetweenViews::default();
    between
        .carried
        .put(LeftBehind::written(Vec::new(), Some("one".into())));
    let mut model = next_view(session_id, &between, Vec::new(), GENERATION);
    assert_eq!(model.chat.app.composer().text(), "one");
    model.chat.app.replace_composer_with("two");
    end(&mut model, &between);
    drop(model);
    let mut model = next_view(session_id, &between, Vec::new(), GENERATION);
    assert_eq!(model.chat.app.composer().text(), "two");
    // Not what the daemon stored before it went away.
    model.chat.app.replace_composer_with("");
    assert_eq!(end(&mut model, &between).as_deref(), Some(""));
    drop(model);
    let model = next_view(session_id, &between, Vec::new(), GENERATION);
    assert_eq!(model.chat.app.composer().text(), "");
    drop(model);
}

#[tokio::test]
async fn a_view_that_changed_nothing_leaves_the_stored_draft_alone() {
    let session_id = SessionId::new();
    let between = BetweenViews::default();
    let mut model = next_view(session_id, &between, Vec::new(), GENERATION);
    assert_eq!(model.chat.app.composer().text(), "stored long ago");
    assert_eq!(model.draft_autosave.next_save_at(), None);
    // Another client may have written there since.
    assert_eq!(end(&mut model, &between), None);
    drop(model);
    assert!(between.carried.is_held());
    let left = between.carried.take();
    assert_eq!(left.draft, None);
    assert!(left.stored);
}

#[tokio::test]
async fn messages_that_wait_stay_separate_ones_in_the_next_view() {
    let (session_id, between, _) = left_with_one_in_doubt();
    for event in [paste("three"), enter(), paste("four")] {
        between.typed.push(event);
    }
    let mut model = next_view(session_id, &between, Vec::new(), GENERATION);
    // "one" still is in doubt, so what was sent since waits behind it.
    assert_eq!(waiting(&model), ["two", "three"]);
    assert_eq!(model.chat.app.composer().text(), "four");
    assert_eq!(submissions(&mut model.chat), NOTHING);
    assert!(between.typed.is_empty());
    drop(model);
}

#[tokio::test]
async fn what_is_typed_while_a_view_ends_is_kept_unhandled_for_the_next_one() {
    for lost in [true, false] {
        let (session_id, between, _) = left_with_one_in_doubt();
        let mut model = next_view(session_id, &between, Vec::new(), GENERATION);
        model.update(RuntimeEvent::Terminal(paste("thr"))).unwrap();
        lose_the_daemon(&mut model, session_id, lost);
        assert!(stopping(&model) && !model.leaving());
        // This was read before, and waits behind the news from the daemon.
        for event in [paste("ee"), enter(), paste("four")] {
            model.update(RuntimeEvent::Terminal(event)).unwrap();
        }
        input_stopped(&mut model);
        assert!(model.leaving());
        assert_eq!(model.chat.app.composer().text(), "thr");
        end(&mut model, &between);
        drop(model);
        let model = next_view(session_id, &between, Vec::new(), GENERATION);
        assert_eq!(waiting(&model), ["two", "three"]);
        assert_eq!(model.chat.app.composer().text(), "four");
        drop(model);
    }
}

#[tokio::test]
async fn what_is_typed_right_after_a_choice_is_for_the_conversation_that_opens() {
    let session_id = SessionId::new();
    let between = BetweenViews::default();
    let mut model = next_view(session_id, &between, Vec::new(), GENERATION);
    model.chat.app.replace_composer_with("a draft");
    model.loop_state.execution_picker = Some(crate::ExecutionPickerRequest {
        session_id: Some(session_id),
        unstarted: None,
        draft: "a draft".into(),
        working_directory: "/workspace".into(),
        current: crate::model_switcher::inventory::CurrentChoice::default(),
        current_effort: None,
        pending: None,
    });
    nothing_happens(&mut model);
    for event in [paste("one"), enter(), paste("two")] {
        model.update(RuntimeEvent::Terminal(event)).unwrap();
    }
    assert!(stopping(&model) && !model.leaving());
    input_stopped(&mut model);
    assert!(model.leaving());
    assert_eq!(model.chat.app.composer().text(), "a draft");
    end(&mut model, &between);
    drop(model);

    let mut model = starting(None);
    model.loop_state.typed_ahead = between.typed.clone();
    nothing_happens(&mut model);
    assert_eq!(waiting(&model), ["one"]);
    assert_eq!(model.chat.app.composer().text(), "two");
    drop(model);
}

#[tokio::test]
async fn keys_that_were_typed_ahead_wait_until_the_conversation_is_open() {
    let session_id = SessionId::new();
    let mut model = own_agent(None);
    open_session(&mut model, session_id);
    model.loop_state.typed_ahead.push(paste("one"));
    // Later ones stay behind them.
    model.update(RuntimeEvent::Terminal(paste("two"))).unwrap();
    assert_eq!(model.chat.app.composer().text(), "");
    opened(&mut model, session_id, true);
    nothing_happens(&mut model);
    assert_eq!(model.chat.app.composer().text(), "stored long agoonetwo");
    drop(model);
}

#[tokio::test]
async fn text_typed_for_an_agent_that_does_not_run_is_not_sent() {
    let between = BetweenViews::default();
    for event in [paste("one"), enter(), paste("two")] {
        between.typed.push(event);
    }
    let session_id = SessionId::new();
    between
        .carried
        .put(LeftBehind::written(Vec::new(), Some(String::new())));
    let mut model = view(session_id, &between, Vec::new(), GENERATION, Some("gone"));
    assert_eq!(model.chat.app.composer().text(), "one\ntwo");
    assert_eq!(submissions(&mut model.chat), NOTHING);
    drop(model);
}

#[tokio::test]
async fn messages_stay_separate_if_sending_fails_before_the_lost_daemon_is_noticed() {
    use crate::app::ManagedExitRequest::{Reattach, Recover};
    let gone = || {
        bcode_client::ClientError::Transport(bcode_ipc::IpcTransportError::Io(
            std::io::ErrorKind::ConnectionRefused.into(),
        ))
    };
    let stale = || bcode_client::ClientError::Server {
        code: "managed_session_stale_owner".into(),
        message: String::new(),
    };
    for (given, error, expected) in [
        (false, gone(), Reattach),
        (true, gone(), Reattach),
        (true, stale(), Recover),
    ] {
        let mut model = started(&[]);
        let session_id = model.chat.attached_session_id().unwrap();
        send(&mut model, "one");
        let request = prepared(&mut model, "");
        let id = request.submission_id.clone();
        if given {
            dispatch(&mut model, request);
        }
        send(&mut model, "two");
        settle(&mut model, &id, "one", Err(error));
        assert_eq!(model.chat.app.managed_exit_request(), Some(expected));
        assert!(stopping(&model));
        assert_eq!(model.chat.app.composer().text(), "");
        let between = BetweenViews::default();
        end(&mut model, &between);
        drop(model);
        let mut left = between.carried.take();
        left.settle_by_the_record(&[], &recorded(session_id, Vec::new(), 0));
        between.carried.put(left);
        let mut model = next_view(session_id, &between, Vec::new(), GENERATION + 1);
        assert_eq!(waiting(&model), ["two"]);
        assert_eq!(submissions(&mut model.chat), ["one"]);
        drop(model);
    }
}

#[tokio::test]
async fn closing_bcode_right_after_sending_has_nothing_to_tell() {
    let mut model = started(&[]);
    send(&mut model, "one");
    let request = prepared(&mut model, "");
    dispatch(&mut model, request);
    model.chat.app.request_exit();
    let between = BetweenViews::default();
    assert_eq!(end(&mut model, &between), None);
    drop(model);
    assert_eq!(between.take_untold(), None);
}

#[tokio::test]
async fn closing_bcode_wins_over_another_view() {
    let session_id = SessionId::new();
    let between = BetweenViews::default();
    for lost in [true, false] {
        let mut model = next_view(session_id, &between, Vec::new(), GENERATION);
        lose_the_daemon(&mut model, session_id, lost);
        assert!(!crate::runtime::managed_root_closes(&mut model));
        model.chat.app.request_exit();
        assert!(crate::runtime::managed_root_closes(&mut model));
        drop(model);
    }
}

#[tokio::test]
async fn a_message_in_doubt_is_asked_for_again_with_the_same_identities() {
    use bcode_harness_models::HarnessDeliveryState::NativeAccepted;
    let (session_id, between, id) = left_with_one_in_doubt();
    let mut model = next_view(session_id, &between, Vec::new(), GENERATION);
    assert_eq!(waiting(&model), ["two"]);
    assert_eq!(on_its_way(&model), id);
    assert_eq!(
        submissions(&mut model.chat),
        NOTHING,
        "the queue is not read"
    );
    queue_read(&mut model, Ok(&[]));
    let sent = prepared_again(&mut model);
    assert_eq!((&sent.submission_id, sent.message.as_str()), (&id, "one"));
    assert!(sent.managed.is_some(), "exactly what was sent before");
    answer(&mut model, &id, "one", receipt(&id, NativeAccepted));
    assert_eq!(submissions(&mut model.chat), ["two"]);
    drop(model);
}

fn prepared_again(model: &mut BcodeRuntimeModel) -> SubmitMessageRequest {
    let effects = model.chat.pending_effects.drain_runtime().0;
    effects
        .into_iter()
        .find_map(|entry| match entry.effect {
            TuiEffect::SubmitMessage { request } => Some(*request),
            _ => None,
        })
        .unwrap()
}

#[tokio::test]
async fn a_message_in_doubt_comes_back_if_the_agent_was_started_again_without_it() {
    for held in [Ok(&[][..]), Err(())] {
        let (session_id, between, _) = left_with_one_in_doubt();
        let mut model = next_view(session_id, &between, Vec::new(), GENERATION + 1);
        queue_read(&mut model, held);
        assert_eq!(submissions(&mut model.chat), NOTHING);
        assert_eq!(model.chat.app.composer().text(), "one\n\ntwo");
        assert!(model.chat.app.status().contains("not certain"));
        assert!(!model.chat.app.awaits_receipt());
        drop(model);
    }
}

#[tokio::test]
async fn a_message_in_doubt_does_not_come_back_if_the_daemon_has_it() {
    // It is recorded in the conversation, or the daemon still holds it.
    for recorded in [true, false] {
        let (session_id, between, id) = left_with_one_in_doubt();
        let claimed = crate::managed_progress_tests::delivery_claimed(session_id, &id.0, "one");
        let history = if recorded { vec![claimed] } else { Vec::new() };
        let mut model = next_view(session_id, &between, history, GENERATION + 1);
        let sent_again = format!("{}.retry", id.0);
        let held: &[&str] = if recorded { &[] } else { &[&sent_again] };
        queue_read(&mut model, Ok(held));
        assert_eq!(model.chat.app.composer().text(), "");
        assert_eq!(submissions(&mut model.chat), ["two"]);
        assert_eq!(model.chat.app.queue_keeps_order(), !recorded);
        drop(model);
    }
}

#[tokio::test]
async fn a_message_that_arrived_under_its_later_identity_is_not_asked_for_again() {
    let (session_id, between, id) = left_with_one_in_doubt();
    let sent_again = format!("{}.retry", id.0);
    let claimed = crate::managed_progress_tests::delivery_claimed(session_id, &sent_again, "one");
    let mut model = next_view(session_id, &between, vec![claimed], GENERATION);
    queue_read(&mut model, Ok(&[]));
    assert_eq!(submissions(&mut model.chat), ["two"]);
    assert_eq!(model.chat.app.composer().text(), "");
    drop(model);
}

/// An attach after `read` events of the conversation, that begins with event `from`.
fn recorded(
    session_id: SessionId,
    history: Vec<bcode_session_models::SessionEvent>,
    from: u64,
) -> bcode_client::AttachedSessionHistory {
    let mut attached = attached(session_id, history);
    attached.projection_window = Some(bcode_session_models::ProjectionWindow {
        projection: bcode_session_models::SessionProjectionKind::Transcript,
        transcript_items: Vec::new(),
        source_range: Some(bcode_session_models::ProjectionSourceRange {
            start_sequence: from,
            end_sequence: from + 100,
        }),
        has_older: from > 0,
        has_newer: false,
        scanned_events: 0,
    });
    attached
}

#[tokio::test]
async fn a_message_that_never_reached_the_agent_goes_out_first_in_the_next_one() {
    let (session_id, between, _) = left_with_one_in_doubt();
    assert!(between.carried.needs_the_record(GENERATION + 1));
    assert!(!between.carried.needs_the_record(GENERATION));
    let mut left = between.carried.take();
    left.settle_by_the_record(&[], &recorded(session_id, Vec::new(), 0));
    between.carried.put(left);
    for event in [paste("three"), enter()] {
        between.typed.push(event);
    }
    let mut model = next_view(session_id, &between, Vec::new(), GENERATION + 1);
    assert_eq!(waiting(&model), ["two", "three"]);
    assert_eq!(submissions(&mut model.chat), ["one"]);
    assert_eq!(model.chat.app.composer().text(), "");
    drop(model);
}

#[tokio::test]
async fn a_message_stays_in_doubt_if_the_record_does_not_prove_that_it_never_arrived() {
    let (session_id, between, id) = left_with_one_in_doubt();
    let mut left = between.carried.take();
    let retried = format!("{}.retry", id.0);
    let claimed = crate::managed_progress_tests::delivery_claimed(session_id, &retried, "one");
    for (held, attached) in [
        // In the queue, in the conversation, or perhaps in a part that was not read.
        (vec![retried], recorded(session_id, Vec::new(), 0)),
        (Vec::new(), recorded(session_id, vec![claimed], 0)),
        (Vec::new(), recorded(session_id, Vec::new(), 1000)),
        (Vec::new(), attached(session_id, Vec::new())),
    ] {
        left.settle_by_the_record(&held, &attached);
        assert!(left.in_doubt.is_some());
        assert_eq!(left.waiting.len(), 1);
    }
}

#[tokio::test]
async fn text_that_is_stored_nowhere_is_told_when_the_journey_ends() {
    let (_, between, _) = left_with_one_in_doubt();
    between.typed.push(paste("three"));
    let told = between.told_in("It could not be opened.".into());
    assert!(told.contains("arrived: one"), "{told}");
    assert!(told.contains("not sent: two"), "{told}");
    assert!(told.contains("not sent: three"), "{told}");
    // Once is enough, and what is stored is there the next time.
    assert_eq!(between.take_untold(), None);
    between.carried.put(LeftBehind {
        stored: true,
        ..LeftBehind::written(vec!["one".into()], Some("two".into()))
    });
    assert_eq!(between.take_untold(), None);
}

/// Send `text` as steering while a turn runs, and tell how it goes out.
fn steer(model: &mut BcodeRuntimeModel, text: &str) -> bcode_ipc::PromptPlacement {
    model.chat.app.managed_composer.turn =
        crate::composer_flow::NativeComposerTurn::Exact("turn".into());
    model.chat.app.replace_composer_with(text);
    model.chat.app.stage_submission();
    model.stage_root_submission(bcode_ipc::PromptPlacement::Steering);
    prepared_again(model).placement
}

#[tokio::test]
async fn nothing_steers_while_the_daemons_queue_is_not_known() {
    use bcode_ipc::PromptPlacement::{FollowUp, Steering};
    for (read, expected) in [
        (None, FollowUp),
        (Some(Err(())), FollowUp),
        (Some(Ok(&[][..])), Steering),
    ] {
        let mut model = started(&[]);
        model.chat.app.mark_queue_unread();
        if let Some(read) = read {
            queue_read(&mut model, read);
        }
        assert_eq!(steer(&mut model, "later"), expected);
        drop(model);
    }
}

#[tokio::test]
async fn nothing_steers_past_a_queued_message_that_is_just_being_delivered() {
    use bcode_ipc::PromptPlacement::FollowUp;
    let mut model = started(&[]);
    queue_read(&mut model, Ok(&["held"]));
    // The record comes before the agent's answer, which may be that it is busy.
    let id = bcode_session_models::SubmissionId("held".into());
    claimed(&mut model, &id, "held");
    assert_eq!(steer(&mut model, "later"), FollowUp);
    drop(model);
}

/// The answer that a message arrived in `session_id`, which it created if `created`.
fn arrived(session_id: SessionId, created: bool) -> SubmitMessageResult {
    let mut result = SubmitMessageResult::empty(session_id);
    result.created_session = created.then(|| summary(session_id));
    result
}

fn opened(model: &mut BcodeRuntimeModel, session_id: SessionId, opens: bool) {
    let result = if opens {
        Ok((
            attached(session_id, Vec::new()),
            tokio::spawn(std::future::pending()),
        ))
    } else {
        Err(crate::TuiError::SessionUnavailable {
            session_id,
            reason: "gone".into(),
        })
    };
    crate::session_flow::complete_switch_session(&mut model.chat, session_id, result);
}

#[tokio::test]
async fn an_answer_for_another_conversation_does_not_take_over_the_shown_one() {
    let (a, b) = (SessionId::new(), SessionId::new());
    // The answer comes when the other one is open already, or while it still opens.
    for while_opening in [false, true] {
        let mut model = own_agent(Some(a));
        send(&mut model, "for a");
        let id = on_its_way(&model);
        open_session(&mut model, b);
        if while_opening {
            settle(&mut model, &id, "for a", Ok(arrived(a, false)));
            assert_eq!(model.chat.opening_session_id(), Some(b));
        }
        opened(&mut model, b, true);
        if !while_opening {
            settle(&mut model, &id, "for a", Ok(arrived(a, false)));
        }
        assert_eq!(model.chat.attached_session_id(), Some(b));
        let _ = submissions(&mut model.chat);
        send(&mut model, "for b");
        assert_eq!(prepared_again(&mut model).session_id, Some(b));
        drop(model);
    }
}

#[tokio::test]
async fn a_conversation_that_is_opened_again_stays_so_when_an_answer_comes() {
    let a = SessionId::new();
    let mut model = own_agent(Some(a));
    send(&mut model, "one");
    let id = on_its_way(&model);
    open_session(&mut model, a);
    settle(&mut model, &id, "one", Ok(arrived(a, false)));
    assert_eq!(model.chat.opening_session_id(), Some(a));
    opened(&mut model, a, true);
    assert_eq!(model.chat.attached_session_id(), Some(a));
    drop(model);
}

#[tokio::test]
async fn a_session_that_was_created_meanwhile_belongs_to_its_own_conversation() {
    let (a, b) = (SessionId::new(), SessionId::new());
    for opens in [true, false] {
        let mut model = own_agent(None);
        send(&mut model, "one");
        let id = on_its_way(&model);
        open_session(&mut model, b);
        settle(&mut model, &id, "one", Ok(arrived(a, true)));
        opened(&mut model, b, opens);
        // If the other one does not open, the next message goes into the session of the first.
        let expected = if opens { b } else { a };
        assert_eq!(model.chat.attached_session_id(), Some(expected));
        assert_eq!(model.chat.app.session_id(), Some(expected));
        drop(model);
    }
}

#[tokio::test]
async fn a_skill_for_another_conversation_does_not_take_over_the_shown_one() {
    let (a, b) = (SessionId::new(), SessionId::new());
    let skill = bcode_skill_models::SkillId::new("example");
    let mut model = own_agent(Some(a));
    model.start_root_skill_action(
        crate::effects::SkillActionKind::Invoke,
        skill.clone(),
        String::new(),
    );
    open_session(&mut model, b);
    opened(&mut model, b, true);
    model
        .update(RuntimeEvent::Message(BcodeRuntimeMessage::EffectCompleted(
            Box::new(TuiEffectResult::SkillAction {
                action: crate::effects::SkillActionKind::Invoke,
                skill_id: skill,
                result: Box::new(Ok(crate::effects::SkillActionResult {
                    session_id: a,
                    created_session: None,
                    event_task: None,
                    acceptance: None,
                    committed_agent: None,
                    committed_reasoning_effort_generation: None,
                    event_stream_release: None,
                })),
            }),
        )))
        .unwrap();
    assert_eq!(model.chat.attached_session_id(), Some(b));
    drop(model);
}

#[tokio::test]
async fn a_message_on_its_way_still_holds_back_later_ones_after_a_visit_elsewhere() {
    let (a, b) = (SessionId::new(), SessionId::new());
    // The answer comes after the return, or during the visit.
    for during_the_visit in [false, true] {
        let mut model = own_agent(Some(a));
        send(&mut model, "one");
        let id = on_its_way(&model);
        open_session(&mut model, b);
        opened(&mut model, b, true);
        assert!(!model.chat.app.awaits_receipt());
        if during_the_visit {
            settle(&mut model, &id, "one", Ok(arrived(a, false)));
        }
        open_session(&mut model, a);
        opened(&mut model, a, true);
        let _ = submissions(&mut model.chat);
        send(&mut model, "two");
        if !during_the_visit {
            assert_eq!(submissions(&mut model.chat), NOTHING);
            settle(&mut model, &id, "one", Ok(arrived(a, false)));
        }
        assert_eq!(submissions(&mut model.chat), ["two"]);
        drop(model);
    }
}

#[tokio::test]
async fn a_command_that_has_to_wait_does_not_swallow_what_was_typed_meanwhile() {
    let mut model = own_agent(Some(SessionId::new()));
    send(&mut model, "one");
    send(&mut model, "/skill example now");
    model
        .update(RuntimeEvent::Terminal(Event::Paste("next".into())))
        .unwrap();
    carried_out(
        &mut model,
        "/skill example now",
        crate::slash_commands::SlashCommandOutcome::InvokeSkill {
            skill_id: bcode_skill_models::SkillId::new("example"),
            arguments: "now".into(),
        },
    );
    assert_eq!(model.chat.app.composer().text(), "next");
    assert!(model.chat.app.status().contains("/skill example now"));
    drop(model);
}

#[tokio::test]
async fn the_draft_is_read_also_while_another_conversation_opens_that_then_fails() {
    let b = SessionId::new();
    let mut model = starting(None);
    open_session(&mut model, b);
    model
        .update(RuntimeEvent::Message(BcodeRuntimeMessage::EffectCompleted(
            Box::new(TuiEffectResult::DraftStatusLoaded {
                daemon_connected: true,
                model: None,
                composer_draft: Some("from last time".into()),
                error: None,
            }),
        )))
        .unwrap();
    assert_eq!(model.chat.app.composer().text(), "", "not in the other one");
    opened(&mut model, b, false);
    assert_eq!(model.chat.app.composer().text(), "from last time");
    model.chat.app.replace_composer_with("changed");
    model.draft_autosave.mark_dirty_now();
    let _ = model.chat.pending_effects.drain_runtime();
    crate::chat_loop::start_draft_save(&mut model.chat, &mut model.draft_autosave);
    let effects = model.chat.pending_effects.drain_runtime().0;
    assert!(effects.iter().any(
        |entry| matches!(&entry.effect, TuiEffect::SaveDraft { text, .. } if text == "changed")
    ));
    drop(model);
}

fn ctrl(character: char) -> Event {
    Event::Key(KeyStroke {
        key: KeyCode::Char(character),
        modifiers: bmux_keyboard::Modifiers {
            ctrl: true,
            ..bmux_keyboard::Modifiers::NONE
        },
    })
}

#[tokio::test]
async fn text_for_a_conversation_that_does_not_open_is_not_sent_to_another_one() {
    let (a, b) = (SessionId::new(), SessionId::new());
    // The one shown before comes back, or a new one.
    for before in [Some(a), None] {
        let mut model = own_agent(before);
        open_session(&mut model, b);
        model.loop_state.typed_ahead.push(paste("hello"));
        for event in [enter(), paste("more")] {
            model.update(RuntimeEvent::Terminal(event)).unwrap();
        }
        assert!(model.chat.app.status().contains("What you type is kept"));
        let failed = crate::TuiError::SessionUnavailable {
            session_id: b,
            reason: "gone".into(),
        };
        model
            .update(RuntimeEvent::Message(BcodeRuntimeMessage::EffectCompleted(
                Box::new(crate::effects::TuiEffectResult::SessionOpened {
                    session_id: b,
                    result: Box::new(Err(failed)),
                }),
            )))
            .unwrap();
        assert_eq!(model.chat.attached_session_id(), before);
        assert_eq!(model.chat.app.composer().text(), "hello\nmore");
        assert_eq!(waiting(&model), NOTHING);
        assert_eq!(submissions(&mut model.chat), NOTHING);
        drop(model);
    }
}

#[tokio::test]
async fn bcode_can_be_closed_while_a_view_ends_for_the_next_one() {
    let session_id = SessionId::new();
    for (lost, key) in [(true, 'c'), (false, 'c'), (true, 'd'), (false, 'd')] {
        let between = BetweenViews::default();
        let mut model = next_view(session_id, &between, Vec::new(), GENERATION);
        lose_the_daemon(&mut model, session_id, lost);
        if key == 'd' {
            // With text, this key only clears that, in its turn.
            model.update(RuntimeEvent::Terminal(ctrl(key))).unwrap();
            assert!(between.typed.next().is_some());
            model.chat.app.replace_composer_with("");
        }
        assert!(!model.leaving());
        model.update(RuntimeEvent::Terminal(ctrl(key))).unwrap();
        assert!(model.leaving(), "{key}");
        assert!(crate::runtime::managed_root_closes(&mut model));
        assert!(between.typed.is_empty());
        drop(model);
    }
}

#[tokio::test]
async fn nothing_goes_out_after_the_choice_of_another_agent() {
    use bcode_harness_models::HarnessDeliveryState::NativeAccepted;
    let mut model = started(&[]);
    send(&mut model, "one");
    let request = prepared(&mut model, "");
    let id = request.submission_id.clone();
    dispatch(&mut model, request);
    send(&mut model, "two");
    let _ = submissions(&mut model.chat);
    model.loop_state.execution_picker = Some(crate::ExecutionPickerRequest {
        session_id: model.chat.attached_session_id(),
        unstarted: None,
        draft: "two".into(),
        working_directory: "/workspace".into(),
        current: crate::model_switcher::inventory::CurrentChoice::default(),
        current_effort: None,
        pending: None,
    });
    answer(&mut model, &id, "one", receipt(&id, NativeAccepted));
    assert_eq!(submissions(&mut model.chat), NOTHING);
    input_stopped(&mut model);
    let request = model.loop_state.execution_picker.take().unwrap();
    assert_eq!(request.draft, "two");
    drop(model);
}

#[tokio::test]
async fn what_the_agent_asks_comes_before_what_was_typed_ahead() {
    use bcode_harness_models::HarnessInteractionKind::{Approval, Question};
    for kind in [Approval, Question] {
        let session_id = SessionId::new();
        let between = BetweenViews::default();
        for event in [paste("yes"), enter()] {
            between.typed.push(event);
        }
        let history = crate::managed_progress_tests::asked(session_id, kind);
        let mut model = next_view(session_id, &between, history, GENERATION);
        assert!(!between.typed.is_empty(), "{kind:?}");
        assert_eq!(submissions(&mut model.chat), NOTHING);
        assert_eq!(waiting(&model), NOTHING);

        // The connection breaks before it is answered: the text may have been a part of the answer.
        lose_the_daemon(&mut model, session_id, false);
        end(&mut model, &between);
        drop(model);
        let mut model = next_view(session_id, &between, Vec::new(), GENERATION);
        assert_eq!(model.chat.app.composer().text(), "stored long agoyes\n");
        assert_eq!(submissions(&mut model.chat), NOTHING);
        drop(model);
    }
}

#[path = "agent_resume_tests.rs"]
mod agent_resume;

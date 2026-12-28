//! A conversation whose agent starts slowly: what happens in which order, on a simulated clock.

use super::{BcodeRuntimeMessage, BcodeRuntimeModel};
use crate::agent_start::{AgentStart, StartedAgent};
use crate::chat_loop::{ChatLoopState, TuiRuntimeSettings};
use crate::effects::TuiEffect;
use crate::pending_submission::PendingSubmissionState;
use crate::session_flow::{ActiveChat, AgentCatalog, ChatSessionAttachment};
use bcode_session_models::SessionId;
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

/// The conversation of "Example", with no daemon behind it.
fn starting(start: Option<AgentStart>) -> BcodeRuntimeModel {
    let mut chat = chat(None);
    chat.app.begin_agent_start("Example".into(), "Large".into());
    let settings = TuiRuntimeSettings::bootstrap(std::path::PathBuf::from("."), &[]);
    chat.app
        .set_effective_keymap(settings.keymap().shared_registry());
    let mut state = ChatLoopState::new_access(None, None, None, false);
    state.agent_start = start;
    BcodeRuntimeModel::new(chat, settings, state)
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
    let (input_stop, (runtime, handle)) = {
        let model = starting(Some(start));
        let input_stop = Arc::clone(&model.loop_state.input_stop);
        (input_stop, super::runtime(&mut terminal, model))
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
    // The last key is read at the very moment at which reading stops.
    let last_key = handle.clone();
    let stop = async move {
        last_key
            .send_terminal(Event::Paste("notyetsent".into()))
            .await
            .unwrap();
    };
    let run = super::run_with_input(Box::pin(runtime.run()), handle, input_stop, stop);
    let output = tokio::select! {
        output = run => output,
        () = user => unreachable!("the user waits"),
    };
    assert!(begun.elapsed() >= SLOW);
    let mut model = output.unwrap_or_else(|_| panic!("the root ends")).program;
    assert_eq!(model.loop_state.started_agent, Some(started));
    assert_eq!(waiting(&model), ["firstmessage", "secondmessage"]);
    assert_eq!(model.chat.app.composer().text(), "notyetsent");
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
        .update(RuntimeEvent::Message(
            BcodeRuntimeMessage::AgentStartSettled(Err("the program is missing".into())),
        ))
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

#[test]
fn waiting_messages_reach_the_agent_once_each_and_in_order() {
    let owner = SessionId::new();
    let mut chat = chat(Some(owner));
    chat.app.set_managed_execution(owner);
    for text in ["one", "two", "three"] {
        chat.app.hold_message(text.into());
    }
    let release = |chat: &mut ActiveChat| {
        crate::composer_flow::release_waiting_message(
            std::path::Path::new("."),
            crate::TuiLaunchOptions::default(),
            chat,
        )
    };
    assert!(release(&mut chat));
    assert!(!release(&mut chat), "the first is on its way");
    assert_eq!(submissions(&mut chat), ["one"]);
    // The agent works on the first, so its queue takes the second.
    let sent = |chat: &ActiveChat| chat.app.staged_submission().unwrap().id().clone();
    let first = sent(&chat);
    chat.app.acknowledge_managed_composer(&first);
    assert!(release(&mut chat));
    assert_eq!(submissions(&mut chat), ["two"]);
    let second = sent(&chat);
    chat.app.mark_managed_queued(&second);
    assert!(release(&mut chat));
    assert_eq!(submissions(&mut chat), ["three"]);
    let third = sent(&chat);
    chat.app.acknowledge_managed_composer(&third);
    assert!(!release(&mut chat));
    assert_eq!(submissions(&mut chat), [] as [&str; 0]);
    drop(chat);
}

#[test]
fn a_message_that_does_not_go_out_holds_back_the_later_ones() {
    let owner = SessionId::new();
    let mut chat = chat(Some(owner));
    chat.app.set_managed_execution(owner);
    chat.app.hold_message("one".into());
    chat.app.hold_message("two".into());
    chat.app.replace_composer_with("three");
    assert!(chat.app.stage_waiting_message());
    assert_eq!(chat.app.unsent_text(), "two\n\nthree");
    let failed = chat.app.staged_submission().unwrap().id().clone();
    chat.app.acknowledge_managed_composer(&failed);
    chat.app.return_waiting_to_composer(Some("one"));
    assert_eq!(chat.app.composer().text(), "one\n\ntwo\n\nthree");
    assert!(!chat.app.has_waiting_messages());
    drop(chat);
}

#[tokio::test]
async fn a_start_that_ends_without_an_answer_is_not_called_failed_for_sure() {
    let start = AgentStart::begin("Example".into(), "Large".into(), async {
        panic!("the start breaks off");
    });
    let reason = start.settled().await.unwrap_err();
    assert!(reason.contains("Sessions"), "{reason}");
}

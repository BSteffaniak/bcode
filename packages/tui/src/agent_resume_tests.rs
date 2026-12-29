//! An agent that is resumed behind its conversation, by this window or another one.

use super::*;
use crate::between_views::Carried;

const NOBODY: [&str; 0] = [];

/// An ordinary view of a session, as another window has it while this one resumes the agent.
fn ordinary(session_id: SessionId) -> BcodeRuntimeModel {
    let mut model = own_agent(Some(session_id));
    let nowhere = bcode_ipc::IpcEndpoint::unix_socket("/nonexistent/bcode");
    let client = bcode_client::BcodeClient::new(nowhere);
    *model.loop_state = ChatLoopState::new(&client, &client, false);
    model
}

fn refused(code: &str) -> bcode_client::ClientError {
    bcode_client::ClientError::Server {
        code: code.into(),
        message: String::new(),
    }
}

/// Enter may come before it is known here that an agent starts. The daemon knows, and refuses.
#[tokio::test]
async fn a_message_that_was_refused_because_the_agent_starts_waits_for_it() {
    let session_id = SessionId::new();
    let mut model = ordinary(session_id);
    send(&mut model, "one");
    send(&mut model, "two");
    assert_eq!(submissions(&mut model.chat), ["one"]);
    let id = on_its_way(&model);
    let starting = refused(bcode_plugin_sdk::managed_session::SESSION_STARTING);
    settle(&mut model, &id, "one", Err(starting));
    assert!(model.chat.app.agent_is_starting());
    assert_eq!(waiting(&model), ["one", "two"]);
    assert_eq!(submissions(&mut model.chat), NOBODY);
    agent_ready(&mut model);
    input_stopped(&mut model);
    let left = crate::runtime::left_root(&mut model, &Carried::default());
    assert_eq!(left, (Some(session_id), Some(2)), "both go along");
    drop(model);
}

#[tokio::test]
async fn a_message_that_was_refused_for_want_of_a_model_comes_back() {
    let mut model = ordinary(SessionId::new());
    send(&mut model, "one");
    send(&mut model, "two");
    let id = on_its_way(&model);
    let _ = submissions(&mut model.chat);
    let gone = refused(bcode_plugin_sdk::managed_session::SESSION_MODEL_REQUIRED);
    settle(&mut model, &id, "one", Err(gone));
    assert_eq!(model.chat.app.composer().text(), "one\n\ntwo");
    assert_eq!(waiting(&model), NOBODY);
    assert_eq!(model.chat.app.pending_submissions(), []);
    assert_eq!(submissions(&mut model.chat), NOBODY);
    assert!(model.chat.app.status().contains("/model"));
    drop(model);
}

#[tokio::test]
async fn a_refusal_for_a_conversation_that_was_left_tells_the_text() {
    let mut model = ordinary(SessionId::new());
    send(&mut model, "one");
    let id = on_its_way(&model);
    let other = SessionId::new();
    open_session(&mut model, other);
    opened(&mut model, other, true);
    let starting = refused(bcode_plugin_sdk::managed_session::SESSION_STARTING);
    settle(&mut model, &id, "one", Err(starting));
    assert!(!model.chat.app.agent_is_starting());
    let is_told =
        (model.chat.app.ephemeral_notices()).any(|notice| notice.text().contains("message: one"));
    assert!(is_told);
    drop(model);
}

/// Whether somebody has the message on its way is not known before its answer.
#[tokio::test]
async fn the_handover_waits_for_the_answer_to_a_message() {
    let mut model = ordinary(SessionId::new());
    send(&mut model, "one");
    let id = on_its_way(&model);
    model.chat.app.begin_agent_start(chosen());
    agent_ready(&mut model);
    assert!(!stopping(&model));
    let starting = refused(bcode_plugin_sdk::managed_session::SESSION_STARTING);
    settle(&mut model, &id, "one", Err(starting));
    assert!(stopping(&model));
    assert_eq!(waiting(&model), ["one"]);
    drop(model);
}

#[tokio::test]
async fn an_agent_that_was_left_does_not_take_over_a_conversation_that_waits_for_another() {
    // It is ready after the user left it, or before, while the list of sessions is open.
    for ready_before in [false, true] {
        let mut model = starting(None);
        let ready = settled(
            &model,
            Ok(StartedAgent {
                session_id: SessionId::new(),
                target: None,
            }),
        );
        let deliver = |model: &mut BcodeRuntimeModel, ready| {
            model.update(RuntimeEvent::Message(ready)).unwrap();
        };
        let mut ready = Some(ready);
        if ready_before {
            model.loop_state.open_session_picker(&mut model.chat);
            nothing_happens(&mut model);
            deliver(&mut model, ready.take().unwrap());
            assert!(model.loop_state.started_agent.is_some());
            let escape = Event::Key(KeyStroke::simple(KeyCode::Escape));
            // The other session is there by the time at which the list is closed.
            model.chat.app.begin_agent_start(chosen());
            model.update(RuntimeEvent::Terminal(escape)).unwrap();
        } else {
            model.chat.app.begin_agent_start(chosen());
            deliver(&mut model, ready.take().unwrap());
        }
        send(&mut model, "for the other");
        assert!(model.loop_state.started_agent.is_none());
        input_stopped(&mut model);
        assert_eq!(model.loop_state.handed_over, None);
        assert!(model.chat.app.agent_is_starting());
        assert_eq!(waiting(&model), ["for the other"]);
        agent_ready(&mut model);
        assert!(stopping(&model), "its own agent takes over");
        drop(model);
    }
}

/// The agent ended while "one" was on its way: the resume goes on behind the open view.
#[tokio::test]
async fn a_message_in_doubt_and_later_text_survive_a_resume() {
    for outcome in [
        Ok(StartedAgent {
            session_id: SessionId::new(),
            target: None,
        }),
        Err("The agent is not signed in.".to_owned()),
    ] {
        let mut model = started(&[]);
        let session_id = model.chat.attached_session_id().unwrap();
        read_history(&mut model, session_id, true).await;
        model.loop_state.resume_outcome_for_test = Some(outcome.clone());
        send(&mut model, "one");
        let request = prepared(&mut model, "");
        let id = request.submission_id.clone();
        dispatch(&mut model, request);
        lose_the_daemon(&mut model, session_id, true);
        assert!(model.chat.app.agent_is_starting());
        assert!(!stopping(&model), "this view goes on");
        send(&mut model, "two");
        model
            .update(RuntimeEvent::Terminal(paste("three")))
            .unwrap();
        assert_eq!(waiting(&model), ["two"], "typing is not frozen");
        assert_eq!(model.chat.app.composer().text(), "three");
        let end_of_start = settled(&model, outcome.clone());
        model.update(RuntimeEvent::Message(end_of_start)).unwrap();
        assert!(stopping(&model));
        input_stopped(&mut model);
        assert!(model.leaving());
        let between = BetweenViews::default();
        end(&mut model, &between);
        assert!(!crate::runtime::managed_root_closes(&mut model));
        drop(model);
        let left = between.carried.take();
        let in_doubt = left.in_doubt.as_ref().expect("nobody knows of it yet");
        assert_eq!(in_doubt.request.request_id, id.0);
        assert_eq!(left.waiting.len(), 1);
        assert_eq!(left.draft.as_deref(), Some("three"));
    }
}

#[tokio::test]
async fn the_session_list_takes_no_keys_from_before_it() {
    let mut model = starting(None);
    model.loop_state.typed_ahead.push(enter());
    let start = crate::SessionListStart::default();
    (model.loop_state).open_session_picker_because(&mut model.chat, start.reason);
    assert!(model.loop_state.typed_ahead.is_empty());
    nothing_happens(&mut model);
    assert!(model.loop_state.has_session_picker());
    drop(model);
}

#[test]
fn what_a_view_without_an_agent_begins_with_is_all_in_its_composer() {
    let left = LeftBehind::written(vec!["one".into(), "two".into()], Some("three".into()));
    let (text, doubtful) = crate::runtime::text_and_doubt(left);
    assert_eq!(text.as_deref(), Some("one\n\ntwo\n\nthree"));
    assert_eq!(doubtful, None);
    let nothing = LeftBehind::written(Vec::new(), Some(" ".into()));
    assert_eq!(crate::runtime::text_and_doubt(nothing), (None, None));
}

use super::super::super::app::BmuxApp;
use super::super::super::effects::{ScheduledEffect, TuiEffect, TuiEffectResult};
use super::super::super::timeline_dialog::TimelineEntry;
use super::super::BcodeRuntimeModel;
use super::{milestone_root_complete, milestone_root_open, root_test_model_with_history};
use bcode_client::ClientError;
use bcode_session_models::{SessionId, SessionInputHistoryEntry, SessionInputHistoryPage};
use bmux_keyboard::{KeyCode, KeyStroke};

fn prompts(sequences: std::ops::Range<u64>) -> Vec<SessionInputHistoryEntry> {
    sequences
        .map(|sequence| SessionInputHistoryEntry {
            sequence,
            timestamp_ms: sequence,
            text: format!("prompt {sequence}"),
        })
        .collect()
}

/// A session with `loaded` prompts, and older ones if the first is not number 1.
fn model(loaded: std::ops::Range<u64>) -> (BcodeRuntimeModel, SessionId) {
    let session = SessionId::new();
    let mut model = root_test_model_with_history(session, &[]);
    let older_before = (loaded.start > 1).then_some(loaded.start);
    model.chat.app =
        BmuxApp::new_with_recent_prompts(Some(session), &[], &prompts(loaded), older_before);
    // Otherwise the draft wraps, and Up moves within it.
    let area = bmux_tui::geometry::Rect::new(0, 0, 40, 3);
    model.chat.app.set_composer_content_area(area);
    (model, session)
}

fn press(model: &mut BcodeRuntimeModel, key: KeyCode) {
    let event = bmux_tui::event::Event::Key(KeyStroke::simple(key));
    bmux_tui_runtime::Program::update(model, bmux_tui_runtime::RuntimeEvent::Terminal(event))
        .expect("key");
}

/// The page that the model asked for since the last call.
fn requested(model: &mut BcodeRuntimeModel) -> Option<u64> {
    let (effects, _) = model.chat.pending_effects.drain_runtime();
    let pages: Vec<_> = effects
        .into_iter()
        .filter_map(|ScheduledEffect { effect, .. }| match effect {
            TuiEffect::LoadInputHistory { before, .. } => Some(before),
            _ => None,
        })
        .collect();
    assert!(pages.len() <= 1, "one page at a time");
    pages.first().copied()
}

/// Answer a request with the prompts `from..before`.
fn answer(model: &mut BcodeRuntimeModel, session_id: SessionId, from: u64, before: u64) {
    let result = Ok(SessionInputHistoryPage {
        entries: prompts(from..before),
        older_before: (from > 1).then_some(from),
    });
    milestone_root_complete(
        model,
        TuiEffectResult::InputHistoryLoaded {
            session_id,
            before,
            result,
        },
    );
}

fn fail(model: &mut BcodeRuntimeModel, session_id: SessionId, before: u64) {
    milestone_root_complete(
        model,
        TuiEffectResult::InputHistoryLoaded {
            session_id,
            before,
            result: Err(ClientError::UnexpectedResponse),
        },
    );
}

fn composer(model: &BcodeRuntimeModel) -> &str {
    model.chat.app.composer().text()
}

#[tokio::test]
async fn steps_back_past_the_loaded_prompts_are_taken_when_their_page_arrives() {
    let (mut model, session) = model(10..12);
    model.chat.app.replace_composer_with("draft");
    press(&mut model, KeyCode::Up);
    assert_eq!(composer(&model), "prompt 11");
    assert_eq!(model.chat.app.status(), "input history 1 back");
    assert_eq!(requested(&mut model), Some(10));

    press(&mut model, KeyCode::Up);
    for _ in 0..3 {
        press(&mut model, KeyCode::Up);
        assert_eq!(composer(&model), "prompt 10");
    }
    press(&mut model, KeyCode::Down);
    assert_eq!(model.chat.app.status(), "loading older input history…");
    assert_eq!(requested(&mut model), None);
    answer(&mut model, session, 1, 10);
    assert_eq!(composer(&model), "prompt 8");
    assert_eq!(model.chat.app.status(), "input history 8/11");

    // All prompts are there, so that going on is as if they always were.
    for _ in 0..4 {
        press(&mut model, KeyCode::Down);
    }
    assert_eq!(composer(&model), "draft");
    assert_eq!(requested(&mut model), None);
}

#[tokio::test]
async fn typing_while_a_page_loads_keeps_the_text() {
    // The newest prompt was too long to come with the attachment.
    let (mut model, session) = model(10..10);
    model.chat.app.replace_composer_with("draft");
    press(&mut model, KeyCode::Up);
    assert_eq!(composer(&model), "draft");
    assert_eq!(requested(&mut model), Some(10));
    press(&mut model, KeyCode::Char('!'));
    answer(&mut model, session, 1, 10);
    assert_eq!(composer(&model), "draft!");

    press(&mut model, KeyCode::Up);
    assert_eq!(composer(&model), "prompt 9");
    press(&mut model, KeyCode::Down);
    assert_eq!(composer(&model), "draft!");
}

#[tokio::test]
async fn a_page_that_fails_to_load_is_reported_and_asked_for_again() {
    let (mut model, session) = model(10..10);
    model.chat.app.replace_composer_with("draft");
    press(&mut model, KeyCode::Up);
    assert_eq!(requested(&mut model), Some(10));
    fail(&mut model, session, 10);
    let status = model.chat.app.status();
    assert!(status.contains("Older input history unavailable"), "{status}");
    assert_eq!(composer(&model), "draft");
    assert_eq!(requested(&mut model), None);

    press(&mut model, KeyCode::Up);
    assert_eq!(requested(&mut model), Some(10));
    // Not an answer to this request.
    answer(&mut model, SessionId::new(), 1, 10);
    answer(&mut model, session, 1, 9);
    assert_eq!(composer(&model), "draft");
    answer(&mut model, session, 1, 10);
    assert_eq!(composer(&model), "prompt 9");
}

fn selected(model: &BcodeRuntimeModel) -> Option<u64> {
    let dialog = model.loop_state.timeline_dialog_for_test()?;
    dialog.selected_entry().map(TimelineEntry::sequence)
}

#[tokio::test]
async fn the_timeline_loads_older_prompts_and_keeps_its_selection() {
    let (mut model, session) = model(200..300);
    milestone_root_open(&mut model);
    assert_eq!(requested(&mut model), None);
    for _ in 0..8 {
        press(&mut model, KeyCode::PageUp);
    }
    assert_eq!(selected(&model), Some(219));
    assert_eq!(requested(&mut model), Some(200));
    answer(&mut model, session, 100, 200);
    assert_eq!(selected(&model), Some(219));
    assert_eq!(requested(&mut model), None);

    // Home goes on to the first prompt of the session.
    press(&mut model, KeyCode::Home);
    assert_eq!(requested(&mut model), Some(100));
    answer(&mut model, session, 50, 100);
    assert_eq!(selected(&model), Some(50));
    assert_eq!(requested(&mut model), Some(50));
    answer(&mut model, session, 1, 50);
    assert_eq!(selected(&model), Some(1));
    assert_eq!(requested(&mut model), None);
    press(&mut model, KeyCode::End);
    assert_eq!(selected(&model), Some(299));
}

#[tokio::test]
async fn a_prompt_page_leaves_a_milestone_page_alone() {
    let (mut model, session) = model(10..12);
    milestone_root_open(&mut model);
    press(&mut model, KeyCode::Up);
    assert_eq!(requested(&mut model), Some(10));
    press(&mut model, KeyCode::Char('m'));
    answer(&mut model, session, 1, 10);
    assert_eq!(selected(&model), None);
    press(&mut model, KeyCode::Char('p'));
    press(&mut model, KeyCode::Home);
    assert_eq!(selected(&model), Some(1));
}

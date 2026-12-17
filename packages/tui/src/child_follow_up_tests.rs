use super::{paint_focused_owner_for_root_test, root_test_model_with_history};
use crate::root_program::BcodeRuntimeModel;
use bcode_session_models::{SessionChildPage, SessionId};
use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_tui::{event::Event, geometry::Rect, terminal::Terminal};

fn model_with_children() -> BcodeRuntimeModel {
    let parent = SessionId::new();
    let mut model = root_test_model_with_history(parent, &[]);
    model.chat.app.replace_composer_with("parent draft");
    let children = (0..2)
        .map(|_| {
            let mut child = crate::tests::session_summary(SessionId::new());
            child.parent_id = Some(parent);
            child
        })
        .collect();
    model.chat.app.apply_monitor_children(
        parent,
        &SessionChildPage {
            children,
            next_after: None,
            complete: true,
            issues: vec![],
        },
    );
    model.chat.app.open_child_panel();
    // These summaries have no activity, so their group starts collapsed.
    model.chat.app.monitor_toggle_tree();
    assert!(model.chat.app.selected_monitor_session().is_some());
    model.follow_up_workspace_session();
    assert_eq!(
        model.loop_state.foreground(),
        Some(crate::foreground::Foreground::ChildFollowUp)
    );
    model
}

fn paint(model: &mut BcodeRuntimeModel, width: u16) -> String {
    let mut bytes = Vec::new();
    let mut terminal = Terminal::new(&mut bytes, Rect::new(0, 0, width, 26));
    paint_focused_owner_for_root_test(model, &mut terminal);
    crate::tests::rendered_text(terminal.retained_buffer().unwrap())
}

fn key(code: KeyCode) -> Event {
    Event::Key(KeyStroke::simple(code))
}

#[tokio::test]
async fn review_requires_visible_destination_and_schedules_once_without_touching_parent() {
    let mut model = model_with_children();
    let child = model.chat.app.selected_monitor_session().unwrap();
    model.route_terminal_event(Event::Paste("next 子 👩‍💻 e\u{301}".into()));
    model.route_terminal_event(key(KeyCode::Enter));
    assert!(model.take_child_follow_up_command().is_none());
    paint(&mut model, 12);
    model.route_terminal_event(key(KeyCode::Enter));
    assert!(model.take_child_follow_up_command().is_none());
    let review = paint(&mut model, 100);
    assert!(review.contains(&format!("To child: {child}")));
    assert!(review.contains("next 子"));
    assert!(review.contains("confirm send as user"));
    model.route_terminal_event(key(KeyCode::Enter));
    assert!(model.take_child_follow_up_command().is_some());
    model.route_terminal_event(key(KeyCode::Enter));
    assert!(model.take_child_follow_up_command().is_none());
    model.finish_child_follow_up(&bcode_session_models::SubmissionId("stale".into()), Ok(()));
    assert!(model.loop_state.modal_foreground());
    assert_eq!(model.chat.app.composer().text(), "parent draft");
    drop(model);
}

#[tokio::test]
async fn selection_change_cannot_redirect_confirmation() {
    let mut model = model_with_children();
    let child = model.chat.app.selected_monitor_session().unwrap();
    model.route_terminal_event(Event::Paste("child note".into()));
    model.route_terminal_event(key(KeyCode::Enter));
    paint(&mut model, 100);
    model.chat.app.move_monitor_selection(true);
    assert_ne!(model.chat.app.selected_monitor_session(), Some(child));
    model.route_terminal_event(key(KeyCode::Enter));
    assert!(model.take_child_follow_up_command().is_none());
    assert!(paint(&mut model, 100).contains("not sent"));
    model.route_terminal_event(key(KeyCode::Escape));
    assert!(!model.loop_state.modal_foreground());
    assert_eq!(model.chat.app.composer().text(), "parent draft");
    drop(model);
}

#[tokio::test]
async fn blank_and_cancel_never_submit() {
    let mut model = model_with_children();
    model.route_terminal_event(Event::Paste("  ".into()));
    model.route_terminal_event(key(KeyCode::Enter));
    assert!(paint(&mut model, 100).contains("review"));
    model.route_terminal_event(key(KeyCode::Char('x')));
    model.route_terminal_event(key(KeyCode::Enter));
    model.route_terminal_event(key(KeyCode::Escape));
    model.route_terminal_event(key(KeyCode::Escape));
    assert!(model.take_child_follow_up_command().is_none());
    assert!(!model.loop_state.modal_foreground());
    assert_eq!(model.chat.app.composer().text(), "parent draft");
    drop(model);
}

#[tokio::test]
async fn follow_up_owns_escape_over_a_new_parent_permission() {
    let mut model = model_with_children();
    model.loop_state.permission_dialog = Some(
        crate::permission_dialog::PermissionDialogState::new(super::sample_batch_permission()),
    );
    model.route_terminal_event(Event::Paste("child note".into()));
    model.route_terminal_event(key(KeyCode::Enter));
    assert!(paint(&mut model, 100).contains("confirm send as user"));
    model.route_terminal_event(Event::Resize(bmux_tui::geometry::Size::new(12, 4)));
    model.route_terminal_event(key(KeyCode::Enter));
    assert!(model.take_child_follow_up_command().is_none());
    // Exercise the runtime's permission shortcuts as well as the dialog handler.
    for expected in [
        crate::foreground::Foreground::ChildFollowUp,
        crate::foreground::Foreground::Permission,
    ] {
        bmux_tui_runtime::Program::update(
            &mut model,
            bmux_tui_runtime::RuntimeEvent::Terminal(key(KeyCode::Escape)),
        )
        .unwrap();
        assert_eq!(model.loop_state.foreground(), Some(expected));
    }
    assert!(model.loop_state.child_follow_up.is_none());
    assert!(
        model
            .loop_state
            .permission_dialog
            .as_ref()
            .unwrap()
            .pending_decline()
            .is_none()
    );
    assert_eq!(model.chat.app.composer().text(), "parent draft");
    drop(model);
}

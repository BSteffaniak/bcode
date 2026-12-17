//! Product-boundary child monitor tests: canonical event, projection, render and input routing.
use super::tests::root_test_model_with_history;
use bcode_session_models::SessionId;
use bmux_tui::event::Event;
use bmux_tui::geometry::{Point, Rect, Size};
use bmux_tui::terminal::Terminal;
use bmux_tui_runtime::{Presenter, Program, RuntimeEvent};

use super::{BcodeRuntimeMessage, BcodeRuntimeModel};

fn child_summary(
    id: SessionId,
    parent_id: Option<SessionId>,
) -> bcode_session_models::SessionSummary {
    bcode_session_models::SessionSummary {
        origin: None,
        id,
        parent_id,
        name: None,
        explicit_name: None,
        derived_title: None,
        automatic_title: None,
        automatic_title_source_sequence: None,
        title_source: bcode_session_models::SessionTitleSource::Explicit,
        client_count: 0,
        created_at_ms: 1,
        updated_at_ms: 2,
        working_directory: "/tmp/bcode-tui-test".into(),
        import: None,
        execution: None,
        location: None,
    }
}

#[tokio::test]
async fn maximal_monitor_and_picker_watch_admission_preserves_every_selected_window() {
    use bcode_session_models::{SessionActivityState, SessionChildPage};
    let root = SessionId::new();
    let mut model = root_test_model_with_history(root, &[]);
    let branches: Vec<_> = (0..7)
        .map(|_| child_summary(SessionId::new(), Some(root)))
        .collect();
    model.chat.app.apply_monitor_children(
        root,
        &SessionChildPage {
            children: branches.clone(),
            next_after: None,
            complete: true,
            issues: vec![],
        },
    );
    let initial = model.desired_child_watch_scope().unwrap();
    assert_eq!(initial.children.len(), 8);
    let mut snapshot = watch_snapshot(&initial, SessionId::new(), SessionActivityState::Idle);
    snapshot.children[0].as_mut().unwrap().children = branches;
    for page in snapshot.activity.iter_mut().flatten() {
        page.next_after = Some(SessionId::new());
    }
    model
        .chat
        .app
        .apply_child_watch_snapshot(&initial, snapshot);
    let monitor = model.desired_child_watch_scope().unwrap();
    assert_eq!(monitor.activity.len(), 16);
    let mut picker = crate::session_picker::SessionPickerApp::new(Vec::new());
    let mut picker_windows = Vec::new();
    for _ in 0..4 {
        let id = SessionId::new();
        picker.retain_child_watch_window(id, None);
        picker_windows.push(bcode_session_models::SessionChildQuery {
            parent_id: id,
            after: None,
            limit: 64,
        });
    }
    model.loop_state.install_child_watch_picker_for_test(picker);
    let combined = model.desired_child_watch_scope().unwrap();
    drop(model);
    assert_eq!(combined.children.len(), 12);
    assert_eq!(combined.activity.len(), 20);
    for query in monitor.children.iter().chain(&picker_windows) {
        assert!(combined.children.contains(query));
    }
    let admitted = crate::effects::activity_watch_batches(&combined);
    assert!(admitted.len() > 1);
    let mut activity = Vec::new();
    let mut children = Vec::new();
    for scope in admitted {
        let candidates: usize = scope
            .activity
            .iter()
            .map(|target| target.query.limit + 1)
            .sum::<usize>()
            + scope
                .children
                .iter()
                .map(|query| query.limit)
                .sum::<usize>();
        assert!(candidates <= 512);
        assert!(scope.activity.len() <= 16);
        assert!(scope.children.len() <= 8);
        assert!(
            scope
                .activity
                .iter()
                .all(|target| (1..=128).contains(&target.query.limit))
        );
        assert!(
            scope
                .children
                .iter()
                .all(|query| (1..=128).contains(&query.limit))
        );
        activity.extend(scope.activity);
        children.extend(scope.children);
    }
    assert_eq!(
        activity, combined.activity,
        "no activity window starved by admission"
    );
    assert_eq!(
        children, combined.children,
        "no loaded relationship window starved by admission"
    );
}

fn watch_snapshot(
    scope: &bcode_session_models::SessionActivityWatchScope,
    child: SessionId,
    state: bcode_session_models::SessionActivityState,
) -> bcode_session_models::SessionActivityWatchSnapshot {
    use bcode_session_models::{
        SessionActivity, SessionActivityCoverage, SessionActivityPage, SessionActivityState,
        SessionChildPage,
    };
    bcode_session_models::SessionActivityWatchSnapshot {
        activity: scope
            .activity
            .iter()
            .map(|target| {
                Ok(SessionActivityPage {
                    own: SessionActivity {
                        session_id: target.session_id,
                        parent_id: None,
                        states: vec![SessionActivityState::Idle],
                        evidence: None,
                    },
                    descendants: vec![SessionActivity {
                        session_id: child,
                        parent_id: Some(target.session_id),
                        states: vec![state],
                        evidence: None,
                    }],
                    next_after: None,
                    coverage: SessionActivityCoverage::Complete,
                    observed_at_ms: 1,
                    issues: Vec::new(),
                })
            })
            .collect(),
        children: scope
            .children
            .iter()
            .map(|_| {
                Ok(SessionChildPage {
                    children: Vec::new(),
                    next_after: None,
                    complete: true,
                    issues: Vec::new(),
                })
            })
            .collect(),
        glance: Vec::new(),
    }
}

#[tokio::test]
async fn pushed_activity_updates_closed_monitor_attention_and_reset_removes_old_work() {
    use bcode_session_models::{
        SessionActivityState, SessionActivityWatchDelivery, SessionActivityWatchHandle,
        SessionActivityWatchUpdate,
    };
    let root = SessionId::new();
    let child = SessionId::new();
    let mut model = root_test_model_with_history(root, &[]);
    let scope = model.desired_child_watch_scope().expect("attached scope");
    model.child_watch_scope = Some(scope.clone());
    model.child_watch_navigation = Some(model.chat.app.child_watch_navigation());
    model.child_watch_generation = 7;
    let handle = SessionActivityWatchHandle {
        watch_id: SessionId::new(),
        epoch: SessionId::new(),
    };
    for (sequence, state, update) in [
        (
            0,
            SessionActivityState::PermissionWait,
            SessionActivityWatchUpdate::Initial,
        ),
        (
            1,
            SessionActivityState::InputWait,
            SessionActivityWatchUpdate::Changed,
        ),
        (
            2,
            SessionActivityState::Failed,
            SessionActivityWatchUpdate::Reset,
        ),
    ] {
        let snapshot = watch_snapshot(&scope, child, state);
        bmux_tui_runtime::Program::update(
            &mut model,
            bmux_tui_runtime::RuntimeEvent::Message(super::BcodeRuntimeMessage::ChildWatch {
                generation: 7,
                result: Ok(SessionActivityWatchDelivery {
                    handle,
                    sequence,
                    update,
                    snapshot,
                }),
            }),
        )
        .expect("push admitted");
        assert!(!model.chat.app.child_panel_open());
        let label = model.chat.app.child_activity_text();
        assert!(
            label.contains(if sequence < 2 {
                "1 waiting"
            } else {
                "1 failed"
            }),
            "{label}"
        );
    }
    let unchanged = model.desired_child_watch_scope();
    let mut snapshot = watch_snapshot(&scope, child, SessionActivityState::Failed);
    for page in snapshot.activity.iter_mut().flatten() {
        page.observed_at_ms = 999;
    }
    model.chat.app.apply_child_watch_snapshot(&scope, snapshot);
    assert_eq!(
        model.desired_child_watch_scope(),
        unchanged,
        "timestamps never reopen a scope"
    );
    drop(model);
}

#[tokio::test]
async fn old_watch_scope_cannot_overwrite_new_navigation_even_back_to_same_session() {
    use bcode_session_models::{
        SessionActivityState, SessionActivityWatchDelivery, SessionActivityWatchHandle,
        SessionActivityWatchUpdate,
    };
    let root = SessionId::new();
    let mut model = root_test_model_with_history(root, &[]);
    let scope = model.desired_child_watch_scope().unwrap();
    model.child_watch_scope = Some(scope.clone());
    model.child_watch_navigation = Some(model.chat.app.child_watch_navigation());
    model.child_watch_generation = 3;
    let summary = child_summary(root, None);
    let mut other = summary.clone();
    other.id = SessionId::new();
    model.chat.app.apply_session_summary(&other);
    model.chat.app.apply_session_summary(&summary);
    bmux_tui_runtime::Program::update(
        &mut model,
        bmux_tui_runtime::RuntimeEvent::Message(super::BcodeRuntimeMessage::ChildWatch {
            generation: 3,
            result: Ok(SessionActivityWatchDelivery {
                handle: SessionActivityWatchHandle {
                    watch_id: SessionId::new(),
                    epoch: SessionId::new(),
                },
                sequence: 0,
                update: SessionActivityWatchUpdate::Initial,
                snapshot: watch_snapshot(&scope, SessionId::new(), SessionActivityState::Running),
            }),
        }),
    )
    .expect("old delivery discarded");
    assert!(!model.chat.app.child_activity_text().contains("1 running"));
    drop(model);
}

/// Each window reports every session under its one canonical parent, as the daemon
/// does: the leaf belongs to the branch in both windows, and the root window also
/// reports the branch itself. The generic fixture names the window's own session as
/// the leaf's parent; with two windows those claims contradict each other, and the
/// window applied last (decided by random session ids) would win.
fn report_canonical_parents(
    scope: &bcode_session_models::SessionActivityWatchScope,
    snapshot: &mut bcode_session_models::SessionActivityWatchSnapshot,
    root: SessionId,
    branch: SessionId,
) {
    for (target, page) in scope.activity.iter().zip(&mut snapshot.activity) {
        let page = page.as_mut().unwrap();
        for descendant in &mut page.descendants {
            descendant.parent_id = Some(branch);
        }
        if target.session_id == branch {
            page.own.parent_id = Some(root);
        } else if target.session_id == root {
            page.descendants.insert(
                0,
                bcode_session_models::SessionActivity {
                    session_id: branch,
                    parent_id: Some(root),
                    states: vec![bcode_session_models::SessionActivityState::Idle],
                    evidence: None,
                },
            );
        }
    }
}

#[tokio::test]
async fn expanded_and_collapsed_loaded_branch_receives_push_and_reconnect_resnapshot() {
    use bcode_session_models::{
        SessionActivityState, SessionActivityWatchDelivery, SessionActivityWatchHandle,
        SessionActivityWatchUpdate, SessionChildPage,
    };
    let root = SessionId::new();
    let branch = SessionId::new();
    let leaf = SessionId::new();
    let mut model = root_test_model_with_history(root, &[]);
    let branch_summary = child_summary(branch, Some(root));
    model.chat.app.apply_monitor_children(
        root,
        &SessionChildPage {
            children: vec![branch_summary.clone()],
            next_after: None,
            complete: true,
            issues: vec![],
        },
    );
    model.chat.app.monitor_toggle_tree();
    model.chat.app.select_monitor_session(branch);
    assert_eq!(model.chat.app.expand_monitor_selected(), Some(branch));
    let scope = model.desired_child_watch_scope().unwrap();
    assert!(scope.children.iter().any(|query| query.parent_id == branch));
    model.child_watch_scope = Some(scope.clone());
    model.child_watch_navigation = Some(model.chat.app.child_watch_navigation());
    model.child_watch_generation = 4;
    for state in [
        SessionActivityState::PermissionWait,
        SessionActivityState::Idle,
    ] {
        let mut snapshot = watch_snapshot(&scope, leaf, state);
        report_canonical_parents(&scope, &mut snapshot, root, branch);
        for (query, page) in scope.children.iter().zip(&mut snapshot.children) {
            if query.parent_id == root {
                page.as_mut().unwrap().children.push(branch_summary.clone());
            }
        }
        let handle = SessionActivityWatchHandle {
            watch_id: SessionId::new(),
            epoch: SessionId::new(),
        };
        bmux_tui_runtime::Program::update(
            &mut model,
            bmux_tui_runtime::RuntimeEvent::Message(super::BcodeRuntimeMessage::ChildWatch {
                generation: 4,
                result: Ok(SessionActivityWatchDelivery {
                    handle,
                    sequence: 0,
                    update: SessionActivityWatchUpdate::Initial,
                    snapshot,
                }),
            }),
        )
        .unwrap();
        let context = model.chat.app.monitor_context();
        assert_eq!(
            context.descendant_badges[&branch].attention,
            usize::from(state == SessionActivityState::PermissionWait)
        );
        if state == SessionActivityState::PermissionWait {
            bmux_tui_runtime::Program::update(
                &mut model,
                bmux_tui_runtime::RuntimeEvent::Message(super::BcodeRuntimeMessage::ChildWatch {
                    generation: 4,
                    result: Err("disconnected".into()),
                }),
            )
            .unwrap();
            assert!(
                model
                    .chat
                    .app
                    .child_activity_text()
                    .contains("refresh failed")
            );
        }
    }
    assert!(
        !model
            .chat
            .app
            .child_activity_text()
            .contains("refresh failed")
    );
    model.chat.app.select_monitor_session(branch);
    assert_eq!(model.chat.app.expand_monitor_selected(), None);
    assert!(
        model
            .desired_child_watch_scope()
            .unwrap()
            .children
            .iter()
            .any(|query| query.parent_id == branch),
        "collapsed loaded frontier remains observed"
    );
    drop(model);
}

#[tokio::test]
async fn child_watch_discovers_bounded_pages_and_retains_explicit_loaded_windows() {
    use bcode_session_models::SessionActivityState;
    let mut model = root_test_model_with_history(SessionId::new(), &[]);
    let initial = model.desired_child_watch_scope().unwrap();
    let root = initial.children[0].parent_id;
    let cursor = SessionId::new();
    let mut snapshot = watch_snapshot(&initial, SessionId::new(), SessionActivityState::Idle);
    snapshot.children[0].as_mut().unwrap().next_after = Some(cursor);
    snapshot.activity[0].as_mut().unwrap().next_after = Some(cursor);
    model
        .chat
        .app
        .apply_child_watch_snapshot(&initial, snapshot);
    let loaded = model.desired_child_watch_scope().unwrap();
    assert!(
        loaded
            .children
            .iter()
            .any(|query| query.after == Some(cursor))
    );
    for _ in 0..20 {
        let mut effect = crate::effects::TuiEffect::LoadSessionChildren {
            parent_id: root,
            after: Some(SessionId::new()),
            generation: 0,
        };
        assert!(model.chat.app.stamp_child_effect(&mut effect));
    }
    let bounded = model.desired_child_watch_scope().unwrap();
    drop(model);
    assert!(bounded.children.len() <= 8);
    assert!(bounded.activity.len() <= 16);
    assert!(
        bounded
            .children
            .iter()
            .any(|query| query.parent_id == root && query.after.is_none())
    );
}

#[tokio::test]
async fn monitor_slash_outcome_opens_refocuses_and_refreshes_children() {
    let session_id = SessionId::new();
    let mut model = root_test_model_with_history(session_id, &[]);
    for _ in 0..2 {
        bmux_tui_runtime::Program::update(
            &mut model,
            bmux_tui_runtime::RuntimeEvent::Message(super::BcodeRuntimeMessage::EffectCompleted(
                Box::new(crate::effects::TuiEffectResult::SlashCommandExecuted {
                    message: "/monitor".into(),
                    result: Ok(crate::slash_commands::SlashCommandOutcome::OpenChildMonitor),
                }),
            )),
        )
        .expect("monitor slash completion");
        assert!(model.chat.app.child_panel_open());
        assert!(model.chat.app.child_panel_focused());
        let (effects, _) = model.chat.pending_effects.drain_runtime();
        assert!(effects.iter().any(|entry| matches!(&entry.effect,
            crate::effects::TuiEffect::LoadSessionChildren { parent_id, .. } if *parent_id == session_id
        )));
        assert!(effects.iter().any(|entry| matches!(&entry.effect,
            crate::effects::TuiEffect::LoadChildActivity { session_id: id, .. } if *id == session_id
        )));
        model.chat.app.release_child_panel_focus();
    }
}

#[tokio::test]
async fn monitor_wheel_preserves_selection_and_overlay_consumes_outside_gesture() {
    use bmux_tui::event::{MouseButton, MouseEvent, MouseEventKind};

    let root = SessionId::new();
    let mut model = root_test_model_with_history(root, &[]);
    model.chat.app.apply_monitor_children(
        root,
        &bcode_session_models::SessionChildPage {
            children: (0..40)
                .map(|_| child_summary(SessionId::new(), Some(root)))
                .collect(),
            next_after: None,
            complete: true,
            issues: vec![],
        },
    );
    model.chat.app.monitor_toggle_tree();
    model.chat.app.restore_sidebar(true, 32);
    let area = Rect::new(0, 0, 120, 24);
    let mut buffer = bmux_tui::buffer::Buffer::empty(area);
    let mut frame = bmux_tui::frame::Frame::new(&mut buffer);
    crate::render::render(
        &mut model.chat.app,
        &mut bmux_tui::paint::PaintCx::new(&mut frame),
    );
    model.committed_hits = frame.hits().clone();
    let panel = frame
        .hits()
        .regions()
        .iter()
        .find(|hit| hit.id.as_str() == "child-monitor-panel")
        .expect("monitor viewport")
        .area;
    let inside = Point::new(panel.x, panel.y);
    let first = model.chat.app.selected_monitor_session();
    model.route_terminal_event(Event::Mouse(MouseEvent::new(
        MouseEventKind::ScrollDown,
        inside,
    )));
    assert_eq!(model.chat.app.selected_monitor_session(), first);
    assert!(!model.chat.app.child_panel_focused());
    let mut scrolled = bmux_tui::buffer::Buffer::empty(area);
    let mut next = bmux_tui::frame::Frame::new(&mut scrolled);
    crate::render::render(
        &mut model.chat.app,
        &mut bmux_tui::paint::PaintCx::new(&mut next),
    );
    let first_key = format!("child-monitor:{}", first.unwrap());
    assert!(
        frame
            .hits()
            .regions()
            .iter()
            .any(|hit| hit.id.as_str() == first_key)
    );
    assert!(
        !next
            .hits()
            .regions()
            .iter()
            .any(|hit| hit.id.as_str() == first_key)
    );
    model.committed_hits = next.hits().clone();
    model.route_terminal_event(Event::Mouse(MouseEvent::new(
        MouseEventKind::ScrollUp,
        inside,
    )));
    assert_eq!(model.chat.app.selected_monitor_session(), first);
    model.chat.app.open_child_panel();
    let outside = Point::new(panel.x, panel.bottom());
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Drag(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        assert!(
            model
                .route_monitor_mouse(MouseEvent::new(kind, outside))
                .is_some()
        );
    }
    assert!(!model.chat.app.child_panel_focused());
    assert_eq!(
        model.chat.app.child_panel_open(),
        model.chat.app.monitor_pinned()
    );
    assert!(
        model
            .route_monitor_mouse(MouseEvent::new(
                MouseEventKind::Down(MouseButton::Left),
                outside
            ))
            .is_none()
    );
    drop(model);
}

#[tokio::test]
async fn monitor_mouse_row_selects_and_chevron_expands_without_opening_session() {
    use bmux_tui::event::{MouseButton, MouseEvent, MouseEventKind};
    let root = SessionId::new();
    let child = SessionId::new();
    let mut model = root_test_model_with_history(root, &[]);
    let summary = bcode_session_models::SessionSummary {
        name: Some("子 👩‍💻 e\u{301}".to_owned()),
        explicit_name: Some("子 👩‍💻 e\u{301}".to_owned()),
        ..child_summary(child, Some(root))
    };
    model.chat.app.apply_monitor_children(
        root,
        &bcode_session_models::SessionChildPage {
            children: vec![summary],
            next_after: None,
            complete: true,
            issues: vec![],
        },
    );
    model.chat.app.monitor_toggle_tree();
    model.chat.app.toggle_sidebar();
    let area = bmux_tui::geometry::Rect::new(0, 0, 120, 32);
    let mut buffer = bmux_tui::buffer::Buffer::empty(area);
    let mut frame = bmux_tui::frame::Frame::new(&mut buffer);
    crate::render::render(
        &mut model.chat.app,
        &mut bmux_tui::paint::PaintCx::new(&mut frame),
    );
    let row_key = format!("child-monitor:{child}");
    let expand_key = format!("child-monitor-expand:{child}");
    let row = frame
        .hits()
        .regions()
        .iter()
        .find(|hit| hit.id.as_str() == row_key)
        .expect("painted row")
        .area;
    let chevron = frame
        .hits()
        .regions()
        .iter()
        .find(|hit| hit.id.as_str() == expand_key)
        .expect("painted chevron")
        .area;
    let point = bmux_tui::geometry::Point::new(row.right() - 1, row.y);
    assert!(!chevron.contains(point));
    model.committed_hits = frame.hits().clone();
    model.focused_visual = Some("previous visual".into());
    assert!(!model.chat.app.child_panel_focused());
    model.route_terminal_event(Event::Mouse(bmux_tui::event::MouseEvent::new(
        bmux_tui::event::MouseEventKind::Down(bmux_tui::event::MouseButton::Left),
        point,
    )));
    assert_eq!(model.chat.app.selected_monitor_session(), Some(child));
    assert!(model.chat.app.child_panel_focused());
    assert!(model.focused_visual.is_none());
    assert_eq!(
        model.chat.app.expanded_monitor_sessions(),
        [] as [bcode_session_models::SessionId; 0]
    );
    assert_eq!(model.chat.opening_session_id(), None);
    model.route_terminal_event(Event::Mouse(bmux_tui::event::MouseEvent::new(
        bmux_tui::event::MouseEventKind::Down(bmux_tui::event::MouseButton::Left),
        bmux_tui::geometry::Point::new(chevron.x, chevron.y),
    )));
    assert!(model.chat.app.expanded_monitor_sessions().contains(&child));
    assert_eq!(model.chat.opening_session_id(), None);
    assert!(!model.chat.app.monitor_overlay());
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        model.route_terminal_event(Event::Mouse(MouseEvent::new(kind, point)));
    }
    assert_eq!(model.chat.opening_session_id(), None);
    model.route_terminal_event(Event::Mouse(MouseEvent::new(
        MouseEventKind::Down(MouseButton::Left),
        point,
    )));
    assert_eq!(model.chat.opening_session_id(), Some(child));
    drop(model);
}

fn terminal_input(model: &mut super::BcodeRuntimeModel, event: Event) {
    bmux_tui_runtime::Program::update(model, bmux_tui_runtime::RuntimeEvent::Terminal(event))
        .expect("root terminal input");
}

fn key(model: &mut super::BcodeRuntimeModel, stroke: &str) {
    terminal_input(
        model,
        Event::Key(bmux_keyboard::parse_key_stroke(stroke).unwrap()),
    );
}

fn message(model: &mut BcodeRuntimeModel, message: BcodeRuntimeMessage) {
    model
        .update(RuntimeEvent::Message(message))
        .expect("root message");
}

async fn active_conversation(root: SessionId) -> BcodeRuntimeModel {
    use bcode_session_models::{
        ClientId, SessionEvent, SessionEventKind, SessionHistoryPage, TurnAdmissionMetadata,
    };
    let prompt = SessionEvent {
        schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
        session_id: root,
        sequence: 1,
        timestamp_ms: 1,
        provenance: None,
        kind: SessionEventKind::UserMessage {
            client_id: ClientId::new(),
            text: "Review the patch".into(),
            admission: TurnAdmissionMetadata::default(),
        },
    };
    let mut model = root_test_model_with_history(root, std::slice::from_ref(&prompt));
    model.chat.app.apply_streaming_presentation_policy(
        bcode_session_view_models::StreamingPresentationPolicy::immediate(),
    );
    // Attach replay alone does not populate the transcript engine's resident window.
    let _ = model.flush_transcript();
    let loads = model.chat.pending_effects.queued_transcript_v2_history();
    let [load] = loads.as_slice() else {
        panic!("expected one tail request")
    };
    let result = crate::transcript_v2_host::effects::load_history(*load, |_| {
        std::future::ready(Ok(SessionHistoryPage {
            session_id: root,
            events: vec![prompt.clone()],
            compatibility_issues: vec![],
            next_cursor: None,
            has_more: false,
        }))
    })
    .await;
    message(
        &mut model,
        BcodeRuntimeMessage::EffectCompleted(Box::new(
            crate::effects::TuiEffectResult::TranscriptV2HistoryLoaded {
                load: *load,
                result,
            },
        )),
    );
    model.chat.app.toggle_sidebar();
    assert!(!model.chat.app.child_panel_focused());
    terminal_input(&mut model, Event::Paste("Check tests\nThen docs".into()));
    stream_chunk(&mut model, 2, "Reading changes");
    model
}

fn stream_chunk(model: &mut BcodeRuntimeModel, sequence: u64, text: &str) {
    use bcode_session_models::{SessionEvent, SessionEventKind};
    let event = SessionEvent {
        schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
        session_id: model.chat.attached_session_id().unwrap(),
        sequence,
        timestamp_ms: sequence,
        provenance: None,
        kind: SessionEventKind::AssistantDelta { text: text.into() },
    };
    message(
        model,
        BcodeRuntimeMessage::SessionStream(Box::new(
            crate::history_flow::SessionStreamUpdate::Event(Box::new(bcode_ipc::Event::Session(
                event,
            ))),
        )),
    );
}

fn background_activity(
    model: &mut BcodeRuntimeModel,
    child: SessionId,
    state: bcode_session_models::SessionActivityState,
) {
    let scope = model.desired_child_watch_scope().unwrap();
    model.child_watch_navigation = Some(model.chat.app.child_watch_navigation());
    let mut snapshot = watch_snapshot(&scope, child, state);
    let mut summary = child_summary(child, model.chat.attached_session_id());
    summary.name = Some("Lint".into());
    summary.explicit_name.clone_from(&summary.name);
    snapshot.children[0]
        .as_mut()
        .unwrap()
        .children
        .push(summary);
    model.child_watch_scope = Some(scope);
    let generation = model.child_watch_generation;
    message(
        model,
        BcodeRuntimeMessage::ChildWatchProjection {
            generation,
            result: Ok(snapshot),
        },
    );
}

fn present(model: &mut BcodeRuntimeModel, terminal: &mut Terminal<&mut Vec<u8>>) {
    let report = super::bcode_runtime_presenter(terminal)
        .present(model)
        .unwrap();
    let _ = model.presentation_committed(report);
}

fn painted(terminal: &Terminal<&mut Vec<u8>>, area: Rect) -> String {
    let buffer = terminal.retained_buffer().unwrap();
    (area.y..area.bottom())
        .map(|y| {
            (area.x..area.right())
                .filter_map(|x| buffer.get(Point::new(x, y)))
                .map(|cell| cell.symbol.as_str())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn panel(model: &BcodeRuntimeModel) -> Option<Rect> {
    model
        .committed_hits
        .regions()
        .iter()
        .rev()
        .find(|hit| hit.id.as_str() == "child-monitor-panel")
        .map(|hit| hit.area)
}

fn assert_conversation(
    model: &BcodeRuntimeModel,
    terminal: &Terminal<&mut Vec<u8>>,
    reply: &str,
    last_line: &str,
) {
    let layout = model.committed_layout.unwrap();
    let transcript = painted(terminal, layout.body());
    let draft = painted(terminal, layout.composer());
    assert!(
        transcript.contains("Review the patch") && transcript.contains(reply),
        "{transcript}"
    );
    assert!(
        draft.contains("Check tests") && draft.contains(last_line),
        "{draft}"
    );
    assert_eq!(
        model.chat.app.composer().text(),
        format!("Check tests\n{last_line}")
    );
    assert!(!model.chat.app.child_panel_focused());
    assert!(model.chat.app.monitor_pinned());
    assert_eq!(model.chat.opening_session_id(), None);
}

#[tokio::test]
async fn passive_sidebar_keeps_live_chat_and_multiline_input_through_activity_and_resize() {
    use bcode_session_models::SessionActivityState;
    let mut model = active_conversation(SessionId::new()).await;
    let child = SessionId::new();
    let mut bytes = Vec::new();
    let mut terminal = Terminal::new(&mut bytes, Rect::new(0, 0, 120, 32));
    background_activity(&mut model, child, SessionActivityState::Running);
    present(&mut model, &mut terminal);
    assert_conversation(&model, &terminal, "Reading changes", "Then docs");
    let sidebar = panel(&model).expect("visible sidebar");
    let running = painted(&terminal, sidebar);
    assert!(running.contains("Lint"), "{running}");
    background_activity(&mut model, child, SessionActivityState::PermissionWait);
    present(&mut model, &mut terminal);
    assert_ne!(painted(&terminal, sidebar), running);
    assert!(model.chat.app.child_activity_text().contains("1 waiting"));
    assert_conversation(&model, &terminal, "Reading changes", "Then docs");
    key(&mut model, "p");
    stream_chunk(&mut model, 3, " look good");
    present(&mut model, &mut terminal);
    assert_conversation(&model, &terminal, "Reading changes look good", "Then docsp");
    for width in [90, 64, 120] {
        terminal.resize(Rect::new(0, 0, width, 26));
        terminal_input(&mut model, Event::Resize(Size::new(width, 26)));
        present(&mut model, &mut terminal);
        assert_conversation(&model, &terminal, "Reading changes look good", "Then docsp");
        let layout = model.committed_layout.unwrap();
        if width >= 90 {
            let side = panel(&model).expect("sidebar restored at supported width");
            assert!(painted(&terminal, side).contains("Lint"));
            assert!(layout.body().width >= width / 2);
            assert!(side.right() <= layout.body().x || layout.body().right() <= side.x);
            assert!(side.intersection(layout.composer()).is_empty());
        } else {
            assert_eq!(panel(&model), None);
            assert!(!painted(&terminal, terminal.area()).contains("Lint"));
            key(&mut model, "t");
            assert_eq!(model.chat.app.composer().text(), "Check tests\nThen docspt");
            key(&mut model, "backspace");
        }
    }
    drop(model);
}

#[tokio::test]
async fn pinned_chat_switcher_is_centered_and_only_takes_input_until_dismissed() {
    let mut model = active_conversation(SessionId::new()).await;
    background_activity(
        &mut model,
        SessionId::new(),
        bcode_session_models::SessionActivityState::Running,
    );
    let mut bytes = Vec::new();
    let area = Rect::new(0, 0, 120, 36);
    let mut terminal = Terminal::new(&mut bytes, area);
    present(&mut model, &mut terminal);
    let sidebar = panel(&model).unwrap();
    let body = model.committed_layout.unwrap().body();
    for dismiss in ["ctrl+g", "escape"] {
        key(&mut model, "ctrl+g");
        present(&mut model, &mut terminal);
        assert!(model.chat.app.child_panel_focused());
        let popup = panel(&model).expect("quick switcher");
        assert_ne!(popup, sidebar);
        assert_eq!(model.committed_layout.unwrap().body(), body);
        assert_eq!(
            popup,
            bmux_tui::layout::centered(body, Size::new(popup.width, popup.height))
        );
        assert!(painted(&terminal, popup).contains("Lint"));
        key(&mut model, "down");
        terminal_input(&mut model, Event::Paste("not chat".into()));
        key(&mut model, dismiss);
        present(&mut model, &mut terminal);
        assert_eq!(panel(&model), Some(sidebar));
        assert_conversation(&model, &terminal, "Reading changes", "Then docs");
    }
    key(&mut model, "t");
    present(&mut model, &mut terminal);
    assert_conversation(&model, &terminal, "Reading changes", "Then docst");
}

#[tokio::test]
async fn monitor_journey_unpinned_escape_hides_and_returns_input_to_draft() {
    let mut model = root_test_model_with_history(SessionId::new(), &[]);
    terminal_input(&mut model, Event::Paste("draft".into()));
    key(&mut model, "ctrl+g");
    assert!(model.chat.app.child_panel_focused());
    key(&mut model, "x");
    assert_eq!(model.chat.app.composer().text(), "draft");
    key(&mut model, "backspace");
    terminal_input(&mut model, Event::Paste("not for chat".into()));
    assert_eq!(model.chat.app.composer().text(), "draft");
    key(&mut model, "escape");
    assert!(!model.chat.app.child_panel_open());
    assert!(!model.chat.app.child_panel_focused());
    key(&mut model, "n");
    assert_eq!(model.chat.app.composer().text(), "draftn");
}

#[tokio::test]
async fn monitor_journey_pin_refocus_title_search_tree_and_reopen() {
    use bcode_session_models::{SessionActivity, SessionActivityState};

    let root = SessionId::new();
    let mut model = root_test_model_with_history(root, &[]);
    let scope = model.desired_child_watch_scope().unwrap();
    let pine = SessionId::new();
    let peach = SessionId::new();
    let mut snapshot = watch_snapshot(&scope, pine, SessionActivityState::Running);
    snapshot.activity[0]
        .as_mut()
        .unwrap()
        .descendants
        .push(SessionActivity {
            session_id: peach,
            parent_id: Some(root),
            states: vec![SessionActivityState::Running],
            evidence: None,
        });
    for (id, title) in [(peach, "Peach audit"), (pine, "Pine build")] {
        let mut summary = child_summary(id, Some(root));
        summary.name = Some(title.into());
        summary.explicit_name = Some(title.into());
        snapshot.children[0]
            .as_mut()
            .unwrap()
            .children
            .push(summary);
    }
    model.chat.app.apply_child_watch_snapshot(&scope, snapshot);

    let mut bytes = Vec::new();
    let mut terminal =
        bmux_tui::terminal::Terminal::new(&mut bytes, bmux_tui::geometry::Rect::new(0, 0, 120, 36));
    let mut screen = |model: &mut super::BcodeRuntimeModel| {
        present(model, &mut terminal);
        painted(&terminal, panel(model).unwrap_or_else(|| terminal.area()))
    };
    terminal_input(&mut model, Event::Paste("draft 子".into()));
    key(&mut model, "ctrl+g");
    assert!(model.chat.app.child_panel_focused());
    assert!(!model.chat.app.monitor_context().tree);
    key(&mut model, "p");
    assert!(model.chat.app.monitor_pinned());
    assert!(!model.chat.app.child_panel_focused());
    key(&mut model, "ctrl+g");
    assert!(model.chat.app.child_panel_focused());
    key(&mut model, "escape");
    assert!(model.chat.app.child_panel_open());
    assert!(!model.chat.app.child_panel_focused());
    let pinned = screen(&mut model);
    assert!(
        pinned.contains("Peach audit") && pinned.contains("Pine build"),
        "{pinned}"
    );
    key(&mut model, "t");
    terminal_input(&mut model, Event::Paste("ext".into()));
    assert_eq!(model.chat.app.composer().text(), "draft 子text");

    key(&mut model, "ctrl+g");
    assert!(model.chat.app.child_panel_focused());
    assert!(!model.chat.app.monitor_context().tree);
    key(&mut model, "/");
    key(&mut model, "p");
    terminal_input(&mut model, Event::Paste("ine".into()));
    assert_eq!(model.chat.app.monitor_filter(), "pine");
    assert!(model.chat.app.monitor_pinned());
    key(&mut model, "enter");
    assert_eq!(model.chat.opening_session_id(), None);
    assert_eq!(model.chat.app.selected_monitor_session(), Some(pine));
    let filtered = screen(&mut model);
    assert!(
        filtered.contains("Pine build") && !filtered.contains("Peach audit"),
        "{filtered}"
    );
    key(&mut model, "t");
    assert!(model.chat.app.monitor_context().tree);
    key(&mut model, "ctrl+g");
    assert!(model.chat.app.child_panel_open());
    assert!(model.chat.app.monitor_pinned());
    assert!(!model.chat.app.child_panel_focused());
    assert!(screen(&mut model).contains("Pine build"));
    key(&mut model, "ctrl+g");
    assert!(model.chat.app.child_panel_open());
    assert!(model.chat.app.child_panel_focused());
    assert!(screen(&mut model).contains("Pine build"));
    key(&mut model, "p");
    assert!(!model.chat.app.monitor_pinned());
    assert!(!model.chat.app.child_panel_focused());
    assert!(!screen(&mut model).contains("Pine build"));
    assert_eq!(model.chat.app.composer().text(), "draft 子text");
    drop(model);
}

fn click_strip(model: &mut BcodeRuntimeModel, column: u16) {
    use bmux_tui::event::{MouseButton, MouseEvent, MouseEventKind};
    let strip = model.committed_layout.unwrap().workspace_strip();
    assert!(column < strip.width);
    let point = Point::new(strip.x + column, strip.y);
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        terminal_input(model, Event::Mouse(MouseEvent::new(kind, point)));
    }
}

#[tokio::test]
async fn strip_toggles_passive_sidebar_and_opens_switcher_below_minimum_width() {
    let mut model = root_test_model_with_history(SessionId::new(), &[]);
    background_activity(
        &mut model,
        SessionId::new(),
        bcode_session_models::SessionActivityState::Running,
    );
    let mut bytes = Vec::new();
    let mut terminal = Terminal::new(&mut bytes, Rect::new(0, 0, 90, 26));
    present(&mut model, &mut terminal);
    click_strip(&mut model, 0);
    present(&mut model, &mut terminal);
    assert!(panel(&model).is_some());
    assert!(!model.chat.app.child_panel_focused());
    click_strip(&mut model, 0);
    assert!(!model.chat.app.monitor_pinned());
    terminal.resize(Rect::new(0, 0, 89, 26));
    terminal_input(&mut model, Event::Resize(Size::new(89, 26)));
    present(&mut model, &mut terminal);
    click_strip(&mut model, 0);
    assert!(model.chat.app.monitor_overlay());
    assert!(!model.chat.app.monitor_pinned());
}

#[tokio::test]
async fn strip_attention_reveals_filtered_child_and_requests_review_without_switching() {
    let mut model = root_test_model_with_history(SessionId::new(), &[]);
    let child = SessionId::new();
    background_activity(
        &mut model,
        child,
        bcode_session_models::SessionActivityState::PermissionWait,
    );
    model.chat.app.monitor_set_filter("not present".into());
    assert_eq!(model.chat.app.selected_monitor_session(), None);
    let mut bytes = Vec::new();
    let mut terminal = Terminal::new(&mut bytes, Rect::new(0, 0, 120, 26));
    present(&mut model, &mut terminal);
    click_strip(&mut model, 10);
    assert_eq!(model.chat.app.selected_monitor_session(), Some(child));
    // The disconnected test client cannot load the review.
    assert!(model.chat.app.status().contains("review approvals"));
    assert_eq!(model.chat.opening_session_id(), None);
    assert!(!model.chat.app.monitor_pinned());
    click_strip(&mut model, 11);
    assert!(model.chat.app.monitor_pinned());
}

#[tokio::test]
async fn strip_only_previous_title_opens_via_rollback_safe_navigation() {
    use crate::session_flow::ChatSessionAttachment;
    let current = SessionId::new();
    let previous = SessionId::new();
    let mut model = root_test_model_with_history(current, &[]);
    {
        let mut origin = crate::app::BmuxApp::new_with_history(Some(previous), &[], &[]);
        let mut summary = child_summary(previous, None);
        summary.explicit_name = Some("子 › e\u{301}".into());
        summary.name.clone_from(&summary.explicit_name);
        origin.apply_session_summary(&summary);
        model.chat.app.commit_navigation(
            origin,
            ChatSessionAttachment::Attached {
                session_id: previous,
            },
        );
    }
    model.chat.app.replace_composer_with("keep draft");
    let mut bytes = Vec::new();
    let mut terminal = Terminal::new(&mut bytes, Rect::new(0, 0, 120, 26));
    present(&mut model, &mut terminal);
    click_strip(&mut model, 9);
    assert_eq!(model.chat.opening_session_id(), None);
    assert!(model.chat.app.monitor_pinned());
    present(&mut model, &mut terminal);
    click_strip(&mut model, 5);
    assert_eq!(model.chat.opening_session_id(), Some(previous));
    let attachment = model.chat.app.rollback_open().unwrap();
    let restored = model.chat.app.composer().text().to_owned();
    drop(model);
    assert_eq!(attachment.attached_session_id(), Some(current));
    assert_eq!(restored, "keep draft");
}

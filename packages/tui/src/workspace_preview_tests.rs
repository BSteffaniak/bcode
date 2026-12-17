//! Monitor peeks use ordinary effect delivery, never session attachment or transcript insertion.
use super::super::{BcodeRuntimeMessage, BcodeRuntimeModel};
use super::{child_summary, root_test_model_with_history};
use crate::app::workspace_preview::PeekRequest;
use crate::effects::{TuiEffect, TuiEffectResult};
use bcode_session_models::{
    ProjectionHistoryPage, ProjectionSourceRange, ProjectionWindow, SessionChildPage, SessionEvent,
    SessionEventKind, SessionId, SessionProjectionKind,
};

fn page(session_id: SessionId, sequence: u64, text: &str) -> ProjectionHistoryPage {
    ProjectionHistoryPage {
        session_id,
        window: ProjectionWindow {
            projection: SessionProjectionKind::Transcript,
            transcript_items: vec![],
            source_range: Some(ProjectionSourceRange {
                start_sequence: sequence,
                end_sequence: sequence,
            }),
            has_older: sequence > 1,
            has_newer: false,
            scanned_events: 1,
        },
        events: vec![SessionEvent {
            schema_version: 1,
            session_id,
            sequence,
            timestamp_ms: 1,
            provenance: None,
            kind: SessionEventKind::AssistantMessage {
                text: text.to_owned(),
            },
        }],
    }
}

fn peek(model: &mut BcodeRuntimeModel) -> PeekRequest {
    model.peek_workspace_session();
    model
        .chat
        .pending_effects
        .drain_runtime()
        .0
        .into_iter()
        .find_map(|entry| match entry.effect {
            TuiEffect::PeekWorkspace(request) => Some(request),
            _ => None,
        })
        .expect("peek effect")
}

fn deliver(model: &mut BcodeRuntimeModel, request: PeekRequest, page: &ProjectionHistoryPage) {
    let result = request.project(page);
    bmux_tui_runtime::Program::update(
        model,
        bmux_tui_runtime::RuntimeEvent::Message(BcodeRuntimeMessage::EffectCompleted(Box::new(
            TuiEffectResult::WorkspacePeeked { request, result },
        ))),
    )
    .expect("preview completion");
}

fn fixture(root: SessionId, ids: &[SessionId]) -> BcodeRuntimeModel {
    let mut model = root_test_model_with_history(root, &[]);
    model.chat.app.apply_monitor_children(
        root,
        &SessionChildPage {
            children: ids
                .iter()
                .map(|id| child_summary(*id, Some(root)))
                .collect(),
            complete: true,
            next_after: None,
            issues: vec![],
        },
    );
    model.chat.app.select_monitor_session(ids[0]);
    model
}

#[tokio::test]
async fn selected_child_preview_is_bounded_and_only_success_advances_its_cursor() {
    let root = SessionId::new();
    let child = SessionId::new();
    let mut model = fixture(root, &[child]);
    let first = peek(&mut model);
    deliver(
        &mut model,
        first,
        &page(child, 1, &format!("{}\x1b\nlatest", "界".repeat(2000))),
    );
    let preview = model.chat.app.workspace_preview().unwrap();
    assert!(preview.starts_with("First peek"));
    assert!(preview.len() < 1100 && preview.ends_with("latest"));
    assert!(!preview.contains(char::is_control));
    model.chat.app.clear_workspace_preview();
    let failed = peek(&mut model);
    let mut mixed = page(child, 20, "wrong child");
    mixed.events[0].session_id = root;
    deliver(&mut model, failed, &mixed);
    assert!(
        model
            .chat
            .app
            .workspace_preview()
            .unwrap()
            .contains("unavailable")
    );
    let second = peek(&mut model);
    let update = page(child, 2, "done");
    deliver(&mut model, second, &update);
    let text = model.chat.app.workspace_preview().unwrap();
    assert!(
        text.contains("Since last peek") && text.contains("messages: 1") && text.ends_with("done")
    );
    let repeat = peek(&mut model);
    deliver(&mut model, repeat, &update);
    assert!(
        model
            .chat
            .app
            .workspace_preview()
            .unwrap()
            .contains("No changes")
    );
    let gap = peek(&mut model);
    assert!(gap.project(&page(child, 1, "older")).is_err());
    deliver(&mut model, gap, &page(child, 50, "newest"));
    assert!(
        model
            .chat
            .app
            .workspace_preview()
            .unwrap()
            .contains("partial")
    );
    assert_eq!(model.chat.attached_session_id(), Some(root));
}

#[tokio::test]
async fn newer_peek_dismissal_and_navigation_fence_late_completions() {
    let root = SessionId::new();
    let a = SessionId::new();
    let b = SessionId::new();
    let mut model = fixture(root, &[a, b]);
    let stale = peek(&mut model);
    let current = peek(&mut model);
    assert!(current.project(&page(b, 1, "wrong")).is_err());
    deliver(&mut model, current, &page(a, 2, "current"));
    deliver(&mut model, stale, &page(a, 1, "stale"));
    assert!(
        model
            .chat
            .app
            .workspace_preview()
            .unwrap()
            .ends_with("current")
    );
    let dismissed = peek(&mut model);
    model.chat.app.clear_workspace_preview();
    deliver(&mut model, dismissed, &page(a, 3, "dismissed"));
    assert!(model.chat.app.workspace_preview().is_none());
    let moved = peek(&mut model);
    model.chat.app.select_monitor_session(b);
    deliver(&mut model, moved, &page(a, 4, "moved"));
    assert!(model.chat.app.workspace_preview().is_none());
    let other = peek(&mut model);
    deliver(&mut model, other, &page(b, 1, "other"));
    assert!(
        model
            .chat
            .app
            .workspace_preview()
            .unwrap()
            .starts_with("First peek")
    );
    let pending = peek(&mut model);
    model
        .chat
        .app
        .apply_session_summary(&child_summary(SessionId::new(), None));
    deliver(&mut model, pending, &page(b, 2, "old root"));
    assert!(model.chat.app.workspace_preview().is_none());
}

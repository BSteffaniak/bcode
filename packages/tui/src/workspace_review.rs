//! Inline review of a single child-owned permission. Monitor rows select a destination,
//! never a credential: only the daemon's scoped checkpoint can authorize a decision.
use bcode_session_models::{
    ConditionalPermissionDecision, ConditionalPermissionResult, ScopedPermissionCheckpoint,
    ScopedPermissionLookup, ScopedPermissionQuery, SessionId,
};
use bmux_tui::component::{Component, Constraints, LayoutCx, LayoutId};
use bmux_tui::composition::TextBlock;
use bmux_tui::paint::PaintCx;
use bmux_tui::text::TextWrap;
use bmux_tui_components::modal_frame::ModalFrameComponent;
use std::fmt::Write as _;
use uuid::Uuid;

use super::foreground::ConfirmationPresentation as Presentation;
use super::invalidation::UiInvalidation;
use super::keymap::{BmuxAction, BmuxKeyMap, BmuxScope};
use super::render::TuiTheme;
use super::root_program::{BcodeRuntimeMessage, BcodeRuntimeModel};

#[derive(Clone, Copy, PartialEq, Eq)]
struct Target {
    viewer: SessionId,
    child: SessionId,
}

/// Approval review bound to a viewer and child.
pub struct Review {
    id: Uuid,
    target: Target,
    phase: Phase,
}

enum Phase {
    Loading,
    Inspect {
        checkpoint: Box<ScopedPermissionCheckpoint>,
        choice: Option<bool>,
        presentation: Presentation,
    },
    Sending,
}

/// Result of a lookup or decision for a specific review.
pub struct Completion {
    id: Uuid,
    outcome: Outcome,
}

enum Outcome {
    Loaded(Option<ScopedPermissionLookup>),
    Decided(Option<ConditionalPermissionResult>),
}

fn inspect(
    child: SessionId,
    lookup: Option<ScopedPermissionLookup>,
) -> Result<Phase, &'static str> {
    let Some(ScopedPermissionLookup::Ready {
        mut checkpoints,
        next_after: None,
    }) = lookup
    else {
        return Err("Approval unavailable or ambiguous · check /inbox");
    };
    let Some(checkpoint) = checkpoints.pop() else {
        return Err("No pending child approval · check /inbox for other requests");
    };
    let permission = &checkpoint.permission;
    if !checkpoints.is_empty() || permission.batch.is_some() {
        return Err("Multiple or batched approvals · review in /inbox");
    }
    // A child's scope can also include notifications from other sessions.
    if permission.session_id != child
        || permission.permission_id.trim().is_empty()
        || checkpoint.identity.permission_id != permission.permission_id
        || checkpoint.identity.checkpoint_digest.trim().is_empty()
        || permission
            .interaction_route
            .as_ref()
            .is_some_and(|route| route.version != 1)
    {
        return Err("Approval identity or destination mismatch · check /inbox");
    }
    Ok(Phase::Inspect {
        checkpoint: Box::new(checkpoint),
        choice: None,
        presentation: Presentation::Hidden,
    })
}

impl Review {
    pub(super) const fn commit(&mut self, foreground: bool) {
        if let Phase::Inspect { presentation, .. } = &mut self.phase {
            presentation.commit(foreground);
        }
    }

    fn choose(&mut self, action: BmuxAction) -> Option<ConditionalPermissionDecision> {
        let Phase::Inspect {
            checkpoint,
            choice,
            presentation: Presentation::Committed,
        } = &self.phase
        else {
            return None;
        };
        if action == BmuxAction::SelectConfirm {
            let decision = ConditionalPermissionDecision {
                session_id: self.target.child,
                batch_id: None,
                expected: vec![checkpoint.identity.clone()],
                approved: (*choice)?,
                remember: false,
                remember_scope: None,
            };
            self.phase = Phase::Sending;
            return Some(decision);
        }
        if matches!(
            action,
            BmuxAction::PermissionApprove | BmuxAction::PermissionDeny
        ) && let Phase::Inspect {
            choice,
            presentation,
            ..
        } = &mut self.phase
        {
            *choice = Some(action == BmuxAction::PermissionApprove);
            // A queued Enter cannot confirm a prompt the user has not seen.
            *presentation = Presentation::Hidden;
        }
        None
    }

    pub(super) fn paint(
        &mut self,
        frame: &mut PaintCx<'_, '_>,
        theme: &TuiTheme,
        keys: &BmuxKeyMap,
    ) {
        if frame.area().width == 0 || frame.area().height == 0 {
            self.commit(false);
            return;
        }
        let modal = bcode_tui_components::permission::permission_modal(theme.modal_theme())
            .title(" Child approval · once only ");
        let area = bmux_tui::geometry::Rect::new(0, 0, frame.area().width, frame.area().height);
        let hint = |action: BmuxAction| keys.hint(BmuxScope::Permission.id(), action.id());
        let cancel = hint(BmuxAction::SelectCancel);
        let destination = format!("Destination: {}", self.target.child);
        let body = match &mut self.phase {
            Phase::Loading => TextBlock::new(format!(
                "{destination}\nChecking permissions… · {cancel} cancel"
            )),
            Phase::Sending => TextBlock::new(format!("{destination}\nSending decision…")),
            Phase::Inspect {
                checkpoint,
                choice,
                presentation,
            } => {
                let prompt = choice.map_or_else(
                    || {
                        format!(
                            "{} approve · {} deny",
                            hint(BmuxAction::PermissionApprove),
                            hint(BmuxAction::PermissionDeny)
                        )
                    },
                    |approved| {
                        format!(
                            "{} confirm {}",
                            hint(BmuxAction::SelectConfirm),
                            if approved { "APPROVE" } else { "DENY" }
                        )
                    },
                );
                let p = &checkpoint.permission;
                let mut text = format!(
                    "{destination}\nRequest: {:?}\nAgent: {:?} · Tool: {:?}\nArguments: {:?}",
                    p.permission_id, p.agent_id, p.tool_name, p.arguments_json
                );
                if let Some(owner) = &p.owner {
                    let _ = write!(text, "\nSubject: {:?}", owner.subject());
                }
                if !p.resources.is_empty() {
                    let _ = write!(text, "\nResources: {:?}", p.resources);
                }
                if let Some(reason) = &p.policy_reason {
                    let _ = write!(text, "\nReason: {reason:?}");
                }
                let _ = write!(text, "\n\n{prompt} · {cancel} cancel");
                *presentation = Presentation::Hidden;
                TextBlock::new(text)
            }
        };
        let body = body.id("review-body").wrap(TextWrap::Character);
        let shell = ModalFrameComponent::new("workspace-review", modal.clone(), body.clone());
        let constraints = Constraints::tight(area.size());
        let layout = shell.layout(constraints, &mut LayoutCx::new());
        if let Phase::Inspect { presentation, .. } = &mut self.phase {
            let fits = layout
                .find(&LayoutId::new("review-body"))
                .is_some_and(|node| {
                    let rows = body.projection_window(node, 0..0).total_rows();
                    node.size.width >= 16 && rows > 0 && rows <= node.size.height
                });
            if !fits {
                let fallback = TextBlock::new(format!(
                    "{cancel} cancel · Resize or use /inbox to see the full request"
                ))
                .wrap(TextWrap::Character);
                let shell = ModalFrameComponent::new("workspace-review", modal, fallback);
                let layout = shell.layout(constraints, &mut LayoutCx::new());
                shell.paint(&layout, frame);
                return;
            }
            *presentation = Presentation::Painted;
        }
        shell.paint(&layout, frame);
    }
}

impl BcodeRuntimeModel {
    fn review_target(&self) -> Option<Target> {
        let super::session_flow::ChatSessionAttachment::Attached { session_id: viewer } =
            self.chat.attachment
        else {
            return None;
        };
        if self.chat.app.session_id() != Some(viewer) || !self.chat.app.child_panel_focused() {
            return None;
        }
        let row = self.chat.app.selected_monitor_summary()?;
        if row
            .location
            .as_ref()
            .is_some_and(|location| !location.primary || location.ambiguous)
        {
            return None;
        }
        let child = row.id;
        (child != viewer).then_some(Target { viewer, child })
    }

    /// Inspect the selected child's current approval without switching the active chat.
    pub(crate) fn review_workspace_request(&mut self) {
        if self.loop_state.modal_foreground() {
            return;
        }
        let (Some(target), Some(client), Some(handle)) = (
            self.review_target(),
            self.loop_state.foreground_client(),
            self.runtime_handle.clone(),
        ) else {
            self.chat
                .app
                .set_status("Select a child in a connected session to review approvals".to_owned());
            return;
        };
        let id = Uuid::new_v4();
        self.loop_state.workspace_review = Some(Review {
            id,
            target,
            phase: Phase::Loading,
        });
        tokio::spawn(async move {
            let result = client
                .scoped_permissions(ScopedPermissionQuery {
                    session_id: target.child,
                    batch_id: None,
                    after_permission_id: None,
                    limit: 2,
                })
                .await;
            let _ = handle
                .send(BcodeRuntimeMessage::WorkspaceReview(Box::new(Completion {
                    id,
                    outcome: Outcome::Loaded(result.ok()),
                })))
                .await;
        });
    }

    pub(super) fn workspace_review_key(
        &mut self,
        stroke: bmux_keyboard::KeyStroke,
    ) -> UiInvalidation {
        let Some(action) = self
            .settings
            .keymap()
            .action_for_key(BmuxScope::Permission, stroke)
        else {
            return UiInvalidation::None;
        };
        let target = self.review_target();
        let Some(review) = &mut self.loop_state.workspace_review else {
            return UiInvalidation::None;
        };
        if matches!(review.phase, Phase::Sending) {
            return UiInvalidation::None;
        }
        if action == BmuxAction::SelectCancel || Some(review.target) != target {
            self.loop_state.workspace_review = None;
            self.chat
                .app
                .set_status("Child review cancelled · no decision sent".to_owned());
            return UiInvalidation::Structural;
        }
        let id = review.id;
        let Some(decision) = review.choose(action) else {
            return UiInvalidation::Structural;
        };
        let (Some(client), Some(handle)) = (
            self.loop_state.foreground_client(),
            self.runtime_handle.clone(),
        ) else {
            self.loop_state.workspace_review = None;
            self.chat
                .app
                .set_status("Disconnected · no decision sent".to_owned());
            return UiInvalidation::Structural;
        };
        tokio::spawn(async move {
            let result = client.resolve_permissions_conditional(decision).await;
            let _ = handle
                .send(BcodeRuntimeMessage::WorkspaceReview(Box::new(Completion {
                    id,
                    outcome: Outcome::Decided(result.ok()),
                })))
                .await;
        });
        UiInvalidation::Structural
    }

    pub(super) fn finish_workspace_review(&mut self, completion: Completion) -> UiInvalidation {
        let target = self.review_target();
        let Some(review) = &mut self.loop_state.workspace_review else {
            return UiInvalidation::None;
        };
        if completion.id != review.id {
            return UiInvalidation::None;
        }
        let child = review.target.child;
        if self.chat.attached_session_id() != Some(review.target.viewer) {
            self.loop_state.workspace_review = None;
            return UiInvalidation::Structural;
        }
        let notice = match (&review.phase, completion.outcome) {
            (Phase::Loading, Outcome::Loaded(_)) if target != Some(review.target) => {
                "Selection changed · review again"
            }
            (Phase::Loading, Outcome::Loaded(result)) => match inspect(child, result) {
                Ok(phase) => {
                    review.phase = phase;
                    return UiInvalidation::Structural;
                }
                Err(notice) => notice,
            },
            (Phase::Sending, Outcome::Decided(result)) => {
                self.chat.app.request_monitor_refresh();
                self.chat
                    .replace_effect(super::effects::TuiEffect::ListPermissions);
                match result {
                    Some(ConditionalPermissionResult::Resolved { resolved: 1 }) => {
                        "Decision completed"
                    }
                    Some(ConditionalPermissionResult::Stale) => {
                        "Approval changed or already resolved · review again"
                    }
                    _ => "Decision not verified · inspect /inbox before acting again",
                }
            }
            _ => return UiInvalidation::None,
        };
        self.loop_state.workspace_review = None;
        self.chat.app.set_status(format!("Child {child}: {notice}"));
        UiInvalidation::Structural
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_tui::{buffer::Buffer, frame::Frame, geometry::Rect};

    fn checkpoint(child: SessionId) -> ScopedPermissionCheckpoint {
        serde_json::from_value(serde_json::json!({
            "identity": {"permission_id": "checkpoint", "checkpoint_digest": "a".repeat(64)},
            "permission": {
                "permission_id": "checkpoint", "session_id": child, "tool_call_id": "call",
                "tool_name": "shell", "arguments_json": "协调 👩‍💻 e\u{301}", "agent_id": "build",
                "can_remember_policy": true
            }
        }))
        .unwrap()
    }

    fn page(checkpoint: ScopedPermissionCheckpoint) -> ScopedPermissionLookup {
        ScopedPermissionLookup::Ready {
            checkpoints: vec![checkpoint],
            next_after: None,
        }
    }

    fn paint(review: &mut Review, width: u16, height: u16) -> String {
        let mut buffer = Buffer::empty(Rect::new(0, 0, width, height));
        let mut frame = Frame::new(&mut buffer);
        review.paint(
            &mut PaintCx::new(&mut frame),
            &TuiTheme::for_agent("test", None, false),
            &BmuxKeyMap::from_config(&bcode_config::TuiConfig::default()),
        );
        (0..height)
            .filter_map(|row| frame.buffer().row_symbols(row))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn both_decisions_require_visible_committed_confirmation_and_send_once() {
        for approved in [false, true] {
            let child = SessionId::new();
            let request = checkpoint(child);
            let mut review = Review {
                id: Uuid::new_v4(),
                target: Target {
                    viewer: SessionId::new(),
                    child,
                },
                phase: inspect(child, Some(page(request.clone()))).unwrap(),
            };
            let action = if approved {
                BmuxAction::PermissionApprove
            } else {
                BmuxAction::PermissionDeny
            };
            for (w, h) in [(0, 0), (8, 3)] {
                paint(&mut review, w, h);
                review.commit(true);
                assert!(review.choose(action).is_none());
            }
            let text = paint(&mut review, 120, 36);
            assert!(
                text.contains(&child.to_string())
                    && text.contains("checkpoint")
                    && text.contains("协调"),
                "{text}"
            );
            review.commit(true);
            assert!(review.choose(BmuxAction::SelectConfirm).is_none());
            assert!(review.choose(action).is_none());
            assert!(review.choose(BmuxAction::SelectConfirm).is_none());
            let text = paint(&mut review, 120, 36);
            assert!(
                text.contains(if approved {
                    "confirm APPROVE"
                } else {
                    "confirm DENY"
                }),
                "{text}"
            );
            assert!(review.choose(BmuxAction::SelectConfirm).is_none());
            review.commit(true);
            review.commit(false);
            assert!(review.choose(BmuxAction::SelectConfirm).is_none());
            paint(&mut review, 120, 36);
            review.commit(true);
            let decision = review.choose(BmuxAction::SelectConfirm).unwrap();
            assert_eq!(decision.session_id, child);
            assert_eq!(decision.expected, vec![request.identity]);
            assert_eq!(decision.approved, approved);
            assert!(
                !decision.remember
                    && decision.remember_scope.is_none()
                    && decision.batch_id.is_none()
            );
            assert!(review.choose(BmuxAction::SelectConfirm).is_none());
        }
    }

    #[tokio::test]
    async fn review_requires_a_live_viewer_and_unambiguous_local_selection() {
        let viewer = SessionId::new();
        let child = SessionId::new();
        let mut model = crate::root_program::review_test_model(viewer, &[]);
        let mut row = crate::tests::session_summary(child);
        row.parent_id = Some(viewer);
        let mut page = bcode_session_models::SessionChildPage {
            children: vec![row],
            next_after: None,
            complete: true,
            issues: vec![],
        };
        model.chat.app.apply_monitor_children(viewer, &page);
        assert!(model.review_target().is_none());
        model.chat.app.open_child_panel();
        model.chat.app.monitor_toggle_tree();
        assert_eq!(model.review_target().unwrap().child, child);
        model.chat.mark_stream_detached(viewer);
        assert!(model.review_target().is_none());
        model.chat.mark_attached(viewer);
        page.children[0].location = Some(bcode_session_models::SessionLocationSummary {
            primary: true,
            ambiguous: true,
            ..Default::default()
        });
        model.chat.app.apply_monitor_children(viewer, &page);
        assert!(model.review_target().is_none());
        drop(model);
    }

    #[tokio::test]
    async fn stale_selection_and_late_completions_never_replace_a_review() {
        use bmux_keyboard::{KeyCode, KeyStroke};
        let viewer = SessionId::new();
        let child = SessionId::new();
        let mut model = crate::root_program::review_test_model(viewer, &[]);
        model.review_workspace_request();
        assert!(model.loop_state.workspace_review.is_none());
        let id = Uuid::new_v4();
        let target = Target { viewer, child };
        model.loop_state.workspace_review = Some(Review {
            id,
            target,
            phase: Phase::Loading,
        });
        let loaded = |id| Completion {
            id,
            outcome: Outcome::Loaded(Some(page(checkpoint(child)))),
        };
        assert_eq!(
            model.finish_workspace_review(loaded(Uuid::new_v4())),
            UiInvalidation::None
        );
        assert!(model.loop_state.modal_foreground());
        // The child disappeared from the monitor between lookup and delivery.
        assert_eq!(
            model.finish_workspace_review(loaded(id)),
            UiInvalidation::Structural
        );
        assert!(model.loop_state.workspace_review.is_none());
        model.loop_state.workspace_review = Some(Review {
            id,
            target,
            phase: Phase::Loading,
        });
        let _ = model.workspace_review_key(KeyStroke::simple(KeyCode::Escape));
        assert!(model.loop_state.workspace_review.is_none());
        assert_eq!(
            model.finish_workspace_review(loaded(id)),
            UiInvalidation::None
        );
        assert_eq!(model.chat.attached_session_id(), Some(viewer));
        model.loop_state.workspace_review = Some(Review {
            id,
            target,
            phase: Phase::Sending,
        });
        let _ = model.finish_workspace_review(Completion {
            id,
            outcome: Outcome::Decided(Some(ConditionalPermissionResult::Stale)),
        });
        assert!(model.loop_state.workspace_review.is_none());
        assert!(model.chat.app.status().contains("review again"));
        drop(model);
    }

    #[test]
    fn ambiguous_foreign_and_inconsistent_observations_fail_closed() {
        let child = SessionId::new();
        let mut request = checkpoint(child);
        assert!(inspect(child, None).is_err());
        assert!(inspect(child, Some(ScopedPermissionLookup::Unavailable)).is_err());
        assert!(
            inspect(
                child,
                Some(ScopedPermissionLookup::Ready {
                    checkpoints: vec![request.clone()],
                    next_after: Some("more".into())
                })
            )
            .is_err()
        );
        assert!(
            inspect(
                child,
                Some(ScopedPermissionLookup::Ready {
                    checkpoints: vec![request.clone(), request.clone()],
                    next_after: None
                })
            )
            .is_err()
        );
        request.permission.interaction_route =
            Some(bcode_session_models::ExecutionInteractionRoute {
                version: 1,
                destination_session_id: child,
            });
        request.permission.session_id = SessionId::new();
        assert!(inspect(child, Some(page(request.clone()))).is_err());
        request.permission.session_id = child;
        request.identity.permission_id = "other".to_owned();
        assert!(inspect(child, Some(page(request))).is_err());
        let mut batch = checkpoint(child);
        batch.permission.batch = Some(bcode_session_models::PermissionBatchCorrelation {
            batch_id: "batch".into(),
            call_index: 0,
            call_count: 2,
        });
        assert!(inspect(child, Some(page(batch))).is_err());
    }
}

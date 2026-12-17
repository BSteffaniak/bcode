//! A user-authored next turn in a selected child. Never borrow the parent composer,
//! execution selections, or the coordinator agent's delegation identity.

use bcode_session_models::{PromptPlacement, SessionId, SessionSummary, SubmissionId};
use bcode_session_view_models::{SessionViewAction, SessionViewActionOutcome};
use bmux_tui::component::{Component, Constraints, LayoutCx};
use bmux_tui::composition::TextBlock;
use bmux_tui::event::Event;
use bmux_tui::geometry::{Insets, Rect, Size};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::prelude::Line;
use bmux_tui_components::modal_frame::{
    ModalFrame, ModalFrameComponent, ModalPlacement, ModalSizing,
};
use bmux_tui_components::text_input::{TextInputComponent, TextInputControl, TextInputState};
use bmux_tui_runtime::{Command, CommandKey};

use crate::foreground::ConfirmationPresentation as Presentation;
use crate::keymap::BmuxKeyMap;
use crate::root_program::{BcodeRuntimeMessage, BcodeRuntimeModel};
use crate::session_flow::ChatSessionAttachment;
use crate::text_input_flow;

const SCOPE: &str = "child_follow_up";

#[derive(Clone, Copy, PartialEq, Eq)]
struct Target {
    parent: SessionId,
    child: SessionId,
}

impl Target {
    fn matches(self, row: &SessionSummary) -> bool {
        if self.child == self.parent {
            return false;
        }
        row.id == self.child
            && row.parent_id == Some(self.parent)
            && row
                .location
                .as_ref()
                .is_none_or(|location| location.primary && !location.ambiguous)
    }

    fn action(self, submission_id: SubmissionId, text: String) -> SessionViewAction {
        SessionViewAction::SubmitMessage {
            submission_id,
            session_id: Some(self.child),
            launch_working_directory: None,
            text,
            placement: PromptPlacement::FollowUp,
            execution: Box::default(),
        }
    }

    async fn submit(
        self,
        client: &bcode_client::BcodeClient,
        id: SubmissionId,
        text: String,
    ) -> Result<(), &'static str> {
        let row = client
            .session_summary(self.child)
            .await
            .map_err(|_| "Could not verify child; not sent")?;
        if !self.matches(&row) {
            return Err("Child destination changed; not sent");
        }
        // SubmitMessage itself refuses managed targets. Never turn a refusal into
        // a managed submission, new session, steering request, or automatic retry.
        let outcome =
            bcode_session_view::execute_session_view_action(client, self.action(id.clone(), text))
                .await;
        match outcome {
            Ok(SessionViewActionOutcome::SubmissionAccepted {
                session_id,
                receipt,
            }) if session_id == self.child && receipt.submission_id == id => Ok(()),
            _ => Err("Acceptance unconfirmed; inspect the child before retrying"),
        }
    }
}

#[derive(PartialEq, Eq)]
enum Phase {
    Editing,
    Review,
    Confirmed,
    Sending(SubmissionId),
    Failed(&'static str),
}

/// Child-addressed draft and its confirmation state.
pub struct Dialog {
    target: Target,
    input: TextInputState,
    phase: Phase,
    presentation: Presentation,
}

impl BcodeRuntimeModel {
    fn follow_up_target(&self) -> Option<Target> {
        let ChatSessionAttachment::Attached { session_id: parent } = self.chat.attachment else {
            return None;
        };
        if self.chat.app.session_id() != Some(parent)
            || !self.chat.app.child_panel_focused()
            || self.chat.app.managed_execution_session().is_some()
        {
            return None;
        }
        let row = self.chat.app.selected_monitor_summary()?;
        let target = Target {
            parent,
            child: row.id,
        };
        target.matches(row).then_some(target)
    }

    /// Begin a separate, explicitly addressed follow-up from the focused monitor.
    pub(crate) fn follow_up_workspace_session(&mut self) {
        if self.loop_state.modal_foreground() {
            return;
        }
        let Some(target) = self.follow_up_target() else {
            self.chat
                .app
                .set_status("Select a direct child in this state location to follow up".into());
            return;
        };
        self.loop_state.child_follow_up = Some(Dialog {
            target,
            input: text_input_flow::empty_state(),
            phase: Phase::Editing,
            presentation: Presentation::Hidden,
        });
    }

    pub(crate) fn handle_child_follow_up(&mut self, event: &Event) {
        let Some(dialog) = &mut self.loop_state.child_follow_up else {
            return;
        };
        if dialog.handle(event, self.settings.keymap()) {
            self.loop_state.child_follow_up = None;
        }
    }

    pub(crate) fn take_child_follow_up_command(&mut self) -> Option<Command<BcodeRuntimeMessage>> {
        let dialog = self.loop_state.child_follow_up.as_ref()?;
        if dialog.phase != Phase::Confirmed {
            return None;
        }
        let target = dialog.target;
        let current = self.follow_up_target();
        let client = self.loop_state.foreground_client();
        let dialog = self.loop_state.child_follow_up.as_mut()?;
        let Some(client) = client.filter(|_| current == Some(target)) else {
            dialog.phase = Phase::Failed("Child selection unavailable or changed; not sent");
            return None;
        };
        let submission_id = SubmissionId(SessionId::new().to_string());
        let text = dialog.input.buffer().text().to_owned();
        dialog.phase = Phase::Sending(submission_id.clone());
        Some(Command::start_if_idle(
            CommandKey::new(format!("bcode.child_follow_up.{}", submission_id.0)),
            async move {
                let result = target.submit(&client, submission_id.clone(), text).await;
                Some(BcodeRuntimeMessage::ChildFollowUpFinished {
                    submission_id,
                    result,
                })
            },
        ))
    }

    pub(crate) fn finish_child_follow_up(
        &mut self,
        id: &SubmissionId,
        result: Result<(), &'static str>,
    ) {
        let Some(dialog) = &mut self.loop_state.child_follow_up else {
            return;
        };
        if !matches!(&dialog.phase, Phase::Sending(active) if active == id)
            || self.chat.app.session_id() != Some(dialog.target.parent)
        {
            return;
        }
        if let Err(message) = result {
            dialog.phase = Phase::Failed(message);
        } else {
            self.chat.app.set_status(format!(
                "Follow-up accepted for child {}",
                dialog.target.child
            ));
            self.loop_state.child_follow_up = None;
            self.chat.app.request_monitor_refresh();
        }
    }
}

impl Dialog {
    pub(super) const fn commit(&mut self, foreground: bool) {
        self.presentation.commit(foreground);
    }

    fn handle(&mut self, event: &Event, keymap: &BmuxKeyMap) -> bool {
        let policy = text_input_flow::single_line_policy();
        match event {
            Event::Key(stroke) => match keymap.action(SCOPE, *stroke) {
                Some("tui.control.cancel") => match self.phase {
                    Phase::Review => self.phase = Phase::Editing,
                    Phase::Confirmed | Phase::Sending(_) => (),
                    _ => return true,
                },
                Some("tui.control.submit") => match self.phase {
                    Phase::Editing if !self.input.buffer().text().trim().is_empty() => {
                        self.phase = Phase::Review;
                        self.presentation = Presentation::Hidden;
                    }
                    Phase::Review if matches!(self.presentation, Presentation::Committed) => {
                        self.phase = Phase::Confirmed;
                    }
                    _ => (),
                },
                _ if self.phase == Phase::Editing => {
                    let _ = text_input_flow::handle_key_in_scope(
                        &mut self.input,
                        keymap,
                        SCOPE,
                        *stroke,
                    );
                }
                _ => (),
            },
            Event::Paste(text) if self.phase == Phase::Editing => {
                let _ = TextInputControl::new(&policy).handle_paste(&mut self.input, text);
            }
            Event::Mouse(mouse) if self.phase == Phase::Editing => {
                let _ = TextInputControl::new(&policy).handle_mouse(&mut self.input, *mouse);
            }
            Event::Resize(_) => self.presentation = Presentation::Hidden,
            _ => (),
        }
        false
    }

    pub(crate) fn paint(
        &mut self,
        frame: &mut PaintCx<'_, '_>,
        theme: &crate::render::TuiTheme,
        keymap: &BmuxKeyMap,
    ) {
        let modal = ModalFrame::new(
            ModalSizing::new(Size::new(52, 8), Size::new(86, 12), Insets::all(1)),
            theme.modal_theme(),
        )
        .chrome(crate::render::dialog_chrome())
        .title(" Child follow-up ")
        .padding(Insets::all(1))
        .placement(ModalPlacement::Centered);
        let area = Rect::new(0, 0, frame.area().width, frame.area().height);
        let content = modal.content_area(area);
        let shell = ModalFrameComponent::new(SCOPE, modal, TextBlock::new(""));
        let layout = shell.layout(Constraints::tight(area.size()), &mut LayoutCx::new());
        shell.paint(&layout, frame);
        let destination = Line::raw(format!("To child: {}", self.target.child));
        let submit = keymap.hint(SCOPE, "tui.control.submit");
        let cancel = keymap.hint(SCOPE, "tui.control.cancel");
        let hint = Line::raw(match self.phase {
            Phase::Editing => format!("{submit} review   {cancel} cancel"),
            Phase::Review => format!("{submit} confirm send as user   {cancel} edit"),
            Phase::Confirmed | Phase::Sending(_) => "Sending follow-up…".to_owned(),
            Phase::Failed(message) => format!("{message}   {cancel} close"),
        });
        self.presentation = Presentation::Hidden;
        let policy = text_input_flow::single_line_policy();
        if content.height < 3 || usize::from(content.width) < destination.width().max(hint.width())
        {
            self.input.set_content_area(Rect::default(), &policy);
            frame.write_line(
                LocalRect::terminal(content),
                &Line::raw(format!("{cancel} back · enlarge terminal")),
            );
            return;
        }
        if self.phase == Phase::Review {
            self.presentation = Presentation::Painted;
        }
        let row = |y| LocalRect::terminal(Rect::new(content.x, y, content.width, 1));
        frame.write_line(row(content.y), &destination);
        frame.write_line(row(content.bottom() - 1), &hint);
        let input = Rect::new(content.x, content.y + 1, content.width, content.height - 2);
        self.input.set_content_area(input, &policy);
        let state = std::cell::RefCell::new(self.input.clone());
        let editor = TextInputComponent::new("child_follow_up.editor", &state, &policy)
            .style(theme.text)
            .selection_style(theme.selection)
            .focused(self.phase == Phase::Editing);
        let layout = editor.layout(Constraints::tight(input.size()), &mut LayoutCx::new());
        frame.with_child(
            i32::from(input.x),
            i64::from(input.y),
            LocalRect::new(0, 0, input.width, input.height),
            |cx| editor.paint(&layout, cx),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destination_requires_exact_local_direct_child() {
        let target = Target {
            parent: SessionId::new(),
            child: SessionId::new(),
        };
        let mut row = crate::tests::session_summary(target.child);
        assert!(!target.matches(&row));
        row.parent_id = Some(target.parent);
        assert!(target.matches(&row));
        row.location = Some(bcode_session_models::SessionLocationSummary::default());
        assert!(!target.matches(&row));
        let location = row.location.as_mut().unwrap();
        location.primary = true;
        location.ambiguous = true;
        assert!(!target.matches(&row));
        row.location = None;
        row.id = SessionId::new();
        assert!(!target.matches(&row));
    }

    #[test]
    fn action_is_literal_follow_up_never_parent_steering_or_session_creation() {
        let target = Target {
            parent: SessionId::new(),
            child: SessionId::new(),
        };
        let id = SubmissionId("follow-up".to_owned());
        let SessionViewAction::SubmitMessage {
            session_id: Some(destination),
            launch_working_directory: None,
            placement: PromptPlacement::FollowUp,
            submission_id,
            text,
            execution,
        } = target.action(id.clone(), "/literal text".to_owned())
        else {
            panic!("expected targeted follow-up")
        };
        assert_eq!(destination, target.child);
        assert_eq!(submission_id, id);
        assert_eq!(text, "/literal text");
        assert!(execution.agent_profile.is_none());
    }
}

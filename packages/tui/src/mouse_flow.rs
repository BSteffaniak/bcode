//! Chat mouse handling for the TUI.

use bmux_tui::event::{MouseButton, MouseEvent, MouseEventKind};
use bmux_tui_components::text_input::TextInputOutcome;

use super::session_flow::ActiveChat;

/// Return the hit-region id under a mouse event.
#[must_use]
pub fn mouse_hit_id(hits: &bmux_tui::hit::HitMap, mouse: MouseEvent) -> Option<String> {
    hits.hit_mouse(mouse)
        .map(|hit| hit.id().as_str().to_owned())
}

/// Handle one non-modal mouse event that does not require daemon work.
pub fn handle_non_permission_mouse(
    hit_id: Option<&str>,
    chat: &mut ActiveChat,
    mouse: MouseEvent,
) -> bool {
    match mouse.kind {
        MouseEventKind::ScrollUp if hit_id == Some("composer") => chat.app.previous_input_history(),
        MouseEventKind::ScrollDown if hit_id == Some("composer") => chat.app.next_input_history(),
        MouseEventKind::Down(MouseButton::Left) if hit_id == Some("composer") => {
            composer_mouse_changed(chat, mouse)
        }
        MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left)
            if chat.app.composer_mouse_selection_active() =>
        {
            composer_mouse_changed(chat, mouse)
        }
        MouseEventKind::ScrollUp
        | MouseEventKind::ScrollDown
        | MouseEventKind::Down(_)
        | MouseEventKind::Up(_)
        | MouseEventKind::Drag(_)
        | MouseEventKind::Move
        | MouseEventKind::ScrollLeft
        | MouseEventKind::ScrollRight => false,
    }
}

/// Handle a committed-frame permission action hit without blocking the root update task.
pub fn handle_permission_action_mouse(
    hit_id: Option<&str>,
    chat: &mut ActiveChat,
    loop_state: &mut super::chat_loop::ChatLoopState,
    mouse: MouseEvent,
) -> bool {
    let MouseEventKind::Down(MouseButton::Left) = mouse.kind else {
        return false;
    };
    let Some(hit_id) = hit_id else {
        return false;
    };
    let outcome = {
        let Some(dialog) = loop_state.permission_dialog.as_mut() else {
            return false;
        };
        if !dialog.was_read() {
            return false;
        }
        if hit_id == "permission-confirm:deny" {
            dialog.confirm_pending_decline()
        } else if hit_id == "permission-confirm:cancel" {
            dialog.cancel_pending_decline()
        } else if let Some(index) = permission_action_index(hit_id) {
            dialog.select_action(index)
        } else {
            return false;
        }
    };
    match outcome {
        super::permission_dialog::PermissionDialogOutcome::FocusChanged(label) => {
            chat.app.set_status(format!("permission choice: {label}"));
            true
        }
        super::permission_dialog::PermissionDialogOutcome::ConfirmationRequired(_) => {
            let status = loop_state
                .permission_dialog
                .as_ref()
                .and_then(|dialog| dialog.confirmation_prompt())
                .unwrap_or_else(|| "Confirm decline: Enter to confirm, Esc to cancel".to_owned());
            chat.app.set_status(status);
            true
        }
        super::permission_dialog::PermissionDialogOutcome::ConfirmationCancelled(label) => {
            chat.app
                .set_status(format!("decline cancelled · permission choice: {label}"));
            true
        }
        super::permission_dialog::PermissionDialogOutcome::Resolve(resolution) => {
            super::managed_flow::dispatch_permission_resolution(chat, loop_state, &resolution);
            true
        }
        super::permission_dialog::PermissionDialogOutcome::Ignored => false,
    }
}

fn permission_action_index(hit_id: &str) -> Option<usize> {
    hit_id.strip_prefix("permission-action:")?.parse().ok()
}

fn composer_mouse_changed(chat: &mut ActiveChat, mouse: MouseEvent) -> bool {
    matches!(
        chat.app.handle_composer_mouse(mouse),
        TextInputOutcome::Edited | TextInputOutcome::Redraw
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_tui::geometry::{Point, Rect};
    use bmux_tui::hit::{HitMap, HitRegion, HitRole};

    #[test]
    fn committed_transcript_hit_routes_pointer_events_to_scroll_region() {
        let area = Rect::new(2, 3, 20, 6);
        let hits = HitMap::new().with_region(
            HitRegion::new("transcript", area)
                .role(HitRole::Scroll)
                .layer(0),
        );
        let down = MouseEvent::new(MouseEventKind::Down(MouseButton::Left), Point::new(4, 5));
        let drag = MouseEvent::new(MouseEventKind::Drag(MouseButton::Left), Point::new(8, 5));

        assert_eq!(mouse_hit_id(&hits, down).as_deref(), Some("transcript"));
        assert_eq!(mouse_hit_id(&hits, drag).as_deref(), Some("transcript"));
        assert_eq!(
            hits.hit_mouse(drag).map(|hit| hit.role()),
            Some(HitRole::Scroll)
        );
    }
}

//! Process-local navigation. Only one in-flight open can own a rollback view;
//! committed history keeps editor and monitor choices, never transcript or live data.

use std::collections::{BTreeSet, VecDeque};

use bcode_session_view::navigation::SessionNavigationKey;
use bcode_tui_components::compact::truncate_width;
use bmux_text_edit::TextEditBuffer;

use super::{BmuxApp, PendingReasoningEffort, SessionId, monitor::MonitorState};
use crate::session_flow::ChatSessionAttachment;

const CAPACITY: usize = 16;
const MAX_DRAFT_BYTES: usize = 512 * 1024;

#[derive(Clone, Debug, Default)]
pub(super) struct Workspace {
    recent: VecDeque<(SessionId, LocalView)>,
    trail: VecDeque<(SessionId, String)>,
    origin: Option<(ChatSessionAttachment, Box<BmuxApp>)>,
}

impl Workspace {
    /// `id` was answered for: no view that may come back waits for it any more.
    pub(super) fn settle_released(&mut self, id: &bcode_session_models::SubmissionId) {
        for (_, view) in &mut self.recent {
            if view.released.as_ref() == Some(id) {
                view.released = None;
            }
        }
        if let Some((_, origin)) = &mut self.origin {
            origin.settle_released(id);
        }
    }
}

#[derive(Clone, Debug)]
struct LocalView {
    editor: TextEditBuffer,
    agent: Option<super::AgentSelection>,
    accent: Option<String>,
    effort: Option<PendingReasoningEffort>,
    generation: u64,
    monitor: MonitorState,
    selected: usize,
    expanded: BTreeSet<SessionNavigationKey>,
    released: Option<bcode_session_models::SubmissionId>,
}

impl LocalView {
    fn capture(app: &BmuxApp) -> Self {
        Self {
            editor: app.composer().clone(),
            agent: app.pending_agent.clone(),
            accent: app.pending_agent_accent.clone(),
            effort: app.pending_reasoning_effort.clone(),
            generation: app.reasoning_effort_generation,
            monitor: app.monitor.clone(),
            selected: app.child_panel_selected,
            expanded: app.child_expanded.clone(),
            released: app.pending_submissions.released().cloned(),
        }
    }

    fn restore(self, app: &mut BmuxApp) {
        *app.composer_mut() = self.editor;
        if let Some(agent) = self.agent {
            tracing::info!(target: "bcode_tui::agent", session = ?app.session_id(), agent = ?agent.id, "restored staged workspace agent");
            app.stage_agent(agent, self.accent);
        }
        app.pending_reasoning_effort = self.effort;
        app.reasoning_effort_generation = self.generation;
        app.refresh_thinking_label();
        app.monitor = self.monitor;
        app.child_panel_selected = self.selected;
        app.child_expanded = self.expanded;
        app.pending_submissions.set_released(self.released);
    }
}

impl BmuxApp {
    /// Last distinct session on the successful navigation path.
    pub fn previous_session_id(&self) -> Option<SessionId> {
        self.workspace.trail.back().map(|(id, _)| *id)
    }

    /// Compact tail of the path, including the current display title.
    pub fn workspace_breadcrumb(&self) -> Option<String> {
        self.breadcrumb_parts().map(|(text, _)| text)
    }

    // Keep the previous title distinct even when a title contains the separator.
    pub(super) fn breadcrumb_parts(&self) -> Option<(String, std::ops::Range<usize>)> {
        use bmux_tui::text::Line;
        let mut trail = self.workspace.trail.iter().rev();
        let (_, previous) = trail.next()?;
        let mut text = trail
            .next()
            .map_or_else(String::new, |(_, title)| format!("{title} › "));
        let start = Line::raw(&text).width();
        text.push_str(previous);
        let end = Line::raw(&text).width();
        text.push_str(" › ");
        text.push_str(&self.workspace_title());
        Some((text, start..end))
    }

    fn workspace_title(&self) -> String {
        let title = self
            .session_title()
            .unwrap_or_default()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if title.is_empty() {
            return if self.session_id.is_some() {
                "Session"
            } else {
                "New draft"
            }
            .to_owned();
        }
        truncate_width(&title, 22)
    }

    /// The view that comes back if the conversation being opened does not open.
    pub(crate) fn parked_view(&mut self) -> Option<(&mut ChatSessionAttachment, &mut Self)> {
        self.workspace
            .origin
            .as_mut()
            .map(|(attachment, origin)| (attachment, origin.as_mut()))
    }

    /// Superseding an open always starts from the last committed identity.
    pub(crate) fn rollback_open(&mut self) -> Option<ChatSessionAttachment> {
        let (attachment, origin) = self.workspace.origin.take()?;
        *self = *origin;
        Some(attachment)
    }

    /// Keep the old view intact until the matching open succeeds. An opening
    /// editor can be edited, but only starts with data for its own identity.
    pub(crate) fn stage_open(&mut self, origin: Self, attachment: ChatSessionAttachment) {
        if let Some(id) = self.session_id {
            if attachment.attached_session_id() == Some(id) && origin.session_id == Some(id) {
                LocalView::capture(&origin).restore(self);
            } else if let Some((_, view)) =
                origin.workspace.recent.iter().find(|(key, _)| *key == id)
            {
                view.clone().restore(self);
            }
        }
        self.workspace.origin = Some((attachment, Box::new(origin)));
    }

    /// Adopt only a matching opening editor, including an intentionally cleared
    /// draft. The persisted draft seeds a first visit with no local edits.
    pub(crate) fn finish_open(&mut self, opening: &mut Self, draft: Option<&str>) {
        let Some(id) = self.session_id.filter(|id| Some(*id) == opening.session_id) else {
            return;
        };
        let mut local = !opening.composer().is_empty() || opening.composer().can_undo();
        if let Some((attachment, origin)) = opening.workspace.origin.take() {
            local |= (attachment.attached_session_id() == Some(id)
                && origin.session_id == Some(id))
                || origin.workspace.recent.iter().any(|(key, _)| *key == id);
            self.commit_navigation(*origin, attachment);
        }
        LocalView::capture(opening).restore(self);
        if !local && let Some(text) = draft {
            self.replace_composer_with(text);
        }
    }

    /// Commit navigation only after successful attachment or explicit new draft.
    pub(crate) fn commit_navigation(
        &mut self,
        mut origin: Self,
        attachment: ChatSessionAttachment,
    ) {
        let mut workspace = std::mem::take(&mut origin.workspace);
        workspace
            .recent
            .retain(|(id, _)| Some(*id) != self.session_id);
        if let Some(id) = attachment
            .attached_session_id()
            .filter(|id| Some(*id) == origin.session_id && Some(*id) != self.session_id)
        {
            if origin.composer().text().len() <= MAX_DRAFT_BYTES
                && origin.monitor_filter().len() <= 4096
            {
                let mut view = LocalView::capture(&origin);
                view.editor.clear_history();
                workspace.recent.push_back((id, view));
                if workspace.recent.len() > CAPACITY {
                    workspace.recent.pop_front();
                }
            }
            workspace.trail.push_back((id, origin.workspace_title()));
        }
        if let Some(index) = workspace
            .trail
            .iter()
            .position(|(id, _)| Some(*id) == self.session_id)
        {
            workspace.trail.truncate(index);
        }
        if workspace.trail.len() > CAPACITY {
            workspace.trail.pop_front();
        }
        self.workspace = workspace;
    }
}

#[cfg(test)]
mod tests {
    use super::{BmuxApp, CAPACITY, ChatSessionAttachment, SessionId};

    #[test]
    fn bounded_navigation_evicts_the_oldest_editor_and_title() {
        let first = SessionId::new();
        let mut opening = BmuxApp::new_with_history(Some(first), &[], &[]);
        {
            let mut current = BmuxApp::new_with_history(Some(first), &[], &[]);
            current.replace_composer_with("evict me");
            for _ in 0..=CAPACITY {
                let session_id = current.session_id().unwrap();
                let mut next = BmuxApp::new_with_history(Some(SessionId::new()), &[], &[]);
                next.commit_navigation(current, ChatSessionAttachment::Attached { session_id });
                current = next;
            }
            assert_eq!(current.workspace.recent.len(), CAPACITY);
            assert_eq!(current.workspace.trail.len(), CAPACITY);
            assert!(!current.workspace.trail.iter().any(|(id, _)| *id == first));
            let session_id = current.session_id().unwrap();
            opening.stage_open(current, ChatSessionAttachment::Attached { session_id });
        }
        assert!(opening.composer().is_empty());
        drop(opening);
    }
}

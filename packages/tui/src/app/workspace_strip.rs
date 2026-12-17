//! Attachment-local activity chrome, independent of monitor filtering and focus.

use super::{BTreeMap, BmuxApp};
use bcode_session_models::{SessionActivity, SessionActivityCoverage, SessionActivityState};
use bcode_session_view::{child_attention::newest_observations, monitor::ActivityGroup};
use bmux_tui::text::{Line, Span};
use std::ops::Range;

// The first accepted observation is a baseline. A poll, coverage change or
// reordering of concurrent facts is not progress.
pub(super) fn progress_changed(old: &SessionActivity, new: &SessionActivity) -> bool {
    let changed = old.states.iter().any(|s| !new.states.contains(s))
        || new.states.iter().any(|s| !old.states.contains(s));
    let (Some(before), Some(after)) = (&old.evidence, &new.evidence) else {
        return changed;
    };
    changed
        || before
            .observed_event_sequence
            .zip(after.observed_event_sequence)
            .is_some_and(|(a, b)| b > a)
        || before.current_operation != after.current_operation
        || before.running != after.running
        || before.queued != after.queued
        || before.input_waits != after.input_waits
        || before.permission_waits != after.permission_waits
}

#[derive(Default)]
struct ActivityCounts {
    groups: BTreeMap<ActivityGroup, usize>,
    unread: usize,
    partial: bool,
    stale: bool,
}

/// Workspace labels and their visible hit ranges.
pub struct WorkspaceStrip {
    pub(crate) line: Line,
    pub(crate) attention: Range<usize>,
    pub(crate) previous: Range<usize>,
}

// Generated overflow markers are not part of either clickable label.
fn truncate(line: &Line, width: usize) -> (Line, usize) {
    let clipped = line.truncate(width);
    let visible = clipped
        .width()
        .saturating_sub(usize::from(line.width() > width));
    (clipped, visible)
}

impl BmuxApp {
    /// A peek or open acknowledges only the selected child, never its siblings.
    pub(crate) fn mark_workspace_read(&mut self) {
        if let Some(id) = self.selected_monitor_session() {
            self.monitor_refresh.unread.remove(&id);
        }
    }

    fn workspace_counts(&self) -> ActivityCounts {
        let mut counts = ActivityCounts {
            partial: !self.child_pages.is_empty()
                || self.child_cursors.values().any(Option::is_some)
                || self.child_activity_error.is_some()
                || self.child_activity.as_ref().is_none_or(|p| {
                    p.coverage != SessionActivityCoverage::Complete
                        || p.next_after.is_some()
                        || !p.issues.is_empty()
                }),
            stale: self.child_activity_error.is_some(),
            ..ActivityCounts::default()
        };
        let observations =
            newest_observations(self.child_activity.iter().chain(self.child_pages.values()));
        let ids: super::BTreeSet<_> = self
            .child_summaries
            .iter()
            .map(|s| s.id)
            .chain(observations.keys().copied())
            .collect();
        let waiting = self.attention.sessions();
        let now = crate::time_format::unix_time_millis(std::time::SystemTime::now());
        for id in ids {
            if Some(id) == self.session_id {
                continue;
            }
            let activity = observations.get(&id).map(|&(row, time)| {
                let stamp = self
                    .monitor_refresh
                    .observed
                    .get(&id)
                    .copied()
                    .unwrap_or(time);
                counts.stale |= stamp == 0 || stamp > now || now.saturating_sub(stamp) / 1000 > 10;
                row
            });
            counts.partial |= activity.is_none_or(|row| {
                row.states.is_empty()
                    || row.states.contains(&SessionActivityState::Unknown)
                    || row.evidence.as_ref().is_some_and(|e| !e.counts_complete)
            });
            let group = ActivityGroup::classify(activity, waiting.get(&id).is_some_and(|&n| n > 0));
            *counts.groups.entry(group).or_default() += 1;
            counts.unread += usize::from(self.monitor_refresh.unread.contains(&id));
        }
        counts
    }

    /// One owned BMUX row; normal single-session chat reserves no space.
    pub(crate) fn workspace_strip(&self, width: u16) -> Option<Line> {
        self.workspace_strip_layout(width).map(|strip| strip.line)
    }

    pub(crate) fn workspace_strip_layout(&self, width: u16) -> Option<WorkspaceStrip> {
        if width == 0 {
            return None;
        }
        let breadcrumb = self.breadcrumb_parts();
        if self.child_summaries.is_empty()
            && self.child_pages.is_empty()
            && self
                .child_activity
                .as_ref()
                .is_none_or(|p| p.descendants.is_empty())
        {
            return ActivityCounts::default().line(self, breadcrumb, usize::from(width));
        }
        self.workspace_counts()
            .line(self, breadcrumb, usize::from(width))
    }
}

impl ActivityCounts {
    fn line(
        mut self,
        app: &BmuxApp,
        breadcrumb: Option<(String, Range<usize>)>,
        width: usize,
    ) -> Option<WorkspaceStrip> {
        let theme = app.presented_theme();
        let mut line = Line::new();
        let mut attention = 0..0;
        let mut previous = 0..0;
        let mut add = |text: String, style| {
            if !line.spans.is_empty() {
                line.push_span(Span::styled(" · ", theme.muted));
            }
            let start = line.width();
            line.push_span(Span::styled(text, style));
            start..line.width()
        };
        if !self.groups.is_empty() {
            if let Some(n) = self.groups.remove(&ActivityGroup::Attention) {
                attention = add(format!("{n} attention"), theme.warning);
            }
            if self.unread > 0 {
                add(format!("{} unread", self.unread), theme.info);
            }
            if self.partial {
                add("partial".into(), theme.warning);
            }
            if self.stale {
                add("stale".into(), theme.muted);
            }
        }
        if let Some((path, title)) = breadcrumb {
            let (path, visible) = truncate(&Line::raw(path), 32);
            let offset = add(path.plain_text(), theme.text).start;
            previous = offset + title.start..offset + title.end.min(visible);
        }
        for (group, n) in self.groups {
            let style = match group {
                ActivityGroup::Failed => theme.error,
                ActivityGroup::Running | ActivityGroup::Queued => theme.info,
                _ => theme.muted,
            };
            add(format!("{n} {}", group.label().to_lowercase()), style);
        }
        if line.spans.is_empty() {
            return None;
        }
        let (line, visible) = truncate(&line, width);
        attention.end = attention.end.min(visible);
        previous.end = previous.end.min(visible);
        Some(WorkspaceStrip {
            line,
            attention,
            previous,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn breadcrumb_alone_is_bounded_and_solo_chat_is_quiet() {
        let app = BmuxApp::new_with_history(None, &[], &[]);
        assert!(app.workspace_strip(80).is_none());
        let path = "协调 👩‍💻 e\u{301}".repeat(12);
        for width in [1, 4, 32, 100, 2] {
            let strip = ActivityCounts::default()
                .line(&app, Some((path.clone(), 0..32)), width)
                .unwrap();
            let line = strip.line;
            assert_eq!(strip.previous, 0..line.width() - 1);
            assert!(line.width() <= width.min(32));
            assert!(line.plain_text().ends_with('…'));
        }
        drop(app);
    }
}

//! Local navigation over the loaded relationship window, independent of observation requests.

use super::{BTreeMap, BTreeSet, BmuxApp, SessionId};
use bcode_session_models::SessionActivity;
use bcode_session_view::{
    child_attention::newest_observations,
    monitor::{ActivityGroup, activity_sort_key},
    navigation::{SessionNavigationKey, SessionTreeRow, project_session_tree},
};

#[derive(Debug, Clone)]
pub(super) struct MonitorState {
    pub(super) tree: bool,
    filter: String,
    group_filter: Option<ActivityGroup>,
    collapsed: BTreeSet<ActivityGroup>,
    filtered_collapsed: BTreeSet<ActivityGroup>,
    // Explicit navigation wins over positional fallback, even after a temporary filter.
    anchor: Option<SessionId>,
    // First list item (including headings) while browsing independently of selection.
    pub(super) wheel_top: Option<usize>,
}

impl Default for MonitorState {
    fn default() -> Self {
        Self {
            tree: false,
            filter: String::new(),
            group_filter: None,
            collapsed: BTreeSet::from([ActivityGroup::Idle, ActivityGroup::Unavailable]),
            filtered_collapsed: BTreeSet::new(),
            anchor: None,
            wheel_top: None,
        }
    }
}

pub(super) struct Projection<'a> {
    pub(super) rows: Vec<SessionTreeRow>,
    pub(super) observations: BTreeMap<SessionId, (&'a SessionActivity, u64)>,
    pub(super) waiting: BTreeMap<SessionId, u32>,
    pub(super) selected: usize,
    headers: Vec<(ActivityGroup, usize, String, bool)>,
}

impl Projection<'_> {
    pub(super) fn needs_attention(&self, id: SessionId) -> bool {
        ActivityGroup::classify(
            self.observations.get(&id).map(|(activity, _)| *activity),
            self.waiting.contains_key(&id),
        ) == ActivityGroup::Attention
    }

    pub(super) fn overview(&self, root: Option<SessionId>) -> String {
        let mut attention = 0;
        let mut active = 0;
        let mut settled = 0;
        for (&id, (activity, _)) in &self.observations {
            if Some(id) != root {
                let group = ActivityGroup::classify(Some(activity), self.waiting.contains_key(&id));
                attention += usize::from(group == ActivityGroup::Attention);
                settled += usize::from(group == ActivityGroup::Settled);
                active += usize::from(bcode_session_view::child_activity::has_active_evidence(
                    activity,
                ));
            }
        }
        attention += self
            .waiting
            .keys()
            .filter(|&&id| Some(id) != root && !self.observations.contains_key(&id))
            .count();
        if self.observations.is_empty() {
            format!("Attention {attention} · awaiting activity · descendants unscanned")
        } else {
            format!(
                "Attention {attention} · {active} known active · {settled} settled · descendants partial/unscanned"
            )
        }
    }

    pub(super) fn groups(&self) -> Vec<(usize, String)> {
        self.headers
            .iter()
            .map(|(_, index, label, _)| (*index, label.clone()))
            .collect()
    }
}

impl BmuxApp {
    pub(super) fn monitor_tree(&self) -> Projection<'_> {
        let observations =
            newest_observations(self.child_activity.iter().chain(self.child_pages.values()));
        let mut waiting = self.attention.sessions();
        let loaded: BTreeSet<_> = self
            .child_summaries
            .iter()
            .map(|summary| summary.id)
            .collect();
        waiting.retain(|id, count| *count > 0 && loaded.contains(id));
        let filter = self.monitor.filter.trim().to_lowercase();
        let mut groups = BTreeMap::<ActivityGroup, Vec<usize>>::new();
        let mut matches = BTreeSet::new();
        for (index, summary) in self.child_summaries.iter().enumerate() {
            let activity = observations.get(&summary.id).map(|(activity, _)| *activity);
            let group = ActivityGroup::classify(activity, waiting.contains_key(&summary.id));
            if let Some(required) = self.monitor.group_filter {
                if required != group {
                    continue;
                }
            } else if !(filter.is_empty()
                || group.label().to_lowercase().contains(&filter)
                || summary.display_title().to_lowercase().contains(&filter)
                || summary.id.to_string().contains(&filter)
                || activity
                    .and_then(|a| a.evidence.as_ref()?.current_operation.as_deref())
                    .is_some_and(|op| op.to_lowercase().contains(&filter)))
            {
                continue;
            }
            matches.insert(index);
            groups.entry(group).or_default().push(index);
        }
        let mut rows = project_session_tree(
            &self.child_summaries,
            &self.child_expanded,
            (!self.monitor.tree || !filter.is_empty()).then_some(&matches),
            self.child_summaries.len(),
        )
        .rows;
        let mut headers = Vec::new();
        if !self.monitor.tree {
            // Preserve detached/cycle diagnostics without inheriting collapsed ancestry.
            let detached: BTreeSet<_> = rows
                .iter()
                .filter(|r| r.detached)
                .map(|r| r.source_index)
                .collect();
            rows.clear();
            let collapsed = if filter.is_empty() {
                &self.monitor.collapsed
            } else {
                &self.monitor.filtered_collapsed
            };
            for (ordinal, (group, mut indices)) in groups.into_iter().enumerate() {
                let hidden = collapsed.contains(&group)
                    && !indices
                        .iter()
                        .any(|&i| Some(self.child_summaries[i].id) == self.monitor.anchor);
                let marker = if hidden { ">" } else { "v" };
                let number = ordinal + 1;
                let shortcut = if self.effective_keymap.actions().next().is_none() {
                    number.to_string()
                } else {
                    self.shortcut_hint("monitor", &format!("tui.monitor.group{number}"))
                };
                headers.push((
                    group,
                    rows.len(),
                    format!("{marker} {shortcut} {} ({})", group.label(), indices.len()),
                    hidden,
                ));
                if !hidden {
                    indices.sort_by_key(|&i| activity_sort_key(&self.child_summaries[i]));
                    rows.extend(indices.into_iter().map(|source_index| SessionTreeRow {
                        source_index,
                        depth: 0,
                        ancestor_context: false,
                        detached: detached.contains(&source_index),
                    }));
                }
            }
        }
        let selected = rows
            .iter()
            .position(|r| Some(self.child_summaries[r.source_index].id) == self.monitor.anchor)
            .unwrap_or_else(|| self.child_panel_selected.min(rows.len().saturating_sub(1)));
        Projection {
            rows,
            observations,
            waiting,
            selected,
            headers,
        }
    }

    /// Selected loaded identity, never a heading or a filtered-out row.
    pub fn selected_monitor_session(&self) -> Option<SessionId> {
        self.selected_monitor_summary().map(|summary| summary.id)
    }

    /// The selected row's discovery metadata, never a grant to mutate it.
    pub(crate) fn selected_monitor_summary(&self) -> Option<&bcode_session_models::SessionSummary> {
        let view = self.monitor_tree();
        self.child_summaries
            .get(view.rows.get(view.selected)?.source_index)
    }

    /// A committed hit must still be visible. Keep the current presentation and viewport.
    pub(crate) fn select_monitor_hit(&mut self, id: SessionId) -> bool {
        let view = self.monitor_tree();
        let Some(index) = view
            .rows
            .iter()
            .position(|row| self.child_summaries[row.source_index].id == id)
        else {
            return false;
        };
        self.monitor.anchor = Some(id);
        self.child_panel_selected = index;
        true
    }

    /// Scroll from the committed list window, preserving pending wheel steps between frames.
    pub(crate) fn scroll_monitor(&mut self, hits: &bmux_tui::hit::HitMap, down: bool) {
        use crate::monitor_presentation::MonitorAction;
        let view = self.monitor_tree();
        let visible = hits.regions().iter().filter_map(|hit| {
            match MonitorAction::from_key(hit.id.as_str())? {
                action @ (MonitorAction::Select(_) | MonitorAction::Group(_)) => {
                    Some((hit.area.y, action))
                }
                _ => None,
            }
        });
        let Some((_, first)) = visible.clone().min_by_key(|(y, _)| *y) else {
            return;
        };
        let top = match first {
            MonitorAction::Group(i) => view.headers.get(i).map(|header| header.1 + i),
            MonitorAction::Select(id) => view
                .rows
                .iter()
                .position(|row| self.child_summaries[row.source_index].id == id)
                .map(|i| i + view.headers.partition_point(|header| header.1 <= i)),
            _ => None,
        };
        let Some(top) = top else {
            return;
        };
        let last = (view.rows.len() + view.headers.len()).saturating_sub(visible.count());
        let current = self.monitor.wheel_top.unwrap_or(top).min(last);
        self.monitor.wheel_top = Some(if down {
            current.saturating_add(1).min(last)
        } else {
            current.saturating_sub(1)
        });
    }

    /// Move through the full loaded projection, skipping group headings.
    pub fn move_monitor_selection(&mut self, down: bool) {
        self.clear_workspace_preview();
        self.monitor.wheel_top = None;
        let view = self.monitor_tree();
        let index = if down {
            (view.selected + 1).min(view.rows.len().saturating_sub(1))
        } else {
            view.selected.saturating_sub(1)
        };
        if let Some(row) = view.rows.get(index) {
            self.monitor.anchor = Some(self.child_summaries[row.source_index].id);
            self.child_panel_selected = index;
        }
    }

    fn reveal_monitor_ancestors(&mut self, session: SessionId) {
        let mut current = self.child_summaries.iter().find(|s| s.id == session);
        for _ in 0..self.child_summaries.len() {
            let Some(parent) = current.and_then(|s| s.parent_id) else {
                break;
            };
            current = self.child_summaries.iter().find(|s| s.id == parent);
            if let Some(summary) = current {
                self.child_expanded
                    .insert(SessionNavigationKey::from_summary(summary));
            }
        }
    }

    /// Select a loaded identity without opening the session.
    pub fn select_monitor_session(&mut self, session_id: SessionId) {
        if !self.child_summaries.iter().any(|s| s.id == session_id) {
            return;
        }
        self.reveal_monitor_session(session_id);
        self.open_child_panel();
    }

    fn reveal_monitor_session(&mut self, session_id: SessionId) {
        self.clear_workspace_preview();
        self.monitor.wheel_top = None;
        self.monitor.anchor = Some(session_id);
        if self.monitor.tree {
            self.reveal_monitor_ancestors(session_id);
        }
        if self.selected_monitor_session() != Some(session_id) {
            self.monitor_set_filter(String::new());
        }
    }

    /// Alternate between activity and the loaded relationship tree.
    pub fn monitor_toggle_tree(&mut self) {
        self.monitor.wheel_top = None;
        let selected = self.selected_monitor_session();
        self.monitor.tree = !self.monitor.tree;
        if let Some(id) = selected {
            self.monitor.anchor = Some(id);
            if self.monitor.tree {
                self.reveal_monitor_ancestors(id);
            }
        }
        self.child_panel_selected = 0;
    }

    /// Toggle the ordinal header in the filtered projection, not a row index.
    pub fn monitor_toggle_group(&mut self, index: usize) {
        self.clear_workspace_preview();
        let view = self.monitor_tree();
        let Some(&(group, offset, _, hidden)) = view.headers.get(index) else {
            return;
        };
        // Preserve the selected identity unless this toggle hides its group.
        // Collapsed headers can share an insertion point with the next group.
        let end = view.headers.get(index + 1).map_or(view.rows.len(), |h| h.1);
        let anchor = view
            .rows
            .get(view.selected)
            .filter(|_| !(offset..end).contains(&view.selected))
            .map(|row| self.child_summaries[row.source_index].id);
        self.child_panel_selected = view.selected;
        self.monitor.anchor = anchor;
        let collapsed = if self.monitor.filter.trim().is_empty() {
            &mut self.monitor.collapsed
        } else {
            &mut self.monitor.filtered_collapsed
        };
        if hidden {
            collapsed.remove(&group);
        } else {
            collapsed.insert(group);
        }
    }

    /// Search loaded titles, identities, groups and normalized operations locally.
    pub fn monitor_set_filter(&mut self, filter: String) {
        self.clear_workspace_preview();
        self.monitor.wheel_top = None;
        if self.monitor.anchor.is_none() {
            self.monitor.anchor = self.selected_monitor_session();
        }
        self.monitor.filter = filter;
        self.monitor.group_filter = None;
        self.monitor.filtered_collapsed.clear();
        self.child_panel_selected = 0;
    }

    /// Current local search text, or empty for all groups.
    #[must_use]
    pub fn monitor_filter(&self) -> &str {
        &self.monitor.filter
    }

    /// Cycle through activity filters without changing observation scope.
    pub fn monitor_cycle_filter(&mut self) {
        use ActivityGroup::{Attention, Failed, Idle, Queued, Running, Settled, Unavailable};
        let next = match self.monitor.group_filter {
            None => Some(Attention),
            Some(Attention) => Some(Running),
            Some(Running) => Some(Queued),
            Some(Queued) => Some(Failed),
            Some(Failed) => Some(Settled),
            Some(Settled) => Some(Idle),
            Some(Idle) => Some(Unavailable),
            Some(Unavailable) => None,
        };
        self.monitor_set_filter(next.map_or("", ActivityGroup::label).to_owned());
        self.monitor.group_filter = next;
    }

    /// Visit the next loaded decision or input request, wrapping across hidden branches.
    pub fn monitor_next_attention(&mut self) {
        self.select_next_attention();
    }

    /// Only review a request when its loaded row could actually be selected.
    pub(crate) fn select_next_attention(&mut self) -> bool {
        let view = self.monitor_tree();
        let mut attention: Vec<_> = self
            .child_summaries
            .iter()
            .filter(|s| view.needs_attention(s.id))
            .collect();
        attention.sort_by_key(|s| activity_sort_key(s));
        let selected = view
            .rows
            .get(view.selected)
            .map(|r| self.child_summaries[r.source_index].id);
        let index = attention
            .iter()
            .position(|s| Some(s.id) == selected)
            .map_or(0, |i| i + 1);
        let Some(target) = attention.get(index).or_else(|| attention.first()) else {
            return false;
        };
        let id = target.id;
        self.reveal_monitor_session(id);
        self.selected_monitor_session() == Some(id)
    }
}

pub(super) fn age_label(observed: u64, now: u64) -> String {
    if observed == 0 {
        "Observation time unavailable".to_owned()
    } else {
        bcode_session_view::child_attention::observation_age_label(observed, now)
    }
}

pub(super) fn evidence_label(activity: &SessionActivity) -> String {
    bcode_session_view::child_activity::activity_evidence_label(activity)
        .replace("unknown", "unavailable")
}

//! Zone grouping strategies and view filters.
//!
//! Grouping is pure: a session summary and the view's strategies determine its zone path,
//! so zone identities are stable across reloads. Those of plugin strategies are only as
//! stable as the [`PluginGrouper`]'s answers.

use std::path::{Component, Path};

use bcode_atlas_models::{DateBucket, GroupingStrategy, ViewFilters, ZoneKey};
use bcode_session_models::{SessionActivityState, SessionSummary};

use crate::graph::SessionNode;

/// Directory components that mark a Bcode-managed worktree: `<repo>/.bcode/worktrees/<name>`.
const WORKTREE_MARKER: [&str; 2] = [".bcode", "worktrees"];

const MS_PER_DAY: u64 = 86_400_000;

/// Supplies zone segments for plugin-contributed grouping strategies.
pub trait PluginGrouper {
    /// The zone segment for `summary` under plugin strategy `strategy`, or `None` to leave the
    /// session ungrouped at this level.
    fn segment(&self, strategy: &str, summary: &SessionSummary) -> Option<String>;
}

/// A grouper that knows no plugin strategies.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoPluginGroupers;

impl PluginGrouper for NoPluginGroupers {
    fn segment(&self, _strategy: &str, _summary: &SessionSummary) -> Option<String> {
        None
    }
}

/// Split a working directory into its project root and worktree name (`None` outside a
/// Bcode-managed worktree).
///
/// Outside one, the directory itself is the root, even when it is inside a repository.
#[must_use]
pub fn project_and_worktree(directory: &Path) -> (String, Option<String>) {
    let components: Vec<Component<'_>> = directory.components().collect();
    for index in 0..components.len() {
        let marker = components[index..]
            .iter()
            .take(2)
            .map(|component| component.as_os_str().to_string_lossy());
        if marker.eq(WORKTREE_MARKER
            .iter()
            .map(|part| std::borrow::Cow::Borrowed(*part)))
            && let Some(name) = components.get(index + 2)
        {
            let root: std::path::PathBuf = components[..index].iter().collect();
            return (
                root.display().to_string(),
                Some(name.as_os_str().to_string_lossy().into_owned()),
            );
        }
    }
    (directory.display().to_string(), None)
}

/// Civil `(year, month, day)` of a day count since the Unix epoch (proleptic Gregorian, UTC).
///
/// # Panics
///
/// With overflow checks enabled, when `days` is within 719,468 of [`i64::MAX`].
#[must_use]
pub const fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + if month <= 2 { 1 } else { 0 };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    (year, month as u32, day as u32)
}

fn date_segment(created_at_ms: u64, bucket: DateBucket) -> String {
    let days = i64::try_from(created_at_ms / MS_PER_DAY).unwrap_or(i64::MAX / 2);
    match bucket {
        DateBucket::Day => {
            let (year, month, day) = civil_from_days(days);
            format!("date:{year:04}-{month:02}-{day:02}")
        }
        DateBucket::Week => {
            // 1970-01-01 was a Thursday; weeks start on Monday.
            let monday = days - (days + 3).rem_euclid(7);
            let (year, month, day) = civil_from_days(monday);
            format!("week:{year:04}-{month:02}-{day:02}")
        }
        DateBucket::Month => {
            let (year, month, _) = civil_from_days(days);
            format!("month:{year:04}-{month:02}")
        }
    }
}

/// The zone path of a session under `strategies`, outermost first.
#[must_use]
pub fn zone_for(
    summary: &SessionSummary,
    strategies: &[GroupingStrategy],
    plugins: &dyn PluginGrouper,
) -> ZoneKey {
    zone_for_facts(
        Some(&summary.working_directory),
        Some(summary.created_at_ms),
        Some(summary),
        strategies,
        plugins,
    )
}

/// The zone path of a top-level plugin node placed by grouping facts, outermost first.
///
/// The node lands where a session with the same working directory and creation time would.
/// Levels whose fact is absent, and plugin strategies (which group sessions), are skipped.
#[must_use]
pub fn zone_for_plugin_node(
    working_directory: Option<&Path>,
    created_at_ms: Option<u64>,
    strategies: &[GroupingStrategy],
) -> ZoneKey {
    zone_for_facts(
        working_directory,
        created_at_ms,
        None,
        strategies,
        &NoPluginGroupers,
    )
}

fn zone_for_facts(
    working_directory: Option<&Path>,
    created_at_ms: Option<u64>,
    session: Option<&SessionSummary>,
    strategies: &[GroupingStrategy],
    plugins: &dyn PluginGrouper,
) -> ZoneKey {
    let split = working_directory.map(project_and_worktree);
    let mut zone = ZoneKey::root();
    for strategy in strategies {
        let segment = match strategy {
            GroupingStrategy::Project => split
                .as_ref()
                .map(|(project, _)| format!("project:{project}")),
            GroupingStrategy::WorkingDirectory => {
                working_directory.map(|directory| format!("cwd:{}", directory.display()))
            }
            GroupingStrategy::Worktree => split
                .as_ref()
                .map(|(_, worktree)| format!("worktree:{}", worktree.as_deref().unwrap_or("main"))),
            GroupingStrategy::Date(bucket) => {
                created_at_ms.map(|created| date_segment(created, *bucket))
            }
            GroupingStrategy::Plugin(name) => session
                .and_then(|summary| plugins.segment(name, summary))
                .map(|segment| format!("plugin:{name}:{segment}")),
        };
        if let Some(segment) = segment {
            zone = zone.child(segment);
        }
    }
    zone
}

/// A human label for a zone segment (the part after its `kind:` prefix).
#[must_use]
pub fn zone_label(segment: &str) -> &str {
    segment.split_once(':').map_or(segment, |(_, label)| label)
}

/// Whether a session passes the view's filters.
///
/// A session without activity data is neither idle nor failed until an observation says so:
/// hiding idle sessions keeps it, but showing only failed ones hides it.
#[must_use]
pub fn passes_filters(node: &SessionNode, filters: &ViewFilters, now_ms: u64) -> bool {
    let summary = &node.summary;
    if !filters.include_hidden && !summary.is_picker_visible() {
        return false;
    }
    if !filters.origin_app_ids.is_empty()
        && !summary.origin.as_ref().is_some_and(|origin| {
            filters
                .origin_app_ids
                .iter()
                .any(|app| app == &origin.app_id)
        })
    {
        return false;
    }
    if let Some(days) = filters.max_age_days
        && now_ms.saturating_sub(summary.updated_at_ms) > u64::from(days) * MS_PER_DAY
    {
        return false;
    }
    let states = node.states();
    if filters.only_failed && !states.contains(&SessionActivityState::Failed) {
        return false;
    }
    if !filters.show_idle && states == [SessionActivityState::Idle] {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use bcode_session_models::SessionId;

    use super::*;
    use crate::graph::tests::summary;

    #[test]
    fn worktrees_fold_into_their_project() {
        assert_eq!(
            project_and_worktree(Path::new("/src/repo/.bcode/worktrees/auth/packages")),
            ("/src/repo".to_owned(), Some("auth".to_owned()))
        );
        assert_eq!(
            project_and_worktree(Path::new("/src/repo")),
            ("/src/repo".to_owned(), None)
        );
    }

    #[test]
    fn zones_nest_in_strategy_order() {
        let mut session = summary(SessionId::new(), None, 1_766_000_000_000);
        session.working_directory = "/src/repo/.bcode/worktrees/auth".into();
        let zone = zone_for(
            &session,
            &[
                GroupingStrategy::Project,
                GroupingStrategy::Worktree,
                GroupingStrategy::Date(DateBucket::Month),
            ],
            &NoPluginGroupers,
        );
        assert_eq!(
            zone.0,
            ["project:/src/repo", "worktree:auth", "month:2025-12"]
        );
        assert_eq!(zone_label(&zone.0[1]), "auth");
        assert_eq!(zone_for(&session, &[], &NoPluginGroupers), ZoneKey::root());
    }

    #[test]
    fn civil_dates_and_weeks() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_439), (2025, 12, 17));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
        // 2025-12-17 is a Wednesday; its week starts Monday 2025-12-15.
        assert_eq!(
            date_segment(20_439 * MS_PER_DAY, DateBucket::Week),
            "week:2025-12-15"
        );
    }
}

//! Truthful activity labels from application-normalized evidence, never runtime logs.

use bcode_session_models::{
    SessionActivity, SessionActivityCoverage, SessionActivityPage, SessionActivityState,
};

/// Whether observed evidence indicates active or waiting work (idle is not completion).
#[must_use]
pub fn has_active_evidence(activity: &SessionActivity) -> bool {
    activity.states.iter().any(|state| {
        matches!(
            state,
            SessionActivityState::Running
                | SessionActivityState::Queued
                | SessionActivityState::PermissionWait
                | SessionActivityState::InputWait
        )
    })
}

/// Compact count describes only the bounded observed page, not an inferred subtree total.
#[must_use]
pub fn child_activity_label(page: &SessionActivityPage) -> String {
    child_activity_summary(Some(page), [], std::iter::empty(), false)
}

/// Summarize the newest observation per child. Loaded branches never establish
/// full subtree coverage, and retained observations may outlive a failed refresh.
#[must_use]
pub fn child_activity_summary<'a>(
    root: Option<&'a SessionActivityPage>,
    branches: impl IntoIterator<Item = &'a SessionActivityPage>,
    mut expected: impl Iterator<Item = bcode_session_models::SessionId>,
    refresh_failed: bool,
) -> String {
    use SessionActivityState as State;

    let mut partial = refresh_failed
        || root.is_none_or(|page| {
            page.coverage != SessionActivityCoverage::Complete
                || page.next_after.is_some()
                || !page.issues.is_empty()
        });
    let mut branches = branches.into_iter().peekable();
    partial |= branches.peek().is_some();
    let mut observed =
        crate::child_attention::newest_observations(root.into_iter().chain(branches));
    if let Some(page) = root {
        observed.remove(&page.own.session_id);
    }
    partial |= expected.any(|id| !observed.contains_key(&id));
    let now_ms = u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(u64::MAX);
    let is_stale = |time| time == 0 || time > now_ms || now_ms.saturating_sub(time) / 1000 > 10;
    let mut stale = root.is_some_and(|page| is_stale(page.observed_at_ms));
    let mut counts = [0_usize; 6];
    for (activity, time) in observed.values() {
        stale |= is_stale(*time);
        let states = &activity.states;
        partial |= states.is_empty() || states.contains(&State::Unknown);
        for (count, present) in counts.iter_mut().zip([
            states.contains(&State::PermissionWait) || states.contains(&State::InputWait),
            states.contains(&State::Failed),
            states.contains(&State::Interrupted),
            states.contains(&State::Running),
            states.contains(&State::Queued),
            states.contains(&State::Idle),
        ]) {
            *count += usize::from(present);
        }
    }
    let mut parts = Vec::new();
    for (count, label) in counts.into_iter().zip([
        "waiting",
        "failed",
        "interrupted",
        "running",
        "queued",
        "idle",
    ]) {
        if count > 0 {
            parts.push(format!("{count} {label}"));
        }
    }
    if parts.is_empty() {
        parts.push(
            if partial {
                "activity unavailable"
            } else {
                "none"
            }
            .to_owned(),
        );
    }
    if partial {
        parts.push("partial".to_owned());
    }
    if refresh_failed {
        parts.push("refresh failed".to_owned());
    }
    if stale {
        parts.push("stale".to_owned());
    }
    format!("children: {}", parts.join(" · "))
}

/// Combine a watch's loaded windows without retaining observations from an older
/// delivery. Continuations never claim whole-scope completeness on their own.
#[must_use]
pub fn combine_activity_windows(
    mut pages: Vec<SessionActivityPage>,
) -> Option<SessionActivityPage> {
    if pages.is_empty() {
        return None;
    }
    let mut page = pages.remove(0);
    let partial = page.next_after.is_some()
        || pages.iter().any(|window| {
            window.coverage != SessionActivityCoverage::Complete || window.next_after.is_some()
        });
    let mut observations = std::collections::BTreeMap::new();
    for window in std::iter::once(&page).chain(pages.iter()) {
        for activity in &window.descendants {
            let entry = observations
                .entry(activity.session_id)
                .or_insert_with(|| (window.observed_at_ms, activity.clone()));
            if window.observed_at_ms >= entry.0 {
                *entry = (window.observed_at_ms, activity.clone());
            }
        }
    }
    for window in pages {
        // Callers supply windows in cursor order, not observation-time order.
        // A terminal continuation must clear the previous page's cursor.
        page.next_after = window.next_after;
        if window.observed_at_ms >= page.observed_at_ms {
            page.own = window.own;
            page.observed_at_ms = window.observed_at_ms;
        }
        page.issues.extend(window.issues);
        if window.coverage == SessionActivityCoverage::Degraded {
            page.coverage = SessionActivityCoverage::Degraded;
        }
    }
    page.descendants = observations
        .into_values()
        .map(|(_, activity)| activity)
        .collect();
    if partial && page.coverage == SessionActivityCoverage::Complete {
        page.coverage = SessionActivityCoverage::Partial;
    }
    Some(page)
}

/// Independent runtime evidence; no assignment acceptance or completion is invented.
#[must_use]
pub fn activity_evidence_label(activity: &SessionActivity) -> String {
    use SessionActivityState as State;

    let evidence = activity.evidence.as_ref();
    let mut parts = Vec::new();
    for (state, count, label) in [
        (
            State::PermissionWait,
            evidence.map_or(0, |e| e.permission_waits),
            "permission wait",
        ),
        (
            State::InputWait,
            evidence.map_or(0, |e| e.input_waits),
            "input wait",
        ),
        (State::Running, evidence.map_or(0, |e| e.running), "running"),
        (State::Queued, evidence.map_or(0, |e| e.queued), "queued"),
    ] {
        if count > 0 {
            let plural = if count > 1 && matches!(state, State::PermissionWait | State::InputWait) {
                "s"
            } else {
                ""
            };
            parts.push(format!("{count} {label}{plural}"));
        } else if activity.states.contains(&state) {
            parts.push(label.to_owned());
        }
    }
    for (state, label) in [
        (State::Failed, "failed"),
        (State::Interrupted, "interrupted"),
        (State::Idle, "idle"),
    ] {
        if activity.states.contains(&state) {
            parts.push(label.to_owned());
        }
    }
    if parts.is_empty() {
        return "activity unavailable".to_owned();
    }
    if activity.states.contains(&State::Unknown) || evidence.is_some_and(|e| !e.counts_complete) {
        parts.push("partial".to_owned());
    }
    parts.join(" · ")
}

#[cfg(test)]
mod window_tests {
    use super::combine_activity_windows;
    use bcode_session_models::{
        SessionActivity, SessionActivityCoverage as Coverage, SessionActivityEvidence,
        SessionActivityPage, SessionActivityState as State, SessionId,
    };

    fn window(
        root: SessionId,
        observed_at_ms: u64,
        children: &[(SessionId, State)],
    ) -> SessionActivityPage {
        SessionActivityPage {
            own: SessionActivity {
                session_id: root,
                parent_id: None,
                states: vec![State::Idle],
                evidence: None,
            },
            descendants: children
                .iter()
                .map(|&(session_id, state)| SessionActivity {
                    session_id,
                    parent_id: Some(root),
                    states: vec![state],
                    evidence: None,
                })
                .collect(),
            next_after: None,
            coverage: Coverage::Complete,
            observed_at_ms,
            issues: vec![],
        }
    }

    #[test]
    fn out_of_order_windows_select_the_newest_observation_per_session() {
        let root = SessionId::new();
        let a = SessionId::new();
        let b = SessionId::new();
        let c = SessionId::new();
        let oldest = window(
            root,
            10,
            &[
                (a, State::Running),
                (b, State::Queued),
                (c, State::InputWait),
            ],
        );
        let middle = window(root, 20, &[(b, State::Failed)]);
        let mut newest = window(root, 30, &[(a, State::Interrupted)]);
        newest.own.states = vec![State::Running, State::PermissionWait];

        for pages in [
            vec![newest.clone(), oldest.clone(), middle.clone()],
            vec![middle.clone(), oldest.clone(), newest.clone()],
        ] {
            let combined = combine_activity_windows(pages).unwrap();
            assert_eq!(combined.observed_at_ms, 30);
            assert_eq!(combined.own, newest.own);
            assert_eq!(combined.descendants.len(), 3);
            assert!(combined.descendants.contains(&newest.descendants[0]));
            assert!(combined.descendants.contains(&middle.descendants[0]));
            assert!(combined.descendants.contains(&oldest.descendants[2]));
        }
    }

    #[test]
    fn own_only_window_does_not_erase_child_pagination() {
        let root = SessionId::new();
        let child = SessionId::new();
        let own = window(root, 20, &[]);
        let mut children = window(root, 10, &[(child, State::Queued)]);
        children.next_after = Some(child);
        for pages in [vec![own.clone(), children.clone()], vec![children, own]] {
            let combined = combine_activity_windows(pages).unwrap();
            assert_eq!(combined.coverage, Coverage::Partial);
            assert_eq!(combined.next_after, Some(child));
        }
    }

    #[test]
    fn coverage_preserves_continuation_gaps_and_all_degradation_reasons() {
        let root = SessionId::new();
        let complete = window(root, 30, &[]);
        assert_eq!(
            combine_activity_windows(vec![complete.clone()]),
            Some(complete.clone())
        );
        let mut continuation = window(root, 20, &[(SessionId::new(), State::Running)]);
        continuation.coverage = Coverage::Partial;
        continuation
            .issues
            .push("earlier children omitted".to_owned());
        let partial =
            combine_activity_windows(vec![continuation.clone(), complete.clone()]).unwrap();
        assert_eq!(partial.coverage, Coverage::Partial);
        assert_eq!(partial.next_after, None);

        let mut degraded = window(root, 10, &[]);
        degraded.coverage = Coverage::Degraded;
        degraded.issues.push("unverified child".to_owned());
        for pages in [
            vec![complete.clone(), degraded.clone(), continuation.clone()],
            vec![degraded.clone(), continuation.clone(), complete],
        ] {
            let combined = combine_activity_windows(pages).unwrap();
            assert_eq!(combined.coverage, Coverage::Degraded);
            assert!(combined.issues.contains(&continuation.issues[0]));
            assert!(combined.issues.contains(&degraded.issues[0]));
            assert_eq!(combined.descendants, continuation.descendants);
        }
    }

    #[test]
    fn simultaneous_windows_preserve_concurrent_facts_without_double_counting() {
        let root = SessionId::new();
        let child = SessionId::new();
        let mut running = window(root, 10, &[(child, State::Running)]);
        running.own.states = vec![State::Queued];
        running.descendants[0].evidence = Some(SessionActivityEvidence {
            running: 2,
            queued: 0,
            permission_waits: 0,
            input_waits: 0,
            counts_complete: false,
            observed_event_sequence: Some(7),
            current_operation: Some("review".to_owned()),
        });
        let mut waiting = window(root, 10, &[(child, State::PermissionWait)]);
        waiting.own.states = vec![State::InputWait];
        for pages in [
            vec![running.clone(), running.clone(), waiting.clone()],
            vec![waiting, running.clone(), running.clone()],
        ] {
            let combined = combine_activity_windows(pages).unwrap();
            assert!(combined.own.states.contains(&State::Queued));
            assert!(combined.own.states.contains(&State::InputWait));
            assert_eq!(combined.descendants.len(), 1);
            let observed = &combined.descendants[0];
            assert_eq!(observed.states.len(), 2);
            assert!(observed.states.contains(&State::Running));
            assert!(observed.states.contains(&State::PermissionWait));
            assert_eq!(observed.evidence, running.descendants[0].evidence);
        }
    }
}

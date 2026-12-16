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
    let active = page
        .descendants
        .iter()
        .filter(|activity| has_active_evidence(activity))
        .count();
    let coverage = match page.coverage {
        SessionActivityCoverage::Complete if page.next_after.is_none() => {
            "direct children observed"
        }
        SessionActivityCoverage::Complete | SessionActivityCoverage::Partial => "partial",
        SessionActivityCoverage::Degraded => "degraded",
    };
    format!("children: {active} known active · {coverage}")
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
    if activity.states.is_empty() {
        return "unknown".to_owned();
    }
    let states = activity
        .states
        .iter()
        .map(|state| match state {
            SessionActivityState::Running => "running",
            SessionActivityState::Queued => "queued",
            SessionActivityState::PermissionWait => "permission wait",
            SessionActivityState::InputWait => "input wait",
            SessionActivityState::Idle => "idle (not done)",
            SessionActivityState::Failed => "failed",
            SessionActivityState::Interrupted => "interrupted",
            SessionActivityState::Unknown => "unknown",
        })
        .collect::<Vec<_>>()
        .join(", ");
    activity.evidence.as_ref().map_or_else(
        || states.clone(),
        |evidence| {
            let counts = format!(
                "{} running · {} queued · {} permission · {} input{}",
                evidence.running,
                evidence.queued,
                evidence.permission_waits,
                evidence.input_waits,
                if evidence.counts_complete {
                    ""
                } else {
                    " known/partial"
                }
            );
            if evidence.counts_complete
                || evidence.running > 0
                || evidence.queued > 0
                || evidence.permission_waits > 0
                || evidence.input_waits > 0
            {
                format!("{states} · {counts}")
            } else {
                format!("{states} · counts unknown")
            }
        },
    )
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

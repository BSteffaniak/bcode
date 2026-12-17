//! Child monitor refresh scheduling and observation races.
use super::{BmuxApp, InvalidationKey, MONITOR_REFRESH_KEY, SessionId};
use bcode_session_models::{
    SessionActivity, SessionActivityCoverage, SessionActivityPage, SessionActivityState,
    SessionActivityWatchSnapshot, application::SessionApplicationFailure,
};

fn page(root: SessionId, child: SessionId, observed_at_ms: u64) -> SessionActivityPage {
    SessionActivityPage {
        own: SessionActivity {
            session_id: root,
            parent_id: None,
            states: vec![SessionActivityState::Idle],
            evidence: None,
        },
        descendants: vec![SessionActivity {
            session_id: child,
            parent_id: Some(root),
            states: vec![SessionActivityState::Running],
            evidence: None,
        }],
        next_after: None,
        coverage: SessionActivityCoverage::Complete,
        observed_at_ms,
        issues: Vec::new(),
    }
}

#[test]
fn visible_monitor_coalesces_requests_and_skips_busy_periodic_reads() {
    let mut app = BmuxApp::new_with_history(Some(SessionId::new()), &[], &[]);
    assert!(app.take_monitor_refresh().is_empty());
    app.open_child_panel();
    app.request_monitor_refresh();
    let requests = app.take_monitor_refresh();
    assert_eq!(requests.len(), 2);
    for mut request in requests {
        assert!(app.stamp_child_effect(&mut request));
    }
    assert!(app.take_monitor_refresh().is_empty());
    app.monitor_toggle_pin();
    app.release_child_panel_focus();
    let key = InvalidationKey::new(MONITOR_REFRESH_KEY);
    let due = app.monitor_refresh.deadline.unwrap();
    assert!(
        app.invalidation_requests(due)
            .iter()
            .any(|request| request.key == key)
    );
    app.handle_invalidations(std::slice::from_ref(&key), due);
    assert!(app.take_monitor_refresh().is_empty());
    app.invalidate_child_requests();
    app.handle_invalidations(
        std::slice::from_ref(&key),
        app.monitor_refresh.deadline.unwrap(),
    );
    assert_eq!(app.take_monitor_refresh().len(), 2);
    app.open_child_panel();
    app.toggle_child_panel();
    app.handle_invalidations(&[key], due);
    assert!(app.monitor_refresh.deadline.is_none());
    assert!(app.take_monitor_refresh().is_empty());
    drop(app);
}

#[test]
fn watch_errors_and_older_replacements_keep_the_accepted_observation() {
    let root = SessionId::new();
    let mut app = BmuxApp::new_with_history(Some(root), &[], &[]);
    let scope = app.child_watch_scope().unwrap();
    let accepted = page(root, SessionId::new(), 20);
    app.apply_activity_window(root, None, accepted.clone());
    let failure = SessionApplicationFailure {
        code: "pending".into(),
        message: "offline".into(),
    };
    for result in [Err(failure.clone()), Ok(page(root, SessionId::new(), 10))] {
        app.apply_child_watch_snapshot(
            &scope,
            SessionActivityWatchSnapshot {
                activity: vec![result],
                children: vec![Err(failure.clone())],
            },
        );
        assert_eq!(app.child_activity.as_ref(), Some(&accepted));
        assert!(
            app.monitor_presentation()
                .error
                .as_deref()
                .is_some_and(|e| e.contains("offline"))
        );
    }
    let mut reset = page(root, SessionId::new(), 30);
    reset.descendants.clear();
    app.apply_activity_window(root, None, reset.clone());
    app.apply_activity_window(root, None, accepted);
    assert_eq!(app.child_activity.as_ref(), Some(&reset));
}

#[test]
fn terminal_continuation_keeps_previous_observations_and_restarts_paging() {
    let root = SessionId::new();
    let cursor = SessionId::new();
    let mut app = BmuxApp::new_with_history(Some(root), &[], &[]);
    let mut first = page(root, cursor, 10);
    first.next_after = Some(cursor);
    first.coverage = SessionActivityCoverage::Partial;
    app.apply_activity_window(root, None, first);
    assert_eq!(app.monitor_activity_cursor(root), Some(cursor));
    app.apply_activity_window(root, Some(cursor), page(root, SessionId::new(), 20));
    assert_eq!(app.monitor_activity_cursor(root), None);
    let combined = app.child_activity.as_ref().unwrap();
    assert_eq!(combined.descendants.len(), 2);
    assert_eq!(combined.coverage, SessionActivityCoverage::Partial);
    drop(app);
}

//! Bounded monitor regressions with more siblings than fit in a preview.
use super::{BmuxApp, SessionId, session_summary};
use bcode_session_models::{
    SessionActivity, SessionActivityCoverage, SessionActivityPage, SessionActivityState as State,
    SessionChildPage,
};

fn siblings(root: SessionId) -> (SessionChildPage, SessionActivityPage) {
    let mut descendants = Vec::new();
    let children = (0..40)
        .map(|index| {
            let mut child = session_summary(SessionId::new());
            child.parent_id = Some(root);
            child.name = Some(format!("worker-{index:02}"));
            child.explicit_name.clone_from(&child.name);
            let state = match index {
                3 | 37 => State::Running,
                14 => State::PermissionWait,
                26 => State::Queued,
                // Loaded summary, but no corresponding observation.
                8 | 19 | 31 => return child,
                _ => State::Idle,
            };
            descendants.push(SessionActivity {
                session_id: child.id,
                parent_id: Some(root),
                states: vec![state],
                evidence: None,
            });
            child
        })
        .collect();
    (
        SessionChildPage {
            children,
            next_after: None,
            complete: true,
            issues: vec![],
        },
        SessionActivityPage {
            own: SessionActivity {
                session_id: root,
                parent_id: None,
                states: vec![State::Idle],
                evidence: None,
            },
            descendants,
            next_after: None,
            coverage: SessionActivityCoverage::Partial,
            observed_at_ms: 1,
            issues: vec![],
        },
    )
}

fn open(children: &SessionChildPage, activity: &SessionActivityPage) -> BmuxApp {
    let root = activity.own.session_id;
    let mut app = BmuxApp::new_with_history(Some(root), &[], &[]);
    app.apply_child_activity(Ok(activity.clone()));
    app.apply_monitor_children(root, children);
    app.open_child_panel();
    app
}

fn assert_selected(app: &BmuxApp, id: SessionId) {
    let view = app.monitor_presentation();
    assert_eq!(app.selected_monitor_session(), Some(id));
    assert_eq!(view.details.as_ref().map(|row| row.session_id), Some(id));
    assert_eq!(
        view.rows[view.selected.expect("visible selection")].session_id,
        id
    );
}

#[test]
fn scattered_activity_has_the_same_compact_order_for_reversed_pages() {
    let (mut children, mut activity) = siblings(SessionId::new());
    let active = [3, 14, 26, 37].map(|index| children.children[index].id);
    let preview = |app: &BmuxApp| {
        app.monitor_presentation()
            .rows
            .into_iter()
            .map(|row| row.session_id)
            .collect::<Vec<_>>()
    };
    let forward = preview(&open(&children, &activity));
    assert_eq!(forward.len(), active.len());
    assert!(active.iter().all(|id| forward.contains(id)));

    // Use a fresh app so an existing metadata cache cannot mask insertion-order ties.
    children.children.reverse();
    activity.descendants.reverse();
    assert_eq!(preview(&open(&children, &activity)), forward);
}

#[test]
fn rapid_priority_changes_keep_selection_through_filter_tree_and_reopen() {
    let root = SessionId::new();
    let (mut children, mut activity) = siblings(root);
    let target = children.children[37].id;
    let mut app = open(&children, &activity);
    app.select_monitor_session(target);
    assert_selected(&app, target);

    for tick in 0..32 {
        let state = if tick % 2 == 0 {
            State::InputWait
        } else {
            State::Running
        };
        activity.observed_at_ms += 1;
        activity.descendants.reverse();
        activity
            .descendants
            .iter_mut()
            .find(|row| row.session_id == target)
            .expect("observed worker")
            .states = vec![state];
        app.apply_child_activity(Ok(activity.clone()));
        children.children.reverse();
        app.apply_monitor_children(root, &children);
        assert_selected(&app, target);
        let view = app.monitor_presentation();
        assert_eq!(view.rows.len(), 4);
        assert_eq!(view.details.expect("selected worker").states, [state]);
    }

    app.monitor_set_filter("worker-37".to_owned());
    assert_eq!(app.monitor_presentation().rows.len(), 1);
    assert_selected(&app, target);
    app.monitor_set_filter(String::new());
    assert_eq!(app.monitor_presentation().rows.len(), 4);
    assert_selected(&app, target);
    app.monitor_toggle_tree();
    for (index, state) in [(39, State::Idle), (31, State::Unknown)] {
        let id = children.children[index].id;
        app.select_monitor_session(id);
        assert_selected(&app, id);
        assert_eq!(
            app.monitor_presentation()
                .details
                .expect("tree worker")
                .states,
            [state]
        );
    }
    app.select_monitor_session(target);
    assert_selected(&app, target);
    app.toggle_child_panel();
    assert!(!app.child_panel_open());
    app.open_child_panel();
    assert_selected(&app, target);
    app.monitor_toggle_tree();
    assert_selected(&app, target);
    drop(app);
}

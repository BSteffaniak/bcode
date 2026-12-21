//! Behavioral coverage for the activity-first monitor projection.
use super::*;
use SessionActivityState::{
    Failed, Idle, InputWait, Interrupted, PermissionWait, Queued, Running, Unknown,
};

fn fixture(states: &[Vec<SessionActivityState>]) -> (BmuxApp, SessionActivityPage) {
    let root = SessionId::new();
    let mut app = BmuxApp::new_with_history(Some(root), &[], &[]);
    let children: Vec<_> = (0..states.len())
        .map(|i| {
            let mut child = session_summary(SessionId::new());
            child.parent_id = Some(root);
            child.updated_at_ms = u64::try_from(i).unwrap();
            child.explicit_name = Some(format!("Worker {i}"));
            child
        })
        .collect();
    let descendants = children
        .iter()
        .zip(states)
        .map(|(summary, states)| SessionActivity {
            session_id: summary.id,
            parent_id: Some(root),
            states: states.clone(),
            evidence: None,
        })
        .collect();
    app.apply_monitor_children(
        root,
        &SessionChildPage {
            children,
            next_after: Some(SessionId::new()),
            complete: false,
            issues: vec![],
        },
    );
    let page = SessionActivityPage {
        own: SessionActivity {
            session_id: root,
            parent_id: None,
            states: vec![Idle],
            evidence: None,
        },
        descendants,
        next_after: None,
        coverage: SessionActivityCoverage::Partial,
        observed_at_ms: 0,
        issues: vec![],
    };
    app.apply_child_activity(Ok(page.clone()));
    (app, page)
}

#[test]
fn switcher_search_reaches_collapsed_settled_sessions() {
    let (mut app, page) = fixture(&[vec![SessionActivityState::Settled]]);
    app.toggle_child_panel();
    app.monitor_toggle_group(0);
    assert_eq!(app.selected_monitor_session(), None);
    app.monitor_set_searching(true);
    app.monitor_set_filter("worker 0".to_owned());
    assert_eq!(
        app.selected_monitor_session(),
        Some(page.descendants[0].session_id)
    );
}

#[test]
fn sidebar_preference_outlives_switcher_and_management_focus() {
    let (mut app, _) = fixture(&[vec![Running]]);
    assert_eq!(app.sidebar_width(), 36);
    app.restore_sidebar(true, 36);
    assert!(app.child_panel_open() && !app.child_panel_focused());
    app.focus_sidebar();
    assert!(app.child_panel_focused() && !app.monitor_overlay());
    app.toggle_child_panel();
    let quick = app.monitor_context();
    assert!(quick.pinned && quick.overlay && !quick.expanded);
    app.toggle_monitor_expanded();
    let manager = app.monitor_context();
    assert!(manager.pinned && manager.overlay && manager.expanded);
    app.toggle_monitor_expanded();
    assert_eq!(app.monitor_context(), quick);
    app.monitor_set_searching(true);
    app.toggle_child_panel();
    assert!(!app.monitor_searching() && !app.child_panel_focused());
    assert!(app.monitor_pinned() && app.child_panel_open());
    app.focus_sidebar();
    app.release_child_panel_focus();
    assert!(app.monitor_pinned() && !app.child_panel_focused());
    app.toggle_child_panel();
    app.monitor_toggle_pin();
    assert!(!app.child_panel_open() && !app.child_panel_focused());
    assert_eq!(app.sidebar_width(), 36);
    app.toggle_child_panel();
    app.monitor_toggle_pin();
    assert!(app.monitor_pinned() && !app.child_panel_focused());
    app.set_sidebar_width(0);
    assert_eq!(app.sidebar_width(), 36);
}

#[test]
fn strip_counts_each_loaded_child_once_regardless_of_filter() {
    let (mut app, _) = fixture(&[vec![Running, InputWait], vec![Running], vec![Idle]]);
    app.monitor_set_filter("not loaded".into());
    let line = app.workspace_strip(120).unwrap();
    assert_eq!(line.spans[0].style, app.presented_theme().warning);
    let text = line.plain_text();
    assert!(text.starts_with("1 attention · partial"));
    assert!(text.contains("1 running · 1 idle"));
    assert!(!text.contains("unread"));
    assert!(app.workspace_strip(0).is_none());
    for width in [1, 2, 12, 30, 80, 3] {
        assert!(app.workspace_strip(width).unwrap().width() <= usize::from(width));
    }
}

#[test]
fn strip_acknowledges_only_selected_progress_not_polls_or_navigation() {
    let (mut app, mut page) = fixture(&[vec![Running, Queued], vec![Queued]]);
    let strip = |app: &BmuxApp| app.workspace_strip(120).unwrap().plain_text();
    page.descendants[0].states.reverse();
    page.observed_at_ms = 10;
    app.apply_child_activity(Ok(page.clone()));
    assert!(!strip(&app).contains("unread"));
    page.observed_at_ms = 20;
    page.descendants[0].states = vec![PermissionWait];
    page.descendants[1].states = vec![Running];
    app.apply_child_activity(Ok(page.clone()));
    app.select_monitor_session(page.descendants[0].session_id);
    assert!(strip(&app).starts_with("1 attention · 2 unread"));
    app.mark_workspace_read();
    app.mark_workspace_read();
    app.apply_child_activity(Ok(page.clone()));
    assert!(strip(&app).starts_with("1 attention · 1 unread"));
    app.select_monitor_session(page.descendants[1].session_id);
    app.mark_workspace_read();
    assert!(!strip(&app).contains("unread"));
    page.descendants[1].states = vec![Queued];
    page.observed_at_ms = 15;
    app.apply_child_activity(Ok(page.clone()));
    assert!(!strip(&app).contains("unread"));
    page.observed_at_ms = 30;
    app.apply_child_activity(Ok(page));
    assert!(strip(&app).contains("1 unread"));
    app.apply_session_summary(&session_summary(SessionId::new()));
    assert!(app.workspace_strip(120).is_none());
}

#[test]
fn settled_is_expanded_and_filterable_separately_from_idle() {
    use SessionActivityState::Settled;
    let (mut app, _) = fixture(&[
        vec![Idle],
        vec![Settled],
        vec![Running, Settled],
        vec![Failed, Settled],
    ]);
    let groups = app.monitor_context().groups;
    assert_eq!(groups[2].1, "v 3 Settled (1)");
    assert_eq!(groups[3].1, "> 4 Idle (1)");
    let view = app.monitor_presentation();
    assert_eq!(view.rows[2].states, [Settled]);
    assert!(view.overview.contains("1 settled"));
    assert_eq!(
        crate::monitor_presentation::status_label(Settled).1,
        "Settled"
    );
    for label in [
        "Attention",
        "Running",
        "Queued",
        "Failed / interrupted",
        "Settled",
        "Idle",
    ] {
        app.monitor_cycle_filter();
        assert_eq!(app.monitor_filter(), label);
    }
}

#[test]
fn activity_groups_keep_concurrent_facts_and_collapsed_counts() {
    let (mut app, page) = fixture(&[
        vec![Idle],
        vec![Running],
        vec![Queued],
        vec![Failed],
        vec![Interrupted],
        vec![Unknown],
        vec![Running, Queued, InputWait],
        vec![Running],
    ]);
    let context = app.monitor_context();
    assert!(!context.tree);
    assert_eq!(
        context.groups,
        vec![
            (0, "v 1 Attention (1)".to_owned()),
            (1, "v 2 Running (2)".to_owned()),
            (3, "v 3 Queued (1)".to_owned()),
            (4, "v 4 Failed / interrupted (2)".to_owned()),
            (6, "> 5 Idle (1)".to_owned()),
            (6, "> 6 Unavailable (1)".to_owned()),
        ]
    );
    let view = app.monitor_presentation();
    assert_eq!(view.rows.len(), 6);
    assert_eq!(view.rows[0].states, [Running, Queued, InputWait]);
    assert_eq!(view.rows[1].session_id, page.descendants[7].session_id);
    assert!(!view.overview.contains("unknown"));
    assert!(!view.freshness.contains("unknown"));
    assert!(view.load_more);
    app.monitor_toggle_group(5);
    assert_eq!(app.monitor_presentation().rows.len(), 7);
    app.monitor_toggle_group(4);
    assert_eq!(app.monitor_presentation().rows.len(), 8);
    app.monitor_toggle_group(0);
    assert_eq!(
        app.selected_monitor_session(),
        Some(page.descendants[7].session_id)
    );
    app.monitor_next_attention();
    assert_eq!(
        app.selected_monitor_session(),
        Some(page.descendants[6].session_id)
    );
}

#[test]
fn scrolling_reorders_by_identity_and_filters_without_losing_the_anchor() {
    let (mut app, mut page) = fixture(&vec![vec![Running]; 18]);
    for _ in 0..15 {
        app.move_monitor_selection(true);
    }
    let selected = page.descendants[2].session_id;
    assert_eq!(app.selected_monitor_session(), Some(selected));
    assert_eq!(
        app.monitor_context().groups,
        [(0, "v 1 Running (18)".to_owned())]
    );
    assert_eq!(
        app.monitor_presentation().details.unwrap().session_id,
        selected
    );
    page.descendants[2].states = vec![PermissionWait];
    page.descendants[9].states = vec![InputWait];
    page.descendants.reverse();
    app.apply_child_activity(Ok(page.clone()));
    assert_eq!(app.selected_monitor_session(), Some(selected));
    app.monitor_cycle_filter();
    assert_eq!(app.monitor_presentation().rows.len(), 2);
    app.monitor_next_attention();
    assert_eq!(
        app.selected_monitor_session(),
        Some(page.descendants[8].session_id)
    );
    app.monitor_next_attention();
    assert_eq!(app.selected_monitor_session(), Some(selected));
    app.monitor_set_filter("wOrKeR 17".to_owned());
    assert_eq!(app.monitor_presentation().rows.len(), 1);
    app.monitor_set_filter("not present".to_owned());
    assert_eq!(app.selected_monitor_session(), None);
    app.monitor_set_filter(String::new());
    assert_eq!(app.selected_monitor_session(), Some(selected));
    app.monitor_toggle_tree();
    assert!(app.monitor_context().tree);
    assert_eq!(app.monitor_context().groups, []);
    assert_eq!(app.selected_monitor_session(), Some(selected));
}

#[test]
fn attention_reveals_loaded_work_below_a_collapsed_tree_branch() {
    let (mut app, page) = fixture(&[vec![Idle]]);
    let parent = page.descendants[0].session_id;
    let mut child = session_summary(SessionId::new());
    child.parent_id = Some(parent);
    let id = child.id;
    app.apply_monitor_children(
        parent,
        &SessionChildPage {
            children: vec![child],
            next_after: None,
            complete: true,
            issues: vec![],
        },
    );
    assert_eq!(app.monitor_presentation().rows, []);
    assert!(app.absorb_inbox_summary(Ok(crate::attention::fixtures::summary_for(id, true))));
    assert_eq!(app.selected_monitor_session(), Some(id));
    app.monitor_toggle_tree();
    assert_eq!(app.monitor_presentation().details.unwrap().depth, 1);
    app.move_monitor_selection(false);
    assert_eq!(app.expand_monitor_selected(), None);
    assert_eq!(app.monitor_presentation().rows.len(), 1);
    app.monitor_next_attention();
    assert_eq!(app.selected_monitor_session(), Some(id));
    assert_eq!(app.monitor_presentation().details.unwrap().depth, 1);
}

#[test]
fn group_offsets_and_shortcuts_stay_absolute_across_navigation_and_toggles() {
    let mut states = vec![vec![Running]; 18];
    states.extend([vec![InputWait], vec![Idle], vec![Unknown]]);
    let (mut app, page) = fixture(&states);
    for index in 0..19 {
        let (view, context) = app.monitor_frame();
        assert_eq!(view.rows.len(), 19);
        assert_eq!(view.selected, Some(index));
        assert_eq!(view.details.as_ref(), view.rows.get(index));
        assert_eq!(
            context.groups,
            [
                (0, "v 1 Attention (1)".to_owned()),
                (1, "v 2 Running (18)".to_owned()),
                (19, "> 3 Idle (1)".to_owned()),
                (19, "> 4 Unavailable (1)".to_owned()),
            ]
        );
        app.move_monitor_selection(true);
    }
    app.monitor_toggle_group(3);
    app.move_monitor_selection(true);
    let unavailable = page.descendants[20].session_id;
    assert_eq!(app.selected_monitor_session(), Some(unavailable));
    app.monitor_toggle_group(2);
    let (view, context) = app.monitor_frame();
    assert_eq!(context.groups[3], (20, "v 4 Unavailable (1)".to_owned()));
    assert_eq!(view.selected, Some(20));
    assert_eq!(view.rows[19].session_id, page.descendants[19].session_id);
    assert_eq!(view.rows[20].session_id, unavailable);
    app.monitor_toggle_group(1);
    assert_eq!(app.monitor_presentation().selected, Some(2));
    assert_eq!(app.selected_monitor_session(), Some(unavailable));
}

#[test]
fn all_collapsed_groups_can_reveal_a_session_without_a_cursor() {
    let (mut app, page) = fixture(&[vec![Idle], vec![Unknown]]);
    assert_eq!(app.selected_monitor_session(), None);
    app.monitor_toggle_group(1);
    assert_eq!(
        app.selected_monitor_session(),
        Some(page.descendants[1].session_id)
    );
    app.monitor_toggle_group(1);
    assert_eq!(app.selected_monitor_session(), None);
    app.monitor_toggle_group(0);
    assert_eq!(
        app.selected_monitor_session(),
        Some(page.descendants[0].session_id)
    );
}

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
fn clipped_activity_headings_keep_shortcuts_and_hits_across_preview_scroll() {
    use crate::monitor_presentation::{MonitorAction, MonitorStyles, paint_with_context};
    use bmux_tui::paint::PaintCx;

    let mut states = vec![vec![Running]; 18];
    states.extend([vec![InputWait], vec![Idle], vec![Unknown]]);
    let (mut app, page) = fixture(&states);
    let theme = render::TuiTheme::for_app(&app);
    let styles = MonitorStyles {
        text: theme.text,
        muted: theme.muted,
        border: theme.border,
        focused: theme.focused,
        raised: theme.raised,
        selection: theme.selection,
        info: theme.info,
        warning: theme.warning,
        error: theme.error,
    };
    for height in [6, 12, 6] {
        let area = Rect::new(0, 0, 22, height);
        let mut buffer = Buffer::empty(area);
        let hits = paint_with_context(
            &app.monitor_presentation(),
            &app.monitor_context(),
            area,
            true,
            styles,
            &mut PaintCx::new(&mut Frame::new(&mut buffer)),
        );
        let selected = app.selected_monitor_session().unwrap();
        assert!(
            hits.iter()
                .any(|hit| hit.action == MonitorAction::Select(selected))
        );
        for (index, label) in [(2, "> 3 Idle"), (3, "> 4 Unavailable")] {
            let hit = hits
                .iter()
                .find(|hit| hit.action == MonitorAction::Group(index))
                .unwrap();
            let line = buffer.row_symbols(hit.rect.y).unwrap();
            assert!(line.contains(label), "{line}");
        }
        for _ in 0..6 {
            app.move_monitor_selection(true);
        }
    }
    app.monitor_toggle_group(3);
    assert!(
        app.monitor_presentation()
            .rows
            .iter()
            .any(|row| row.session_id == page.descendants[20].session_id)
    );
    app.monitor_toggle_group(2);
    assert!(
        app.monitor_presentation()
            .rows
            .iter()
            .any(|row| row.session_id == page.descendants[19].session_id)
    );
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

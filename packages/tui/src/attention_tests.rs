use std::time::{Duration, Instant};

use bcode_config::notifications::{
    DesktopNotificationProtocol, DesktopNotificationScope, NotificationsConfig,
};
use bcode_inbox_plugin_models::{
    AttentionAction, AttentionCounts, AttentionGroup, AttentionItemBrief, AttentionKind,
    AttentionRelation, INBOX_CONTRACT_VERSION, InboxSummary, WorkflowContext,
};
use bcode_session_models::SessionId;

use super::{AttentionWatch, encode_desktop_output, indicator_forms};

fn session(n: u128) -> SessionId {
    SessionId(uuid::Uuid::from_u128(n))
}

fn item(id: &str, kind: AttentionKind, group: AttentionGroup) -> AttentionItemBrief {
    AttentionItemBrief {
        id: id.to_owned(),
        kind,
        group,
        relation: None,
        summary: format!("shell: cargo test {id}"),
        session_id: Some(session(7).into()),
        session_name: Some("Refactor".to_owned()),
        workflow: None,
        since_ms: None,
        actions: vec![AttentionAction::Approve, AttentionAction::Deny],
    }
}

fn summary(items: Vec<AttentionItemBrief>) -> InboxSummary {
    let mut counts = AttentionCounts::default();
    for item in &items {
        counts.total += 1;
        counts.mine += u32::from(item.group == AttentionGroup::Mine);
        *counts
            .by_kind
            .entry(item.kind.as_str().to_owned())
            .or_default() += 1;
        if let Some(session) = item.session_id {
            *counts.by_session.entry(session).or_default() += 1;
        }
    }
    InboxSummary {
        version: INBOX_CONTRACT_VERSION,
        viewer_session_id: None,
        counts,
        items,
        diagnostics: Vec::new(),
    }
}

fn permission(id: &str) -> AttentionItemBrief {
    item(id, AttentionKind::Permission, AttentionGroup::Mine)
}

/// A watch that has already absorbed one empty poll, so later items are arrivals.
fn started(config: NotificationsConfig, now: Instant) -> AttentionWatch {
    let mut watch = AttentionWatch::new(config, now);
    let update = watch.apply(now, None, None, Ok(summary(Vec::new())));
    assert!(update.notices.is_empty(), "nothing raised");
    watch
}

#[test]
fn startup_summarizes_existing_items_in_one_notice_and_does_not_repeat_them() {
    let now = Instant::now();
    let mut watch = AttentionWatch::new(NotificationsConfig::default(), now);
    let items = vec![
        permission("perm:a"),
        item("ask:b", AttentionKind::Question, AttentionGroup::Other),
        permission("perm:c"),
    ];
    let update = watch.apply(
        now,
        Some(session(1)),
        Some("alt+i"),
        Ok(summary(items.clone())),
    );
    assert_eq!(update.notices.len(), 1, "{:?}", update.notices);
    let notice = &update.notices[0];
    assert!(notice.contains("3 items are waiting"), "{notice}");
    assert!(notice.contains("2 approvals, 1 question"), "{notice}");
    assert!(notice.contains("2 related to this session"), "{notice}");
    assert!(notice.contains("open /inbox (alt+i)"), "{notice}");
    assert!(update.desktop.is_empty(), "nothing raised");

    let later = now + Duration::from_secs(60);
    let update = watch.apply(later, Some(session(1)), None, Ok(summary(items)));
    assert!(update.notices.is_empty(), "{:?}", update.notices);
    assert!(
        update.desktop.is_empty(),
        "items announced at startup raise no desktop notification"
    );
}

#[test]
fn a_new_item_is_noticed_once_with_its_origin_and_commands() {
    let now = Instant::now();
    let mut watch = started(NotificationsConfig::default(), now);
    let mut gated = permission("perm:new");
    gated.workflow = Some(WorkflowContext {
        run_id: "run-0123456789".to_owned(),
        definition: Some("release".to_owned()),
        task_id: Some(3),
        step_key: Some("build".to_owned()),
        run_session_id: None,
    });
    let update = watch.apply(now, None, Some("alt+i"), Ok(summary(vec![gated.clone()])));
    assert_eq!(update.notices.len(), 1);
    let notice = &update.notices[0];
    assert!(
        notice.contains("approval needed · shell: cargo test perm:new"),
        "{notice}"
    );
    assert!(notice.contains("session \"Refactor\""), "{notice}");
    assert!(
        notice.contains("workflow run run-0123 (release)"),
        "{notice}"
    );
    assert!(notice.contains("step build"), "{notice}");
    assert!(
        notice.contains("`bcode inbox approve perm:new`"),
        "{notice}"
    );
    assert!(notice.contains("`bcode inbox deny perm:new`"), "{notice}");

    let update = watch.apply(now, None, None, Ok(summary(vec![gated.clone()])));
    assert!(update.notices.is_empty(), "noticed once per id");
    // Gone and back (for example pushed out of the summary window): still not repeated.
    let _ = watch.apply(now, None, None, Ok(summary(Vec::new())));
    let update = watch.apply(now, None, None, Ok(summary(vec![gated])));
    assert!(update.notices.is_empty(), "nothing raised");
}

#[test]
fn several_new_items_share_one_notice_and_the_viewed_sessions_own_are_skipped() {
    let now = Instant::now();
    let mut watch = started(NotificationsConfig::default(), now);
    let mut own = permission("perm:own");
    own.session_id = Some(session(1).into());
    let update = watch.apply(now, Some(session(1)), None, Ok(summary(vec![own.clone()])));
    assert!(
        update.notices.is_empty(),
        "the viewed session shows its own requests"
    );
    let update = watch.apply(
        now,
        Some(session(1)),
        None,
        Ok(summary(vec![
            own,
            permission("perm:x"),
            permission("perm:y"),
        ])),
    );
    assert_eq!(update.notices.len(), 1);
    assert!(
        update.notices[0].contains("2 new items"),
        "{:?}",
        update.notices
    );
    assert!(!update.notices[0].contains("perm:own"));
}

#[test]
fn a_request_routed_to_the_viewed_session_is_not_noticed_again() {
    let now = Instant::now();
    let viewer = session(1);
    let routed_summary = |viewer_session_id| {
        // A workflow agent step's child asks; its route names the viewed session.
        let mut routed = permission("perm:routed");
        routed.session_id = Some(session(9).into());
        routed.relation = Some(AttentionRelation::RoutedToCurrentSession);
        let mut summary = summary(vec![routed]);
        summary.viewer_session_id = viewer_session_id;
        summary
    };

    let mut watch = started(NotificationsConfig::default(), now);
    let update = watch.apply(
        now,
        Some(viewer),
        None,
        Ok(routed_summary(Some(viewer.into()))),
    );
    assert!(
        update.notices.is_empty(),
        "the routed prompt pops up in the viewed session: {:?}",
        update.notices
    );

    // Relations describe the session the summary was asked about. Once the TUI shows another
    // session, the same relation no longer means the prompt is on screen.
    let mut watch = started(NotificationsConfig::default(), now);
    let update = watch.apply(
        now,
        Some(session(2)),
        None,
        Ok(routed_summary(Some(viewer.into()))),
    );
    assert_eq!(update.notices.len(), 1, "{:?}", update.notices);
}

#[test]
fn a_routed_prompt_can_name_the_workflow_step_it_comes_from() {
    let now = Instant::now();
    let mut watch = started(NotificationsConfig::default(), now);
    let mut routed = permission("perm:p-step");
    routed.session_name = Some("build · implement".to_owned());
    routed.workflow = Some(WorkflowContext {
        run_id: "run-0123456789".to_owned(),
        definition: Some("build".to_owned()),
        task_id: Some(3),
        step_key: Some("implement".to_owned()),
        run_session_id: Some(session(1).into()),
    });
    watch.apply(now, Some(session(1)), None, Ok(summary(vec![routed])));
    assert_eq!(
        watch.permission_origin("p-step").as_deref(),
        Some("session \"build · implement\" · workflow run run-0123 (build) · step implement")
    );
    assert_eq!(watch.permission_origin("p-other"), None);
}

#[test]
fn notices_can_be_turned_off() {
    let now = Instant::now();
    let config = NotificationsConfig {
        notices: false,
        ..NotificationsConfig::default()
    };
    let mut watch = AttentionWatch::new(config, now);
    assert!(
        watch
            .apply(now, None, None, Ok(summary(vec![permission("perm:a")])))
            .notices
            .is_empty(),
        "notices are off"
    );
    assert!(
        watch
            .apply(now, None, None, Ok(summary(vec![permission("perm:b")])))
            .notices
            .is_empty(),
        "notices are off"
    );
}

#[test]
fn desktop_notification_fires_once_after_the_delay() {
    let now = Instant::now();
    let mut watch = started(NotificationsConfig::default(), now);
    let pending = || Ok(summary(vec![permission("perm:a")]));
    assert!(
        watch.apply(now, None, None, pending()).desktop.is_empty(),
        "nothing raised"
    );
    // The next poll is scheduled for when the delay ends, not later.
    let due = watch.next_poll_at().expect("a poll");
    assert_eq!(due, now + Duration::from_secs(3));
    let early = now + Duration::from_millis(4_999);
    assert!(
        watch.apply(early, None, None, pending()).desktop.is_empty(),
        "nothing raised"
    );
    assert_eq!(watch.next_poll_at(), Some(now + Duration::from_secs(5)));
    let on_time = now + Duration::from_secs(5);
    let update = watch.apply(on_time, None, None, pending());
    assert_eq!(update.desktop.len(), 1);
    assert_eq!(update.desktop[0].title, "Bcode: Approval needed");
    assert!(update.desktop[0].body.contains("shell: cargo test perm:a"));
    let much_later = now + Duration::from_secs(600);
    assert!(
        watch
            .apply(much_later, None, None, pending())
            .desktop
            .is_empty(),
        "once per item"
    );
}

#[test]
fn an_item_answered_before_the_delay_never_notifies() {
    let now = Instant::now();
    let mut watch = started(NotificationsConfig::default(), now);
    let _ = watch.apply(now, None, None, Ok(summary(vec![permission("perm:a")])));
    let _ = watch.apply(
        now + Duration::from_secs(2),
        None,
        None,
        Ok(summary(Vec::new())),
    );
    let update = watch.apply(
        now + Duration::from_secs(10),
        None,
        None,
        Ok(summary(Vec::new())),
    );
    assert!(update.desktop.is_empty(), "nothing raised");
}

#[test]
fn desktop_notifications_respect_switches_kinds_and_scope() {
    let now = Instant::now();
    let later = now + Duration::from_secs(10);
    let run = |config: NotificationsConfig, item: AttentionItemBrief| {
        let mut watch = started(config, now);
        let _ = watch.apply(now, None, None, Ok(summary(vec![item.clone()])));
        watch
            .apply(later, None, None, Ok(summary(vec![item])))
            .desktop
    };
    assert!(
        run(
            NotificationsConfig {
                desktop: false,
                ..NotificationsConfig::default()
            },
            permission("perm:a")
        )
        .is_empty(),
        "disabled"
    );
    assert!(
        run(
            NotificationsConfig::default(),
            item(
                "gate:r:1:s/k",
                AttentionKind::WorkflowGate,
                AttentionGroup::Mine
            )
        )
        .is_empty(),
        "workflow gates are off by default"
    );
    assert_eq!(
        run(
            NotificationsConfig::default(),
            item("ask:q", AttentionKind::Question, AttentionGroup::Mine)
        )
        .len(),
        1
    );
    let unrelated = item("perm:o", AttentionKind::Permission, AttentionGroup::Other);
    assert!(
        run(NotificationsConfig::default(), unrelated.clone()).is_empty(),
        "only related items by default"
    );
    assert_eq!(
        run(
            NotificationsConfig {
                desktop_scope: DesktopNotificationScope::All,
                ..NotificationsConfig::default()
            },
            unrelated
        )
        .len(),
        1
    );
}

#[test]
fn an_unavailable_inbox_shows_nothing_and_backs_off() {
    let now = Instant::now();
    let mut watch = AttentionWatch::new(NotificationsConfig::default(), now);
    let _ = watch.apply(now, None, None, Ok(summary(vec![permission("perm:a")])));
    assert!(watch.indicator_counts().is_some());
    let update = watch.apply(
        now,
        None,
        None,
        Err("plugin bcode.inbox is not enabled".to_owned()),
    );
    assert!(update.changed && update.notices.is_empty() && update.desktop.is_empty());
    assert!(watch.indicator_counts().is_none());
    assert!(watch.sessions().is_empty());
    assert_eq!(watch.next_poll_at(), Some(now + Duration::from_secs(15)));
    // An unknown contract version is treated the same way.
    let mut future = summary(vec![permission("perm:b")]);
    future.version = INBOX_CONTRACT_VERSION + 1;
    let update = watch.apply(now, None, None, Ok(future));
    assert!(update.notices.is_empty(), "nothing raised");
    assert!(watch.indicator_counts().is_none());
}

#[test]
fn polls_do_not_overlap_and_stalled_polls_expire() {
    let now = Instant::now();
    let mut watch = AttentionWatch::new(NotificationsConfig::default(), now);
    assert!(
        watch.begin_poll(now, None).is_none(),
        "first poll waits a moment"
    );
    let start = now + Duration::from_secs(1);
    let request = watch.begin_poll(start, Some(session(1))).expect("due");
    assert_eq!(request.session_id, Some(session(1).into()));
    assert!(watch.begin_poll(start, None).is_none(), "one at a time");
    watch.request_soon(start);
    assert!(
        watch
            .begin_poll(start + Duration::from_secs(5), None)
            .is_none()
    );
    assert!(
        watch
            .begin_poll(start + Duration::from_secs(30), None)
            .is_some()
    );
}

#[test]
fn nothing_polls_when_every_announcement_is_off() {
    let config = NotificationsConfig {
        indicator: false,
        notices: false,
        desktop: false,
        bell: false,
        ..NotificationsConfig::default()
    };
    let watch = AttentionWatch::new(config, Instant::now());
    assert_eq!(watch.next_poll_at(), None);
}

#[test]
fn indicator_counts_and_session_badges_follow_the_summary() {
    let now = Instant::now();
    let mut watch = AttentionWatch::new(NotificationsConfig::default(), now);
    assert!(watch.indicator_counts().is_none());
    let _ = watch.apply(now, None, None, Ok(summary(Vec::new())));
    assert!(
        watch.indicator_counts().is_none(),
        "hidden when nothing waits"
    );
    let _ = watch.apply(now, None, None, Ok(summary(vec![permission("perm:a")])));
    assert_eq!(watch.indicator_counts().map(|counts| counts.total), Some(1));
    assert_eq!(watch.sessions().get(&session(7)), Some(&1));
    let changed = watch.set_config(
        NotificationsConfig {
            indicator: false,
            ..NotificationsConfig::default()
        },
        now,
    );
    assert!(changed);
    assert!(watch.indicator_counts().is_none());
}

#[test]
fn indicator_forms_lead_with_kinds_and_emphasize_related_items() {
    let counts = summary(vec![
        permission("perm:a"),
        item("ask:b", AttentionKind::Question, AttentionGroup::Other),
        item("ask:c", AttentionKind::Question, AttentionGroup::Other),
    ])
    .counts;
    assert_eq!(
        indicator_forms(&counts, Some("alt+i")),
        [
            "⚠ 1 approval, 2 questions (1 for you) · alt+i inbox",
            "⚠ 1 approval, 2 questions (1 for you)",
            "⚠ 3 waiting (1 for you)",
            "⚠ 3 (1)",
        ]
    );
    let unrelated = summary(vec![item(
        "gate:x",
        AttentionKind::WorkflowGate,
        AttentionGroup::Other,
    )])
    .counts;
    assert_eq!(
        indicator_forms(&unrelated, None),
        ["⚠ 1 gate · /inbox", "⚠ 1 gate", "⚠ 1 waiting", "⚠ 1"]
    );
}

#[test]
fn desktop_output_is_control_safe_and_honors_protocol_bell_and_tmux() {
    let notification = super::DesktopNotification {
        title: "Bcode: Approval needed".to_owned(),
        body: "rm -rf\x1b]0;evil\x07 now; really".to_owned(),
    };
    let osc9 = encode_desktop_output(
        std::slice::from_ref(&notification),
        &NotificationsConfig::default(),
        false,
    );
    let text = String::from_utf8(osc9).unwrap();
    assert!(text.starts_with("\x1b]9;Bcode: Approval needed: rm -rf"));
    assert!(text.ends_with('\x07'));
    assert_eq!(
        text.matches('\x1b').count(),
        1,
        "embedded escapes are neutralized"
    );
    assert_eq!(text.matches('\x07').count(), 1);

    let osc777 = String::from_utf8(encode_desktop_output(
        std::slice::from_ref(&notification),
        &NotificationsConfig {
            desktop_protocol: DesktopNotificationProtocol::Osc777,
            bell: true,
            ..NotificationsConfig::default()
        },
        false,
    ))
    .unwrap();
    assert!(osc777.starts_with("\x1b]777;notify;Bcode: Approval needed;rm -rf"));
    assert!(osc777.ends_with("\x07\x07"), "terminator, then the bell");

    let tmux = encode_desktop_output(
        std::slice::from_ref(&notification),
        &NotificationsConfig::default(),
        true,
    );
    assert!(tmux.starts_with(b"\x1bPtmux;\x1b\x1b]9;"));
    assert!(tmux.ends_with(b"\x1b\\"));

    let bell_only = encode_desktop_output(
        &[notification],
        &NotificationsConfig {
            desktop: false,
            bell: true,
            ..NotificationsConfig::default()
        },
        false,
    );
    assert_eq!(bell_only, b"\x07");
    assert!(
        encode_desktop_output(&[], &NotificationsConfig::default(), false).is_empty(),
        "nothing to send, nothing written"
    );
}

//! Behaviour and frame tests of the session and plugin bands.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use bcode_atlas::graph::SessionOutline;
use bcode_atlas::source::{SessionGlance, SubtreeProbe};
use bcode_atlas_models::DetailBand;
use bcode_atlas_models::plugin::{
    AtlasBadge, NodeParent, NodePresentation, PanelDecoration, PluginNode,
};
use bcode_plugin_models::tui_visual::{
    SerializedTuiRow, SerializedTuiSection, SerializedTuiSpan, SerializedTuiStyleRole,
};
use bcode_session_models::{
    SessionActivity, SessionActivityEvidence, SessionActivityState, SessionId, SessionMilestone,
    SessionMilestoneEntry, SessionMilestoneProvenance, SessionMilestoneSource, SessionSummary,
    SessionTitleSource,
};
use bcode_session_view::SessionView;
use bcode_session_view_models::{
    ChatMessageView, SessionViewSnapshot, ToolInvocationView, ToolInvocationViewStatus,
    ToolTimingView, TranscriptViewItem, TranscriptViewItemId, TranscriptViewItemKind,
};
use bmux_tui::buffer::Buffer;
use bmux_tui::component::{Component, ComponentRevision};
use bmux_tui::frame::Frame;
use bmux_tui::geometry::{Rect, Size};
use bmux_tui::hit::HitRegion;
use bmux_tui::paint::PaintCx;
use bmux_tui::snapshot::{check_snapshot, frame_snapshot};
use bmux_tui::style::Color;
use bmux_tui_components::plane::ActivityClock;
use serde_json::json;

use super::{
    AdapterVisual, BandBody, BandData, Cached, ChildRef, Motion, PluginData, SessionData,
    band_content, condensed_child_slots, label_line, point_tone,
};
use crate::theme::AtlasTheme;

// ---- fixtures -------------------------------------------------------------------------------

fn sid(n: u8) -> SessionId {
    format!("00000000-0000-4000-8000-0000000000{n:02x}")
        .parse()
        .expect("session id")
}

fn summary(n: u8, title: &str) -> SessionSummary {
    SessionSummary {
        parent_id: None,
        id: sid(n),
        name: None,
        explicit_name: Some(title.to_owned()),
        derived_title: None,
        automatic_title: None,
        automatic_title_source_sequence: None,
        title_source: SessionTitleSource::default(),
        client_count: 0,
        created_at_ms: 1,
        updated_at_ms: 1,
        working_directory: "/repo".into(),
        import: None,
        execution: None,
        location: None,
        origin: None,
    }
}

fn activity(n: u8, states: Vec<SessionActivityState>, operation: Option<&str>) -> SessionActivity {
    SessionActivity {
        session_id: sid(n),
        parent_id: None,
        states,
        evidence: Some(SessionActivityEvidence {
            running: 1,
            queued: 0,
            permission_waits: 0,
            input_waits: 0,
            counts_complete: true,
            observed_event_sequence: None,
            current_operation: operation.map(str::to_owned),
        }),
    }
}

fn glance(n: u8, states: Vec<SessionActivityState>) -> SessionGlance {
    SessionGlance {
        session_id: sid(n),
        states,
        current_operation: Some("Edit src/main.rs".to_owned()),
        model: Some("opus".to_owned()),
        tokens: Some(12_345),
        cost_usd: Some(0.42),
        last_result_preview: Some("All tests pass".to_owned()),
        child_count: Some(2),
        pending_interactions: Some(0),
        observed_at_ms: 10,
    }
}

fn milestone(sequence: u64, header: &str) -> SessionMilestoneEntry {
    SessionMilestoneEntry {
        event_sequence: sequence,
        timestamp_ms: sequence,
        milestone: SessionMilestone {
            evaluation_id: format!("e{sequence}"),
            source: SessionMilestoneSource {
                start_sequence: 1,
                end_sequence: 2,
                anchor_sequence: 1,
            },
            header: header.to_owned(),
            description: format!("{header} details"),
            provenance: SessionMilestoneProvenance {
                provider_id: "p".to_owned(),
                model_id: "m".to_owned(),
                input_truncated: false,
            },
        },
    }
}

fn outline(headers: &[&str]) -> SessionOutline {
    SessionOutline {
        milestones: headers
            .iter()
            .enumerate()
            .map(|(index, header)| milestone(index as u64 + 1, header))
            .collect(),
        next_after_sequence: None,
        caught_up: true,
        read_at_ms: 5,
    }
}

fn item(id: &str, sequence: u64, kind: TranscriptViewItemKind) -> TranscriptViewItem {
    TranscriptViewItem {
        id: TranscriptViewItemId::new(id),
        revision: 1,
        sequence: Some(sequence),
        timestamp_ms: None,
        output_location: None,
        streaming: false,
        kind,
    }
}

fn user(id: &str, sequence: u64, text: &str) -> TranscriptViewItem {
    item(
        id,
        sequence,
        TranscriptViewItemKind::UserMessage {
            message: ChatMessageView::plain(text),
        },
    )
}

fn assistant(id: &str, sequence: u64, text: &str) -> TranscriptViewItem {
    item(
        id,
        sequence,
        TranscriptViewItemKind::AssistantMessage {
            message: ChatMessageView::markdown(text),
        },
    )
}

fn tool(
    id: &str,
    sequence: u64,
    name: &str,
    command: &str,
    status: ToolInvocationViewStatus,
) -> TranscriptViewItem {
    item(
        id,
        sequence,
        TranscriptViewItemKind::ToolInvocation {
            tool: Box::new(ToolInvocationView {
                tool_call_id: id.to_owned(),
                producer_plugin_id: None,
                tool_name: Some(name.to_owned()),
                arguments_json: Some(json!({ "command": command }).to_string()),
                working_directory: None,
                request_draft: None,
                status,
                result_text: Some("ok".to_owned()),
                is_error: Some(false),
                result: None,
                presentation: None,
                timing: ToolTimingView::default(),
            }),
        },
    )
}

fn view(items: Vec<TranscriptViewItem>) -> SessionViewSnapshot {
    let mut snapshot = SessionView::new().snapshot().clone();
    snapshot.transcript.items = items;
    snapshot.revision = 7;
    snapshot
}

fn conversation() -> SessionViewSnapshot {
    view(vec![
        user("u1", 1, "Fix the flaky test in the scheduler"),
        assistant(
            "a1",
            2,
            "Looking at it.\nThe race is in `tick`.\nI will add a barrier.\nThen rerun.\nAnd report back.",
        ),
        tool(
            "t1",
            3,
            "shell",
            "cargo test",
            ToolInvocationViewStatus::Finished,
        ),
        tool(
            "t2",
            4,
            "read",
            "src/tick.rs",
            ToolInvocationViewStatus::Finished,
        ),
        tool(
            "t3",
            5,
            "shell",
            "rg barrier",
            ToolInvocationViewStatus::Finished,
        ),
        assistant("a2", 6, "Spawning a reviewer."),
        tool(
            "t4",
            7,
            "shell",
            "cargo test -p sched",
            ToolInvocationViewStatus::Running,
        ),
    ])
}

fn at(seconds_ms: u64) -> Motion {
    let since = Instant::now();
    Motion {
        clock: ActivityClock::DEFAULT,
        since,
        now: since + Duration::from_millis(seconds_ms),
    }
}

fn still() -> Motion {
    Motion::still(Instant::now())
}

struct Painted {
    rows: Vec<String>,
    hits: Vec<HitRegion>,
    snapshot: String,
    buffer: Buffer,
}

fn paint(component: &impl Component, width: u16, height: u16) -> Painted {
    let area = Rect::new(0, 0, width, height);
    let mut buffer = Buffer::empty(area);
    let mut frame = Frame::new(&mut buffer);
    {
        let mut cx = PaintCx::new(&mut frame);
        cx.paint_component(component, area);
    }
    let hits = frame.hits().regions().to_vec();
    let snapshot = frame_snapshot(&frame);
    drop(frame);
    let rows = (0..height)
        .map(|y| buffer.row_symbols(y).unwrap_or_default())
        .collect();
    Painted {
        rows,
        hits,
        snapshot,
        buffer,
    }
}

fn band(band: DetailBand, data: BandData<'_>, width: u16, height: u16) -> Painted {
    paint(&BandBody { band, data }, width, height)
}

fn text(painted: &Painted) -> String {
    painted.rows.join("\n")
}

fn snapshot_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/frame_snapshots")
        .join(format!("bands_{name}.snap"))
}

fn theme() -> &'static AtlasTheme {
    Box::leak(Box::new(AtlasTheme::default()))
}

// ---- Label -----------------------------------------------------------------------------------

#[test]
fn label_shows_status_title_and_first_badge_and_shrinks_the_title_first() {
    let summary = summary(1, "Refactor the scheduler");
    let activity = activity(1, vec![SessionActivityState::Settled], None);
    let decoration = PanelDecoration {
        session_id: sid(1),
        badges: vec![
            AtlasBadge::new("wt", Some(SerializedTuiStyleRole::Info)),
            AtlasBadge::new("second", None),
        ],
        status: Some("on branch x".to_owned()),
    };
    let decorations = [("worktree", &decoration)];
    let mut data = SessionData::empty(sid(1), bcode_atlas_models::DataTier::Activity);
    data.summary = Cached::Ready(&summary);
    data.activity = Cached::Ready(&activity);
    let data = data.with_decorations(&decorations);
    let band_data = BandData::session(data, theme(), still()).framed(false);

    let wide = band(DetailBand::Label, band_data, 40, 1);
    assert_eq!(wide.rows[0].trim_end(), "✓ Refactor the scheduler [wt]");
    // Narrow: the title gives up its cells; the glyph and the badge stay.
    let narrow = band(DetailBand::Label, band_data, 16, 1);
    assert!(narrow.rows[0].starts_with("✓ "), "{:?}", narrow.rows);
    assert!(
        narrow.rows[0].trim_end().ends_with("[wt]"),
        "{:?}",
        narrow.rows
    );
    assert!(narrow.rows[0].contains('…'), "{:?}", narrow.rows);
    // Framed: the title is the frame's, so the body shows the state instead.
    let framed = band(
        DetailBand::Label,
        BandData::session(data, theme(), still()),
        40,
        1,
    );
    assert_eq!(framed.rows[0].trim_end(), "✓ done [wt]");
    // The plane's label level always names the item.
    assert!(
        label_line(&band_data)
            .fitted(40)
            .spans
            .iter()
            .any(|span| span.content == "Refactor the scheduler")
    );
}

#[test]
fn label_steps_down_to_the_catalog_and_to_nothing_loaded() {
    let summary = summary(2, "Only a catalog row");
    let mut data = SessionData::empty(sid(2), bcode_atlas_models::DataTier::Catalog);
    data.summary = Cached::Ready(&summary);
    let catalog = band(
        DetailBand::Label,
        BandData::session(data, theme(), still()).framed(false),
        30,
        1,
    );
    assert_eq!(catalog.rows[0].trim_end(), "· Only a catalog row");

    let pending = SessionData::empty(sid(2), bcode_atlas_models::DataTier::Activity);
    let loading = band(
        DetailBand::Label,
        BandData::session(pending, theme(), still()).framed(false),
        30,
        1,
    );
    assert_eq!(loading.rows[0].trim_end(), "… loading…");
}

// ---- Card ------------------------------------------------------------------------------------

#[test]
fn card_fills_rows_in_as_tiers_arrive_without_moving_the_status_row() {
    let summary = summary(3, "Card");
    let activity = activity(3, vec![SessionActivityState::Running], Some("cargo test"));
    let glance = glance(3, vec![SessionActivityState::Running]);

    let mut data = SessionData::empty(sid(3), bcode_atlas_models::DataTier::Glance);
    data.summary = Cached::Ready(&summary);
    let loading = band(
        DetailBand::Card,
        BandData::session(data, theme(), still()),
        30,
        4,
    );
    assert_eq!(loading.rows[0].trim_end(), "… loading…");
    assert_eq!(loading.rows[1].trim_end(), "loading details…");

    data.activity = Cached::Ready(&activity);
    let observed = band(
        DetailBand::Card,
        BandData::session(data, theme(), still()),
        30,
        4,
    );
    assert_eq!(observed.rows[0].trim_end(), "⠋ running · cargo test");
    assert_eq!(observed.rows[1].trim_end(), "loading details…");

    data.glance = Cached::Ready(&glance);
    let full = band(
        DetailBand::Card,
        BandData::session(data, theme(), still()),
        44,
        4,
    );
    // The live activity evidence's operation wins over the glance's periodic sample.
    assert_eq!(full.rows[0].trim_end(), "⠋ running · cargo test");
    assert_eq!(
        full.rows[1].trim_end(),
        "opus · 12.3k tokens · $0.42 · 2 children"
    );
    assert_eq!(full.rows[2].trim_end(), "↳ All tests pass");
    check_snapshot(&snapshot_path("card_full_44x4"), &full.snapshot);
}

#[test]
fn card_shows_a_pending_permission_badge_before_the_runtime_rows() {
    let summary = summary(4, "Waiting");
    let mut activity = activity(
        4,
        vec![
            SessionActivityState::PermissionWait,
            SessionActivityState::Running,
        ],
        None,
    );
    if let Some(evidence) = activity.evidence.as_mut() {
        evidence.permission_waits = 2;
        evidence.input_waits = 1;
    }
    let mut data = SessionData::empty(sid(4), bcode_atlas_models::DataTier::Activity);
    data.summary = Cached::Ready(&summary);
    data.activity = Cached::Ready(&activity);
    let painted = band(
        DetailBand::Card,
        BandData::session(data, theme(), still()),
        50,
        3,
    );
    assert_eq!(painted.rows[0].trim_end(), "⚠ needs permission");
    assert_eq!(
        painted.rows[1].trim_end(),
        "⚑ 2 permission requests · 1 question"
    );
    // Too short for everything: the least important rows go.
    let short = band(
        DetailBand::Card,
        BandData::session(data, theme(), still()),
        50,
        1,
    );
    assert_eq!(short.rows[0].trim_end(), "⚠ needs permission");
    // The point takes the state's colour.
    assert_eq!(
        point_tone(&BandData::session(data, theme(), still())),
        theme().attention.fg.expect("attention colour")
    );
}

// ---- Outline ---------------------------------------------------------------------------------

#[test]
fn outline_shows_milestones_and_previews_or_says_they_are_loading() {
    let summary = summary(5, "Outline");
    let activity = activity(5, vec![SessionActivityState::Idle], None);
    let decoration = PanelDecoration {
        session_id: sid(5),
        badges: vec![AtlasBadge::new("wt", None)],
        status: Some("worktree feature-x".to_owned()),
    };
    let decorations = [("worktree", &decoration)];
    let mut data = SessionData::empty(sid(5), bcode_atlas_models::DataTier::Outline);
    data.summary = Cached::Ready(&summary);
    data.activity = Cached::Ready(&activity);
    data.glance = Cached::Absent;
    let data = data.with_decorations(&decorations);
    let loading = band(
        DetailBand::Outline,
        BandData::session(data, theme(), still()),
        40,
        10,
    );
    assert!(
        text(&loading).contains("loading milestones…"),
        "{}",
        text(&loading)
    );
    assert!(
        text(&loading).contains("worktree feature-x"),
        "{}",
        text(&loading)
    );

    let outline = outline(&["Found the race", "Added a barrier"]);
    let conversation = conversation();
    let ready = data.with_view(Cached::Ready(&conversation));
    let ready = SessionData {
        outline: Cached::Ready(&outline),
        ..ready
    };
    let painted = band(
        DetailBand::Outline,
        BandData::session(ready, theme(), still()),
        48,
        12,
    );
    let shown = text(&painted);
    assert!(
        shown.contains("◆ Found the race — Found the race details"),
        "{shown}"
    );
    assert!(shown.contains("◆ Added a barrier"), "{shown}");
    assert!(shown.contains("● Spawning a reviewer."), "{shown}");
    assert!(shown.contains("› Fix the flaky test"), "{shown}");
    check_snapshot(&snapshot_path("outline_48x12"), &painted.snapshot);
}

// ---- Condensed -------------------------------------------------------------------------------

fn condensed_fixture<'a>(
    summary: &'a SessionSummary,
    activity: &'a SessionActivity,
    conversation: &'a SessionViewSnapshot,
    children: &'a [ChildRef<'a>],
) -> SessionData<'a> {
    let mut data = SessionData::empty(summary.id, bcode_atlas_models::DataTier::Window);
    data.summary = Cached::Ready(summary);
    data.activity = Cached::Ready(activity);
    data.glance = Cached::Absent;
    data.with_view(Cached::Ready(conversation))
        .with_children(children)
}

#[test]
fn condensed_folds_tool_runs_truncates_messages_and_places_children_at_their_spawn() {
    let summary = summary(6, "Condensed");
    let activity = activity(6, vec![SessionActivityState::Running], None);
    let conversation = conversation();
    let child_summary = summary_child();
    let child_activity = activity_child();
    let mut child = SessionData::empty(child_summary.id, bcode_atlas_models::DataTier::Activity);
    child.summary = Cached::Ready(&child_summary);
    child.activity = Cached::Ready(&child_activity);
    let children = [ChildRef {
        data: child,
        anchor: Some(6),
    }];
    let data = condensed_fixture(&summary, &activity, &conversation, &children);
    let band_data = BandData::session(data, theme(), still());
    let painted = band(DetailBand::Condensed, band_data, 60, 20);
    let shown = text(&painted);
    assert!(shown.contains("⏺ 3 tool calls (shell ×2, read)"), "{shown}");
    assert!(
        shown.contains("› Fix the flaky test in the scheduler"),
        "{shown}"
    );
    // Four logical lines of the assistant message, then an ellipsis.
    assert!(shown.contains("I will add a barrier."), "{shown}");
    assert!(!shown.contains("And report back."), "{shown}");
    assert!(
        shown.contains("⏺ shell cargo test -p sched  running"),
        "{shown}"
    );
    check_snapshot(&snapshot_path("condensed_60x20"), &painted.snapshot);

    // The child's slot sits right after the item that spawned it, and its geometry is where
    // the placeholder card is painted.
    let slots = condensed_child_slots(&band_data, Size::new(60, 20));
    assert_eq!(slots.len(), 1);
    let slot = slots[0];
    assert_eq!(slot.child, child_summary.id);
    assert_eq!(slot.height, super::session::child_slot_rows(slot.width));
    let row = usize::try_from(slot.y).expect("row");
    assert!(
        painted.rows[row].contains("Reviewer"),
        "{:?} at {row}",
        painted.rows
    );
    assert!(
        painted.rows[row - 1].contains("Spawning a reviewer."),
        "{:?}",
        painted.rows
    );
    assert!(
        painted.rows[row + usize::try_from(slot.height).expect("rows")]
            .contains("cargo test -p sched"),
        "{:?}",
        painted.rows
    );
    // Non-interactive: no hit regions that could disagree with clipping.
    assert_eq!(painted.hits, Vec::<HitRegion>::new());

    // In panel cells: scaled from the measured size onto the panel's content rectangle.
    let rect = slot.in_panel(
        bcode_atlas_models::Point::new(1.0, 1.0),
        bcode_atlas_models::Size::new(120.0, 40.0),
    );
    assert!(
        (rect.y - f64::from(u32::try_from(slot.y).expect("row")).mul_add(2.0, 1.0)).abs() < 1e-9
    );
    assert!(
        f64::from(u32::try_from(slot.height).expect("rows"))
            .mul_add(-2.0, rect.height)
            .abs()
            < 1e-9
    );
}

fn summary_child() -> SessionSummary {
    let mut summary = summary(7, "Reviewer");
    summary.parent_id = Some(sid(6));
    summary
}

fn activity_child() -> SessionActivity {
    activity(7, vec![SessionActivityState::Running], Some("reading diff"))
}

#[test]
fn condensed_keeps_the_newest_items_when_short_and_loses_slots_that_scroll_away() {
    let summary = summary(8, "Short");
    let activity = activity(8, vec![SessionActivityState::Idle], None);
    let conversation = conversation();
    let child_summary = summary_child();
    let mut child = SessionData::empty(child_summary.id, bcode_atlas_models::DataTier::Catalog);
    child.summary = Cached::Ready(&child_summary);
    let children = [ChildRef {
        data: child,
        anchor: Some(1),
    }];
    let data = condensed_fixture(&summary, &activity, &conversation, &children);
    let band_data = BandData::session(data, theme(), still());
    let painted = band(DetailBand::Condensed, band_data, 60, 5);
    let shown = text(&painted);
    assert!(shown.contains("cargo test -p sched"), "{shown}");
    assert!(!shown.contains("Fix the flaky test"), "{shown}");
    assert_eq!(
        condensed_child_slots(&band_data, Size::new(60, 5)),
        Vec::new()
    );
}

#[test]
fn condensed_without_a_window_draws_the_outline_and_says_the_transcript_is_loading() {
    let summary = summary(9, "Loading");
    let outline = outline(&["Planned the change"]);
    let mut data = SessionData::empty(sid(9), bcode_atlas_models::DataTier::Window);
    data.summary = Cached::Ready(&summary);
    data.outline = Cached::Ready(&outline);
    let painted = band(
        DetailBand::Condensed,
        BandData::session(data, theme(), still()),
        40,
        8,
    );
    let shown = text(&painted);
    assert!(shown.contains("◆ Planned the change"), "{shown}");
    assert!(shown.contains("loading transcript…"), "{shown}");
}

// ---- Status motion and revisions ------------------------------------------------------------

#[test]
fn a_running_spinner_advances_with_the_clock_and_its_revision_follows_the_frame() {
    let summary = summary(10, "Spin");
    let activity = activity(10, vec![SessionActivityState::Running], None);
    let mut data = SessionData::empty(sid(10), bcode_atlas_models::DataTier::Activity);
    data.summary = Cached::Ready(&summary);
    data.activity = Cached::Ready(&activity);
    let start = at(0);
    let later = Motion {
        now: start.since + Duration::from_millis(600),
        ..start
    };
    let first = BandData::session(data, theme(), start);
    let second = BandData::session(data, theme(), later);
    let a = band(DetailBand::Label, first, 20, 1);
    let b = band(DetailBand::Label, second, 20, 1);
    assert_ne!(a.rows[0], b.rows[0]);
    assert_ne!(
        first.revision(DetailBand::Label),
        second.revision(DetailBand::Label)
    );

    // Reduced motion: still, and so is the revision.
    let reduced = |now| Motion {
        clock: ActivityClock::REDUCED,
        ..Motion { now, ..start }
    };
    assert_eq!(
        BandData::session(data, theme(), reduced(start.now)).revision(DetailBand::Card),
        BandData::session(data, theme(), reduced(later.now)).revision(DetailBand::Card)
    );
}

#[test]
fn an_issue_and_a_running_child_change_the_revision() {
    let parent = summary(13, "Parent");
    let child = summary(14, "Child");
    let running = activity(14, vec![SessionActivityState::Running], None);
    let start = at(0);
    let later = Motion {
        now: start.since + Duration::from_millis(600),
        ..start
    };
    let mut data = SessionData::empty(sid(13), bcode_atlas_models::DataTier::Activity);
    data.summary = Cached::Ready(&parent);
    let mut child_data = SessionData::empty(sid(14), bcode_atlas_models::DataTier::Activity);
    child_data.summary = Cached::Ready(&child);
    child_data.activity = Cached::Ready(&running);
    let children = [ChildRef {
        data: child_data,
        anchor: None,
    }];
    let damaged = [ChildRef {
        data: child_data.with_issue(Some("event log damaged")),
        anchor: None,
    }];
    for band in [DetailBand::Card, DetailBand::Condensed] {
        let plain = BandData::session(data, theme(), start).revision(band);
        let issue = data.with_issue(Some("event log damaged"));
        assert_ne!(
            plain,
            BandData::session(issue, theme(), start).revision(band)
        );
        assert_eq!(
            plain,
            BandData::session(data, theme(), later).revision(band)
        );
    }
    let condensed = |children, motion| {
        BandData::session(data.with_children(children), theme(), motion)
            .revision(DetailBand::Condensed)
    };
    assert_ne!(
        condensed(&children, start),
        condensed(&children, later),
        "the child's spinner turns"
    );
    assert_ne!(condensed(&children, start), condensed(&damaged, start));
}

#[test]
fn revisions_change_with_data_and_not_otherwise() {
    let summary = summary(11, "Rev");
    let glance_a = glance(11, vec![SessionActivityState::Idle]);
    let mut glance_b = glance(11, vec![SessionActivityState::Idle]);
    glance_b.observed_at_ms = 11;
    let mut data = SessionData::empty(sid(11), bcode_atlas_models::DataTier::Glance);
    data.summary = Cached::Ready(&summary);
    let pending = BandData::session(data, theme(), still()).revision(DetailBand::Card);
    assert_eq!(
        pending,
        BandData::session(data, theme(), still()).revision(DetailBand::Card)
    );
    data.glance = Cached::Ready(&glance_a);
    let a = BandData::session(data, theme(), still()).revision(DetailBand::Card);
    data.glance = Cached::Ready(&glance_b);
    let b = BandData::session(data, theme(), still()).revision(DetailBand::Card);
    assert_ne!(pending, a);
    assert_ne!(a, b);
    assert_ne!(a, ComponentRevision::default());
    // The content declares the same revision the band computes.
    let content = band_content(DetailBand::Card, &BandData::session(data, theme(), still()));
    assert_eq!(content.content_revision(), b);
}

#[test]
fn probes_and_listings_count_children_when_no_glance_does() {
    let summary = summary(12, "Parent");
    let probe = SubtreeProbe {
        session_id: sid(12),
        child_count: Some(5),
        has_descendants: Some(true),
        aggregate_states: vec![],
        complete: true,
    };
    let mut data = SessionData::empty(sid(12), bcode_atlas_models::DataTier::Activity);
    data.summary = Cached::Ready(&summary);
    data.probe = Some(&probe);
    let painted = band(
        DetailBand::Card,
        BandData::session(data, theme(), still()),
        30,
        3,
    );
    assert!(text(&painted).contains("5 children"), "{}", text(&painted));
}

// ---- Plugin nodes ----------------------------------------------------------------------------

fn plugin_node() -> PluginNode {
    let mut presentation = NodePresentation::titled("feature-x");
    presentation.status = Some(AtlasBadge::new(
        "dirty",
        Some(SerializedTuiStyleRole::Warning),
    ));
    presentation.badges = vec![AtlasBadge::new(
        "3 ahead",
        Some(SerializedTuiStyleRole::Info),
    )];
    presentation.body.summary = Some("Worktree of bcode".to_owned());
    presentation.body.target = Some("/repo/.bcode/worktrees/feature-x".to_owned());
    presentation.body.sections = vec![SerializedTuiSection {
        name: "files".to_owned(),
        label: Some("Changed files".to_owned()),
        rows: (1..=5)
            .map(|n| SerializedTuiRow {
                spans: vec![SerializedTuiSpan {
                    text: format!("file{n}.rs"),
                    role: Some(SerializedTuiStyleRole::DiffAdded),
                    ..SerializedTuiSpan::default()
                }],
            })
            .collect(),
    }];
    PluginNode {
        key: "feature-x".to_owned(),
        kind: "worktree".to_owned(),
        parent: NodeParent::Session { session_id: sid(1) },
        presentation,
        activation: None,
        visual: None,
    }
}

#[test]
fn plugin_nodes_draw_their_generic_presentation_per_band() {
    let node = plugin_node();
    let key = node.node_key("worktree");
    let data = |adapter| {
        BandData::plugin(
            PluginData {
                key: &key,
                node: &node,
                adapter,
            },
            theme(),
            still(),
        )
    };
    let leak = |node: &PluginNode| -> &'static PluginNode { Box::leak(Box::new(node.clone())) };
    let _ = leak;

    let label = band(DetailBand::Label, data(AdapterVisual::Unavailable), 30, 1);
    assert_eq!(label.rows[0].trim_end(), "● feature-x dirty");
    let card = text(&band(
        DetailBand::Card,
        data(AdapterVisual::Unavailable),
        40,
        6,
    ));
    assert!(
        card.contains("[3 ahead]") && card.contains("Worktree of bcode"),
        "{card}"
    );
    assert!(!card.contains("Changed files"), "{card}");
    let outline = band(
        DetailBand::Outline,
        data(AdapterVisual::Unavailable),
        40,
        12,
    );
    let shown = text(&outline);
    assert!(
        shown.contains("Changed files") && shown.contains("file3.rs"),
        "{shown}"
    );
    assert!(
        !shown.contains("file4.rs") && shown.contains("… 2 more"),
        "{shown}"
    );
    check_snapshot(&snapshot_path("plugin_outline_40x12"), &outline.snapshot);
    let condensed = text(&band(
        DetailBand::Condensed,
        data(AdapterVisual::Failed),
        40,
        14,
    ));
    assert!(condensed.contains("file5.rs"), "{condensed}");
    assert_eq!(
        point_tone(&data(AdapterVisual::Unavailable)),
        theme().attention.fg.expect("warning colour")
    );
}

#[test]
fn a_ready_adapter_replaces_the_sections_at_condensed_only() {
    let node = plugin_node();
    let key = node.node_key("worktree");
    let rows = [SerializedTuiRow {
        spans: vec![SerializedTuiSpan {
            text: "rich graph".to_owned(),
            ..SerializedTuiSpan::default()
        }],
    }];
    let data = BandData::plugin(
        PluginData {
            key: &key,
            node: &node,
            adapter: AdapterVisual::Ready {
                rows: &rows,
                revision: 1,
            },
        },
        theme(),
        still(),
    );
    let condensed = text(&band(DetailBand::Condensed, data, 40, 10));
    assert!(
        condensed.contains("rich graph") && !condensed.contains("file1.rs"),
        "{condensed}"
    );
    let outline = text(&band(DetailBand::Outline, data, 40, 10));
    assert!(
        !outline.contains("rich graph") && outline.contains("file1.rs"),
        "{outline}"
    );
}

// ---- Rendering matrix ------------------------------------------------------------------------

#[test]
fn every_band_stays_inside_zero_and_tiny_areas() {
    let summary = summary(13, "Tiny");
    let activity = activity(13, vec![SessionActivityState::Running], Some("op"));
    let glance = glance(13, vec![SessionActivityState::Running]);
    let conversation = conversation();
    let outline = outline(&["One"]);
    let mut data = SessionData::empty(sid(13), bcode_atlas_models::DataTier::Window);
    data.summary = Cached::Ready(&summary);
    data.activity = Cached::Ready(&activity);
    data.glance = Cached::Ready(&glance);
    data.outline = Cached::Ready(&outline);
    let data = data.with_view(Cached::Ready(&conversation));
    for band_kind in DetailBand::ALL {
        for (width, height) in [(0, 0), (0, 3), (3, 0), (1, 1), (2, 1), (3, 2), (5, 5)] {
            let body = BandBody {
                band: band_kind,
                data: BandData::session(data, theme(), still()).framed(false),
            };
            let mut cx = bmux_tui::component::LayoutCx::new();
            let layout = body.layout(
                bmux_tui::component::Constraints::tight(Size::new(width, height)),
                &mut cx,
            );
            assert!(
                layout.size.width <= u64::from(width),
                "{band_kind:?} {width}x{height}"
            );
            assert!(
                layout.size.height <= u64::from(height),
                "{band_kind:?} {width}x{height}"
            );
            if width > 0 && height > 0 {
                let painted = paint(&body, width, height);
                assert_eq!(painted.hits, Vec::<HitRegion>::new());
            }
        }
    }
}

#[test]
fn wide_and_combining_titles_truncate_on_cell_boundaries() {
    for title in [
        "数据库迁移工具重构",
        "🚀🚀🚀 launch the rockets",
        "e\u{301}cole cafe\u{301} re\u{301}sume\u{301}",
    ] {
        let summary = summary(14, title);
        let mut data = SessionData::empty(sid(14), bcode_atlas_models::DataTier::Catalog);
        data.summary = Cached::Ready(&summary);
        let band_data = BandData::session(data, theme(), still()).framed(false);
        for width in 1..=14u16 {
            let painted = band(DetailBand::Label, band_data, width, 1);
            let line = label_line(&band_data).fitted(usize::from(width));
            assert!(
                line.width() <= usize::from(width),
                "{title} at {width}: {}",
                line.width()
            );
            // Every cell of the row belongs to the painted line; nothing spills.
            assert_eq!(painted.buffer.area().width, width);
        }
        let wide = band(DetailBand::Label, band_data, 40, 1);
        assert!(
            wide.rows[0].contains(title.split(' ').next().unwrap_or(title))
                || wide.rows[0].contains('·'),
            "{:?}",
            wide.rows
        );
    }
}

#[test]
fn styled_badge_spans_keep_their_role_colour() {
    let summary = summary(15, "Styled");
    let decoration = PanelDecoration {
        session_id: sid(15),
        badges: vec![AtlasBadge::new("ERR", Some(SerializedTuiStyleRole::Error))],
        status: None,
    };
    let decorations = [("p", &decoration)];
    let mut data = SessionData::empty(sid(15), bcode_atlas_models::DataTier::Catalog);
    data.summary = Cached::Ready(&summary);
    let data = data.with_decorations(&decorations);
    let band_data = BandData::session(data, theme(), still());
    let painted = band(DetailBand::Card, band_data, 30, 3);
    assert!(
        painted.rows.iter().any(|row| row.trim_end() == "[ERR]"),
        "{:?}",
        painted.rows
    );
    // Narrowed until the title is gone, the badge keeps its role's colour.
    for width in [30, 12, 7] {
        let line = label_line(&band_data).fitted(width);
        let badge = line
            .spans
            .iter()
            .find(|span| span.content.contains("[E"))
            .unwrap_or_else(|| panic!("badge at {width}: {line:?}"));
        assert_eq!(badge.style.fg, Some(Color::Red));
    }
}

#[test]
fn the_adapter_request_carries_the_node_visual_and_the_declared_schema() {
    let node = plugin_node();
    let key = node.node_key("worktree");
    let declaration = bcode_atlas_models::plugin::NodeVisualDeclaration {
        schema: "worktree.graph".to_owned(),
        schema_version: 2,
        adapter: Some("graph".to_owned()),
    };
    let plugin = |node| PluginData {
        key: &key,
        node,
        adapter: AdapterVisual::Pending,
    };
    assert!(
        super::plugin::adapter_request(&plugin(&node), &declaration, "graph", 40, theme())
            .is_none()
    );
    let mut node = plugin_node();
    node.visual = Some(json!({ "commits": 3 }));
    let request =
        super::plugin::adapter_request(&plugin(&node), &declaration, "graph", 40, theme())
            .expect("request");
    assert_eq!(request.schema, "worktree.graph");
    assert_eq!(request.schema_version, 2);
    assert_eq!(request.adapter_id, "graph");
    assert_eq!(request.payload, json!({ "commits": 3 }));
    assert_eq!(request.context.width, 40);
}

#[test]
fn visuals_render_once_per_revision_and_fall_back_on_failure() {
    let mut node = plugin_node();
    node.visual = Some(json!({ "commits": 3 }));
    let key = node.node_key("worktree");
    let declaration = bcode_atlas_models::plugin::NodeVisualDeclaration {
        schema: "worktree.graph".to_owned(),
        schema_version: 1,
        adapter: Some("graph".to_owned()),
    };
    let data = PluginData {
        key: &key,
        node: &node,
        adapter: AdapterVisual::Unavailable,
    };
    let mut visuals = crate::visuals::Visuals::new();
    let request = visuals
        .want(&data, &declaration, 40, theme())
        .expect("first render");
    assert!(matches!(visuals.visual(&key), AdapterVisual::Pending));
    assert!(
        visuals.want(&data, &declaration, 40, theme()).is_none(),
        "in flight"
    );
    let rows = vec![SerializedTuiRow::default()];
    assert!(visuals.complete(&key, request.revision, Ok(rows)));
    assert!(matches!(
        visuals.visual(&key),
        AdapterVisual::Ready { rows, revision } if rows.len() == 1 && revision == request.revision
    ));
    assert!(
        visuals.want(&data, &declaration, 40, theme()).is_none(),
        "current"
    );
    // A new payload renders again; the old rows stay drawn meanwhile.
    let mut changed = node.clone();
    changed.visual = Some(json!({ "commits": 4 }));
    let data = PluginData {
        key: &key,
        node: &changed,
        adapter: AdapterVisual::Unavailable,
    };
    let next = visuals
        .want(&data, &declaration, 40, theme())
        .expect("new revision");
    assert!(matches!(visuals.visual(&key), AdapterVisual::Ready { .. }));
    assert!(visuals.complete(&key, next.revision, Err("boom".to_owned())));
    assert!(matches!(visuals.visual(&key), AdapterVisual::Failed));
    assert!(
        visuals.want(&data, &declaration, 40, theme()).is_none(),
        "not retried"
    );
    // Without an adapter id the generic presentation is drawn.
    let generic = bcode_atlas_models::plugin::NodeVisualDeclaration {
        adapter: None,
        ..declaration
    };
    assert!(visuals.want(&data, &generic, 40, theme()).is_none());
}

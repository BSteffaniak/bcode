//! Page block behavior through the assistant message producer: fallback without page
//! rendering, placeholder reservation and slot exposure, accepted snapshots painted at their
//! height with link hit regions inside the block, and reservation from the last snapshot
//! after a resize.

use std::collections::BTreeMap;
use std::sync::Arc;

use bcode_session_view_models::{
    ChatMessageView, TranscriptChanges, TranscriptViewItem, TranscriptViewItemId,
    TranscriptViewItemKind,
};
use bmux_html::HtmlEngine;
use bmux_html_models::{PagePolicy as EnginePolicy, Viewport};
use bmux_tui::buffer::Buffer;
use bmux_tui::component::{Constraints, LayoutCx};
use bmux_tui::frame::Frame;
use bmux_tui::geometry::Rect;
use bmux_tui::paint::PaintCx;

use super::*;
use crate::layout::context::RenderConfig;
use crate::layout::geometry::ItemGeometry;
use crate::layout::producers::markdown::AcceptedMarkdownVisual;
use crate::layout::producers::{ProducerRegistry, UnitProducer as _, UnitView};
use crate::units::structure::{FlatStructure, StructureResolver};
use crate::units::{UnitKey, Units};
use crate::window::WindowMode;

const MESSAGE: &str = "Before the page.\n\n```page id=demo title=Demo\n<h1>Report</h1>\n<p>See <a href=\"https://example.com/\">the docs</a> now.</p>\n```\n\nAfter.\n\n```html\n<p>sample</p>\n```\n";

fn key() -> UnitKey {
    UnitKey::Item(TranscriptViewItemId::new("m"))
}

fn assistant(text: &str) -> TranscriptViewItem {
    TranscriptViewItem {
        id: TranscriptViewItemId::new("m"),
        revision: 1,
        sequence: Some(1),
        timestamp_ms: None,
        output_location: None,
        streaming: false,
        kind: TranscriptViewItemKind::AssistantMessage {
            message: ChatMessageView::markdown(text),
        },
    }
}

struct Rendered {
    rows: Vec<String>,
    geometry: ItemGeometry,
    height: u64,
}

fn render(config: &RenderConfig, width: u16) -> Rendered {
    let items = vec![assistant(MESSAGE)];
    let mut units = Units::new();
    let _ = units.apply(
        &TranscriptChanges::default(),
        &items,
        WindowMode::Live,
        &FlatStructure,
    );
    let entry = units.entry(&key()).expect("item unit");
    let structure = StructureResolver::default()
        .unit_presentation(&key())
        .clone();
    let cx = config.context(&key(), u64::from(width), &structure);
    let produced = ProducerRegistry::standard().produce(
        UnitView {
            unit: entry,
            item: Some(&items[0]),
        },
        &cx,
    );
    let node = produced.content.layout(
        Constraints::for_width(u64::from(width)),
        &mut LayoutCx::new(),
    );
    let height = u16::try_from(node.size.height).expect("height fits");
    let mut buffer = Buffer::empty(Rect::new(0, 0, width, height.max(1)));
    let mut frame = Frame::new(&mut buffer);
    produced.content.paint(&node, &mut PaintCx::new(&mut frame));
    let rows = (0..height)
        .map(|row| {
            frame
                .buffer()
                .row_symbols(row)
                .unwrap_or_default()
                .trim_end()
                .to_owned()
        })
        .collect();
    Rendered {
        rows,
        geometry: produced.content.geometry(&node),
        height: node.size.height,
    }
}

fn pages_config() -> RenderConfig {
    let mut config = RenderConfig::default();
    config.markdown.pages = true;
    config
}

fn page_slot(rendered: &Rendered) -> VisualSlot {
    rendered
        .geometry
        .visual_slots
        .iter()
        .find(|slot| matches!(slot.request, VisualSlotRequest::Page { .. }))
        .cloned()
        .expect("page slot")
}

/// Lay the slot's page out with the simulator backend, as the host worker does.
fn accept(
    config: &mut RenderConfig,
    slot: &VisualSlot,
    revision: u64,
) -> Arc<bmux_html_models::LayoutSnapshot> {
    let VisualSlotRequest::Page { page, width } = &slot.request else {
        panic!("page request expected");
    };
    let document = HtmlEngine::simulator()
        .load(
            page.html.as_deref().unwrap_or_default(),
            None,
            EnginePolicy::default(),
        )
        .expect("simulator loads");
    let snapshot = document.layout(Viewport::new(*width, 24));
    config.markdown.visuals.accept(
        slot.contribution_id.clone(),
        AcceptedMarkdownVisual {
            source_key: slot.request.source_key(),
            revision,
            visual: MarkdownVisual::Page(PageRendering {
                snapshot: Arc::clone(&snapshot),
                rasters: Arc::new(BTreeMap::new()),
            }),
        },
    );
    snapshot
}

#[test]
fn without_page_rendering_pages_show_fallback_text_and_request_nothing() {
    let rendered = render(&RenderConfig::default(), 60);
    let text = rendered.rows.join("\n");
    assert!(text.contains("▤ Demo"), "{text}");
    assert!(text.contains("See the docs now."), "{text}");
    assert!(
        text.contains("<p>sample</p>"),
        "plain html fences stay code: {text}"
    );
    assert!(!text.contains("```page"));
    assert!(
        rendered
            .geometry
            .visual_slots
            .iter()
            .all(|slot| !matches!(slot.request, VisualSlotRequest::Page { .. }))
    );
}

#[test]
fn pending_pages_reserve_placeholder_rows_and_expose_a_slot() {
    let rendered = render(&pages_config(), 60);
    let slot = page_slot(&rendered);
    assert_eq!(slot.rect.height, PLACEHOLDER_ROWS);
    assert!(slot.contribution_id.starts_with("transcript:"));
    let VisualSlotRequest::Page { width, page } = &slot.request else {
        unreachable!()
    };
    assert_eq!(u64::from(*width), slot.rect.width);
    assert_eq!(page.page_id.as_str(), "demo");
    let text = rendered.rows.join("\n");
    assert!(text.contains("laying out page"), "{text}");
    assert!(text.contains("Before the page."));
    assert!(text.contains("After."));
}

#[test]
fn accepted_snapshots_paint_at_their_height_with_link_regions_inside_the_block() {
    let mut config = pages_config();
    let slot = page_slot(&render(&config, 60));
    let snapshot = accept(&mut config, &slot, 1);
    let rendered = render(&config, 60);
    let slot = page_slot(&rendered);
    assert_eq!(slot.rect.height, u64::from(snapshot.rows));
    let text = rendered.rows.join("\n");
    assert!(text.contains("Report"), "{text}");
    assert!(text.contains("the docs"), "{text}");
    assert!(!text.contains("laying out page"));
    let links: Vec<_> = rendered
        .geometry
        .hit_regions
        .iter()
        .filter_map(|region| match &region.action {
            ItemAction::Activate(key) => match parse_action(key)? {
                PageAction::Link { link, .. } => Some((region.rect, link)),
                PageAction::Block { .. } => None,
            },
            _ => None,
        })
        .collect();
    assert!(!links.is_empty(), "link regions registered");
    let mut covered = String::new();
    for (rect, link) in links {
        assert_eq!(link, 0);
        assert!(rect.y >= slot.rect.y && rect.y + rect.height <= slot.rect.y + slot.rect.height);
        assert!(rect.x + rect.width <= 60);
        let row = &rendered.rows[usize::try_from(rect.y).unwrap()];
        covered.extend(
            row.chars()
                .skip(usize::try_from(rect.x).unwrap())
                .take(usize::try_from(rect.width).unwrap()),
        );
    }
    assert_eq!(
        covered.split_whitespace().collect::<Vec<_>>().join(" "),
        "the docs"
    );
}

#[test]
fn a_resize_reserves_the_last_snapshot_height_until_the_new_layout_arrives() {
    let mut config = pages_config();
    let slot = page_slot(&render(&config, 60));
    let snapshot = accept(&mut config, &slot, 1);
    let narrow = render(&config, 30);
    let pending = page_slot(&narrow);
    assert_eq!(pending.rect.height, u64::from(snapshot.rows).max(1));
    assert_ne!(pending.request.source_key(), slot.request.source_key());
    assert!(narrow.rows.join("\n").contains("laying out page"));
    let total = narrow.height;
    accept(&mut config, &pending, 2);
    assert!(render(&config, 30).height >= total - u64::from(snapshot.rows));
}

#[test]
fn zero_and_tiny_widths_do_not_panic() {
    let mut config = pages_config();
    let slot = page_slot(&render(&config, 60));
    accept(&mut config, &slot, 1);
    for width in [0, 1, 2, 5] {
        let rendered = render(&config, width);
        for region in &rendered.geometry.hit_regions {
            assert!(
                region.rect.x + region.rect.width
                    <= u64::from(width).max(region.rect.x + region.rect.width)
            );
        }
    }
}

#[test]
fn waiting_resources_show_an_approval_line_and_fetched_versions_replace_the_fence() {
    let written = bcode_session_view::pages::markdown_segments(
        MESSAGE,
        &bcode_page_models::PagePolicy::default(),
    )
    .into_iter()
    .find_map(|segment| match segment {
        bcode_session_view_models::pages::MessageSegment::Page { page, .. } => Some(page),
        bcode_session_view_models::pages::MessageSegment::Markdown { .. }
        | bcode_session_view_models::pages::MessageSegment::StreamingPage { .. } => None,
    })
    .expect("a fence");
    let key = bcode_session_view_models::pages::page_resources_key("demo", &written.html_digest);
    let state = bcode_session_view_models::pages::PageResourcesView {
        page_id: "demo".to_owned(),
        source_digest: written.html_digest.clone(),
        message_sequence: 1,
        sequence: 2,
        page: None,
        pending: vec![
            "https://cdn.jsdelivr.net/npm/chart.js@4.4.1/dist/chart.umd.min.js".to_owned(),
            "https://cdn.jsdelivr.net/npm/d3@7/dist/d3.min.js".to_owned(),
        ],
        not_fetched: Vec::new(),
    };
    let mut config = RenderConfig::default();
    config.markdown.page_resources = Arc::new(BTreeMap::from([(key.clone(), state.clone())]));
    let rendered = render(&config, 80);
    let line = rendered
        .rows
        .iter()
        .find(|row| row.contains("Wants 2 external resources"))
        .unwrap_or_else(|| panic!("{:#?}", rendered.rows));
    assert!(line.contains("(cdn.jsdelivr.net) · a approve"), "{line}");
    let action = resources_action("demo", &written.html_digest);
    assert!(
        rendered
            .geometry
            .hit_regions
            .iter()
            .any(|region| matches!(&region.action, ItemAction::Activate(key) if *key == action)),
        "the line activates the approval"
    );
    assert_eq!(
        parse_resources_action(&action),
        Some(("demo", written.html_digest.as_str()))
    );
    // Once fetched, the fence shows the stored version and no approval line.
    let mut fetched = (*written).clone();
    fetched.fallback_text = "Fetched report".to_owned();
    fetched.html = None;
    let done = bcode_session_view_models::pages::PageResourcesView {
        pending: Vec::new(),
        page: Some(Box::new(fetched)),
        sequence: 3,
        ..state
    };
    config.markdown.page_resources = Arc::new(BTreeMap::from([(key, done)]));
    let rendered = render(&config, 80);
    assert!(rendered.rows.iter().all(|row| !row.contains("Wants")));
    assert!(
        rendered
            .rows
            .iter()
            .any(|row| row.contains("Fetched report")),
        "{:#?}",
        rendered.rows
    );
}

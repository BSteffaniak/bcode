//! HTML guide sections in the guide panel: laid out with the `bmux_html` simulator off the draw
//! path, citations painted as links whose hit regions and clicks drive the diff like citation
//! rows, part entries (`<bc-section>`) in the outline that scroll the page to their part, and
//! every width fitting.

use super::guide::{citation, cited, cursor_line, guide_hits, section, setup_with};
use super::interaction::{Setup, fixture};
use super::stable;
use crate::guide::html_body::GuideHtml;
use crate::guide::panel::{self, GuidePanelView, HtmlLane, LayoutRunner, PanelClick, Placement};
use crate::guide::{ActiveGuide, PanelModel};
use crate::testing::harness::{Screen, paint};
use crate::theme::{IconStyle, ReviewTheme};
use bcode_code_review::guide::config::Markers;
use bcode_code_review_models::{
    BodyFormat, Citation, CitationRelation, CreateReviewGuideRequest, GuideOrigin, GuideScope,
    GuideStatus, GuideVersion, REVIEW_GUIDE_SCHEMA_VERSION, ReviewGuide, ReviewLineInterval,
    ReviewLineSide, RevisionRef, Section, SectionKind, SectionPart, Verification,
};
use bmux_tui::component::{Component, Constraints, LayoutCx};
use bmux_tui::geometry::Size;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};

/// Filler paragraphs that push the second part below a short panel.
const FILLER: &str = "<p>one</p><p>two</p><p>three</p><p>four</p><p>five</p><p>six</p>\
                      <p>seven</p><p>eight</p><p>nine</p><p>ten</p><p>eleven</p><p>twelve</p>";

/// A guide written as one HTML page section (`s1`) with two parts: `flow` citing `c1` and
/// `context` citing `c2`.
fn page_section() -> Section {
    let mut page = section(
        "s1",
        SectionKind::Topic {
            key: "page".to_owned(),
        },
        "Guide",
        &["c1", "c2"],
    );
    page.body_format = BodyFormat::Html;
    page.body = format!(
        "<bc-section id=\"flow\" title=\"Flow\"><h2>Flow</h2><p>The bucket \
         <bc-cite ref=\"c1\">refills</bc-cite> on success.</p>{FILLER}</bc-section>\
         <bc-section id=\"context\" title=\"Context\"><h2>Context heading</h2><p>See \
         <bc-cite ref=\"c2\">the gap</bc-cite> and <bc-file path=\"src/lib.rs\" line=\"2\">lib\
         </bc-file>.</p></bc-section>"
    );
    page.parts = vec![
        SectionPart {
            id: "flow".to_owned(),
            title: "Flow".to_owned(),
            citations: vec!["c1".to_owned()],
        },
        SectionPart {
            id: "context".to_owned(),
            title: "Context".to_owned(),
            citations: vec!["c2".to_owned()],
        },
    ];
    page
}

fn version(outline: Vec<Section>, citations: Vec<Citation>) -> GuideVersion {
    GuideVersion {
        guide_id: "guide-1".to_owned(),
        version: 1,
        schema_version: REVIEW_GUIDE_SCHEMA_VERSION,
        heads: BTreeMap::new(),
        based_on: None,
        origin: GuideOrigin::default(),
        status: GuideStatus::Complete,
        generation: None,
        outline,
        citations: citations
            .into_iter()
            .map(|citation| (citation.id.clone(), citation))
            .collect(),
        retired_sections: Vec::new(),
        created_at_ms: 1,
        updated_at_ms: 1,
    }
}

fn guide() -> ReviewGuide {
    ReviewGuide {
        guide_id: "guide-1".to_owned(),
        review_key: String::new(),
        scope: GuideScope::Review,
        parent_guide_id: None,
        title: "Page walkthrough".to_owned(),
        current_version: 1,
        created_at_ms: 1,
        updated_at_ms: 1,
        archived_at_ms: None,
    }
}

/// A cited range that needs no review.
fn loose_citation(id: &str, line: u32, verified: bool) -> Citation {
    Citation {
        id: id.to_owned(),
        source_id: Some("pr".to_owned()),
        path: "src/lib.rs".to_owned(),
        side: ReviewLineSide::New,
        lines: ReviewLineInterval {
            start: line,
            end: line,
        },
        revision: RevisionRef::commit("0".repeat(40)),
        blob_oid: None,
        quote_hash: String::new(),
        excerpt: String::new(),
        relation: CitationRelation::Changed,
        verification: if verified {
            Verification::Verified {
                at_ms: 1,
                adjusted_from: None,
            }
        } else {
            Verification::Unverified
        },
    }
}

fn active() -> ActiveGuide {
    ActiveGuide::new(
        guide(),
        version(
            vec![page_section()],
            vec![
                loose_citation("c1", 3, true),
                loose_citation("c2", 9, false),
            ],
        ),
        Vec::new(),
        None,
    )
}

/// The panel alone at `width` x `height`, laying HTML out at once with the simulator; also
/// what clicking it would ask for is not exercised here (see the scenario below).
fn panel_screen(
    model: &PanelModel,
    html: &GuideHtml,
    anchored: &RefCell<Option<String>>,
    scroll: &Cell<u16>,
    width: u16,
    height: u16,
) -> Screen {
    let theme = ReviewTheme::derive(None, IconStyle::Unicode);
    let clicks: RefCell<Vec<PanelClick>> = RefCell::new(Vec::new());
    let split = RefCell::new(panel::split_state());
    let view = GuidePanelView::new("guide", model, &theme, false, scroll, &clicks, &split).html(
        HtmlLane {
            cache: html,
            runner: LayoutRunner::Now,
            dark: true,
            anchored,
        },
    );
    paint(width, height, |area, cx| {
        let node = view.layout(
            Constraints::tight(Size::new(area.width, area.height)),
            &mut LayoutCx::new(),
        );
        view.paint(&node, cx);
    })
}

fn model_of(active: &ActiveGuide) -> PanelModel {
    let theme = ReviewTheme::derive(None, IconStyle::Unicode);
    panel::build_model(
        active,
        &BTreeSet::new(),
        &theme,
        (Placement::Under, &std::collections::BTreeMap::new()),
        1,
    )
}

#[test]
fn parts_of_an_html_page_are_outline_entries_with_their_own_citations() {
    let active = active();
    let entries: Vec<(&str, &str, u16, Vec<&str>)> = active
        .entries
        .iter()
        .map(|entry| {
            (
                entry.id.as_str(),
                entry.number.as_str(),
                entry.depth,
                entry.citations.iter().map(String::as_str).collect(),
            )
        })
        .collect();
    assert_eq!(
        entries,
        [
            ("s1", "1", 0, vec!["c1", "c2"]),
            ("s1#flow", "1.1", 1, vec!["c1"]),
            ("s1#context", "1.2", 1, vec!["c2"]),
        ]
    );
    assert!(active.entries[0].has_children, "the page folds its parts");
    assert_eq!(
        active
            .section("s1#context")
            .map(|section| section.id.as_str()),
        Some("s1"),
        "a part's entry shows its page"
    );
}

#[test]
fn an_html_body_paints_its_citations_as_badged_links_with_hit_regions() {
    let active = active();
    let model = model_of(&active);
    let html = GuideHtml::with(Some(bmux_html::HtmlEngine::simulator()));
    let anchored = RefCell::new(None);
    let scroll = Cell::new(0);
    let screen = panel_screen(&model, &html, &anchored, &scroll, 60, 40);
    let text = screen.text();
    assert!(text.contains("The bucket refills [1]"), "{text}");
    assert!(text.contains("the gap [2]"), "{text}");
    assert!(
        !text.contains("bc-cite") && !text.contains("laying out"),
        "the body is laid out, not shown as markup: {text}"
    );
    let at = screen.find("refills").expect("the citation's text");
    let hits = guide_hits(&screen);
    let (_, cite) = hits
        .iter()
        .find(|(id, _)| id.ends_with(".cite.c1"))
        .expect("the citation link registers a hit region");
    assert!(
        cite.y == at.y && cite.x <= at.x && at.x < cite.right(),
        "the hit region covers the painted link: {cite:?} vs {at:?}"
    );
}

#[test]
fn an_html_body_waits_for_its_layout_without_blocking_the_draw() {
    use crate::guide::html_body::Shown;
    let active = active();
    let model = model_of(&active);
    let body = model
        .detail
        .iter()
        .find_map(|detail| detail.html.clone())
        .expect("an html body");
    let html = GuideHtml::with(Some(bmux_html::HtmlEngine::simulator()));
    let queued: std::sync::Mutex<Vec<Box<dyn FnOnce() + Send>>> = std::sync::Mutex::default();
    let queue = |task| queued.lock().expect("queue").push(task);
    assert!(matches!(
        html.shown(&body, 60, true, &queue),
        Shown::Pending { rows: 1 }
    ));
    assert!(
        matches!(html.shown(&body, 60, true, &queue), Shown::Pending { .. }),
        "still laying out"
    );
    let tasks: Vec<_> = std::mem::take(&mut *queued.lock().expect("queue"));
    assert_eq!(tasks.len(), 1, "one layout per body, width and scheme");
    let generation = html.generation();
    for task in tasks {
        task();
    }
    assert!(
        html.generation() > generation,
        "a landed layout redraws the panel"
    );
    let Shown::Ready(snapshot) = html.shown(&body, 60, true, &queue) else {
        panic!("laid out");
    };
    assert!(
        matches!(html.shown(&body, 30, true, &queue), Shown::Pending { rows } if rows == snapshot.snapshot.rows),
        "another width keeps the last height while it lays out"
    );
    let unavailable = GuideHtml::with(None);
    assert!(matches!(
        unavailable.shown(&body, 60, true, &queue),
        Shown::Unavailable
    ));
}

#[test]
fn a_part_entry_scrolls_the_page_to_its_part() {
    let mut active = active();
    let context = active
        .entries
        .iter()
        .position(|entry| entry.id == "s1#context")
        .expect("part entry");
    assert!(active.select(context));
    let model = model_of(&active);
    let html = GuideHtml::with(Some(bmux_html::HtmlEngine::simulator()));
    let anchored = RefCell::new(None);
    let scroll = Cell::new(0);
    let screen = panel_screen(&model, &html, &anchored, &scroll, 60, 8);
    assert!(scroll.get() > 0, "the page scrolled to the part");
    assert!(
        (1..4).any(|y| screen.row_text(y).contains("Context heading")),
        "the part starts the body: {}",
        screen.text()
    );
    assert!(!screen.text().contains("The bucket"), "{}", screen.text());
    // Scrolling away is kept: the part is scrolled to once.
    scroll.set(0);
    let screen = panel_screen(&model, &html, &anchored, &scroll, 60, 8);
    assert!(screen.text().contains("The bucket"), "{}", screen.text());
}

#[test]
fn an_html_body_fits_every_width() {
    let active = active();
    let model = model_of(&active);
    let html = GuideHtml::with(Some(bmux_html::HtmlEngine::simulator()));
    let anchored = RefCell::new(None);
    for width in [0_u16, 1, 2, 5, 11, 23, 24, 40] {
        for height in [0_u16, 1, 3, 12] {
            let scroll = Cell::new(0);
            let screen = panel_screen(&model, &html, &anchored, &scroll, width, height);
            for y in 0..height {
                let row = screen.row_text(y);
                assert!(
                    bmux_tui::text_width::display_width(row.trim_end()) <= usize::from(width),
                    "{width}x{height} row {y}: {row:?}"
                );
            }
            for (id, rect) in guide_hits(&screen) {
                assert!(
                    rect.right() <= width && rect.bottom() <= height && rect.width > 0,
                    "{id} {rect:?} outside {width}x{height}"
                );
            }
        }
    }
    let text_only = GuideHtml::with(None);
    let scroll = Cell::new(0);
    let screen = panel_screen(&model, &text_only, &anchored, &scroll, 40, 20);
    assert!(
        screen.text().contains("The bucket refills [1]"),
        "without an engine the body shows its text: {}",
        screen.text()
    );
}

/// Seed a guide whose one section is the HTML page of [`page_section`], citing the review's
/// changed line (`c1`) and a line in a gap (`c2`).
fn seed_page(setup: &mut Setup) {
    let cited = cited(&setup.scenario);
    let head = setup
        .scenario
        .surface()
        .document()
        .and_then(|doc| doc.groups().next().map(|group| group.source.head.clone()))
        .expect("a source");
    let (changed_file, changed_line) = &cited.changed;
    let (gap_file, gap_line) = &cited.gap;
    let citations = vec![
        citation(
            "c1",
            changed_file,
            (*changed_line, *changed_line),
            CitationRelation::Changed,
            true,
            &head,
        ),
        citation(
            "c2",
            gap_file,
            (*gap_line, *gap_line),
            CitationRelation::Unchanged,
            false,
            &head,
        ),
    ];
    let scope = crate::notes::NoteScope::for_workspace(&setup.workspace);
    let _ = setup.backend.call_now(CreateReviewGuideRequest {
        repo_path: scope.repo_path,
        target: scope.target,
        scope: scope.scope,
        guide: guide(),
        version: version(vec![page_section()], citations),
    });
    setup.scenario.surface_mut().reload_guide();
    stable(&mut setup.scenario);
}

#[test]
fn clicking_a_citation_in_an_html_page_goes_to_its_lines() {
    let fixture = fixture();
    let mut setup = setup_with(&fixture, 170, 40, Markers::Current);
    seed_page(&mut setup);
    let cited = cited(&setup.scenario);
    setup.scenario.key("alt+g");
    let screen = stable(&mut setup.scenario);
    let text = screen.text();
    assert!(text.contains("Flow") && text.contains("Context"), "{text}");
    let at = screen
        .find("refills [1]")
        .unwrap_or_else(|| panic!("the page is laid out in the panel:\n{text}"));
    assert_ne!(cursor_line(&setup.scenario), Some(cited.changed.clone()));
    setup.scenario.click(at.x, at.y);
    stable(&mut setup.scenario);
    assert_eq!(
        cursor_line(&setup.scenario),
        Some(cited.changed),
        "the citation link drives the diff like a citation row"
    );
    let guide = setup.scenario.surface().guide().expect("guide");
    assert_eq!(
        guide
            .current()
            .and_then(|entry| entry.citations.get(guide.cite?)),
        Some(&"c1".to_owned()),
        "the citation shown is the one clicked"
    );
}

/// A press on a live HTML body goes to it, and the release that follows goes to the same body
/// wherever the pointer is, so the body's document clicks what was pressed.
#[test]
fn presses_and_releases_on_a_live_html_body_reach_its_document() {
    use bmux_html_models::{InputEvent, PointerAction};
    use bmux_tui::component::EventCx;
    use bmux_tui::event::{Event, MouseButton, MouseEvent, MouseEventKind};
    use bmux_tui::geometry::Point;
    let mut live = section(
        "s1",
        SectionKind::Topic {
            key: "page".to_owned(),
        },
        "Live",
        &[],
    );
    live.body_format = BodyFormat::Html;
    live.body = "<p id=out>idle</p><button onclick=\"document.getElementById('out').textContent = 'pressed';\">Press</button>".to_owned();
    let active = ActiveGuide::new(guide(), version(vec![live], Vec::new()), Vec::new(), None);
    let model = model_of(&active);
    let html = GuideHtml::with(Some(bmux_html::HtmlEngine::simulator()));
    let anchored = RefCell::new(None);
    let scroll = Cell::new(0);
    let screen = panel_screen(&model, &html, &anchored, &scroll, 60, 30);
    let button = screen.find("Press").expect("the button is painted");
    let theme = ReviewTheme::derive(None, IconStyle::Unicode);
    let clicks: RefCell<Vec<PanelClick>> = RefCell::new(Vec::new());
    let split = RefCell::new(panel::split_state());
    let view = GuidePanelView::new("guide", &model, &theme, false, &scroll, &clicks, &split).html(
        HtmlLane {
            cache: &html,
            runner: LayoutRunner::Now,
            dark: true,
            anchored: &anchored,
        },
    );
    let node = view.layout(Constraints::tight(Size::new(60, 30)), &mut LayoutCx::new());
    for (kind, at) in [
        (MouseEventKind::Down(MouseButton::Left), button),
        // Released below the panel: still the body's.
        (
            MouseEventKind::Up(MouseButton::Left),
            Point::new(button.x, 40),
        ),
    ] {
        let mut cx = EventCx::new(&node);
        let _ = view.event(&Event::Mouse(MouseEvent::new(kind, at)), &node, &mut cx);
    }
    let actions: Vec<PointerAction> = clicks
        .borrow()
        .iter()
        .filter_map(|click| match click {
            PanelClick::Page {
                event: InputEvent::Pointer { action, .. },
                ..
            } => Some(*action),
            _ => None,
        })
        .collect();
    assert_eq!(actions, [PointerAction::Down, PointerAction::Up]);
    assert!(html.pressed().is_none(), "the release ended the press");
}

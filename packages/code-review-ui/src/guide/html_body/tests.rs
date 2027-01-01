//! What links of laid-out guide bodies do, where parts start, and how live bodies take input.

use super::*;

#[test]
fn links_name_citations_files_or_web_addresses() {
    assert_eq!(
        link_target("bcode://cite?id=c3"),
        Some(BodyLink::Citation("c3".to_owned()))
    );
    assert_eq!(
        link_target("bcode://open?file=src/a%20b.rs&line=4"),
        Some(BodyLink::File("src/a b.rs".to_owned(), Some(4)))
    );
    assert_eq!(
        link_target(" https://example.com/x "),
        Some(BodyLink::Web("https://example.com/x".to_owned()))
    );
    for inert in [
        "#part",
        "javascript:alert(1)",
        "bcode://other",
        "file:///etc/passwd",
    ] {
        assert_eq!(link_target(inert), None, "{inert}");
    }
}

#[test]
fn parts_start_at_their_anchor_and_links_are_found_by_cell() {
    let engine = bmux_html::HtmlEngine::simulator();
    let html = GuideHtml::with(Some(engine));
    let body = HtmlBody::new(
        "s1",
        "<p>intro</p><bc-section id=\"later\" title=\"Later\"><p>See \
         <bc-cite ref=\"c1\">this</bc-cite></p></bc-section>",
        &|id: &str| {
            (id == "c1").then(|| bcode_code_review::guide::html::CiteBadge {
                text: "[1]".to_owned(),
                class: "verified",
            })
        },
        Some("later".to_owned()),
        &bcode_page::style::PagePalette::dark(),
    );
    assert!(body.text.contains("See this [1]"), "{}", body.text);
    let Shown::Ready(rendering) = html.shown(&body, 40, false, &|task| task()) else {
        panic!("laid out at once");
    };
    let snapshot = &rendering.snapshot;
    let row = anchor_row(snapshot, "later").expect("the part is anchored");
    assert!(row > 0, "the part starts below the intro");
    assert_eq!(anchor_row(snapshot, "missing"), None);
    let link = snapshot.links.first().expect("the citation is a link");
    let cell = link.rects[0];
    assert_eq!(
        link_at(snapshot, CellPoint::new(cell.col, cell.row)),
        Some(BodyLink::Citation("c1".to_owned()))
    );
    assert_eq!(link_at(snapshot, CellPoint::new(0, 0)), None);
}

fn body(html: &str) -> HtmlBody {
    HtmlBody::new(
        "s1",
        html,
        &|_: &str| None,
        None,
        &bcode_page::style::PagePalette::dark(),
    )
}

fn laid_out(html: &GuideHtml, body: &HtmlBody) -> (RenderKey, PageRendering) {
    let Shown::Ready(rendering) = html.shown(body, 40, true, &|task| task()) else {
        panic!("laid out at once");
    };
    (
        RenderKey {
            body: body.key.clone(),
            width: 40,
            dark: true,
        },
        rendering,
    )
}

fn text_of(rendering: &PageRendering) -> String {
    rendering
        .snapshot
        .runs
        .iter()
        .map(|run| run.text.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn a_scripted_body_takes_clicks_and_shows_what_its_script_did() {
    let html = GuideHtml::with(Some(bmux_html::HtmlEngine::simulator()));
    let body = body(
        "<p>Count <b id=\"n\">0</b></p><button id=\"go\" \
         onclick=\"var n=document.getElementById('n');n.textContent=String(Number(n.textContent)+1);\">\
         Add</button>",
    );
    let (key, rendering) = laid_out(&html, &body);
    assert!(html.is_live(&key), "a body with a script takes input");
    let button = rendering
        .snapshot
        .runs
        .iter()
        .find(|run| run.text.contains("Add"))
        .expect("the button is painted")
        .origin;
    let generation = html.generation();
    html.input(key, InputEvent::Click { point: button }, &|task| task());
    assert!(html.generation() > generation, "the job landed");
    let (_, after) = laid_out(&html, &body);
    assert!(text_of(&after).contains('1'), "{}", text_of(&after));
}

#[test]
fn links_the_user_activates_in_a_live_body_become_guide_activations() {
    let html = GuideHtml::with(Some(bmux_html::HtmlEngine::simulator()));
    let body = body(
        "<p><a id=\"c\" href=\"bcode://cite?id=c1\">the cap</a></p><script>var ready = 1;</script>",
    );
    let (key, rendering) = laid_out(&html, &body);
    assert!(html.is_live(&key));
    let link = rendering.snapshot.links.first().expect("a link").rects[0];
    html.focus(Some(key.clone()));
    html.input(
        key,
        InputEvent::Click {
            point: CellPoint::new(link.col, link.row),
        },
        &|task| task(),
    );
    assert_eq!(
        html.take_activations(),
        [GuideActivation::Link(BodyLink::Citation("c1".to_owned()))]
    );
    assert!(html.take_activations().is_empty(), "taken once");
}

#[test]
fn a_body_without_scripts_or_controls_follows_links_without_taking_input() {
    let html = GuideHtml::with(Some(bmux_html::HtmlEngine::simulator()));
    let body = body("<p><a href=\"bcode://cite?id=c1\">the cap</a></p>");
    let (key, _) = laid_out(&html, &body);
    assert!(!html.is_live(&key));
}

#[test]
fn stack_map_layers_link_to_their_guides() {
    use bcode_page::components::GuideTarget;
    assert_eq!(
        link_target("bcode://guide?id=g7"),
        Some(BodyLink::Guide(GuideTarget::Guide("g7".to_owned())))
    );
    assert_eq!(
        link_target("bcode://guide?pr=102"),
        Some(BodyLink::Guide(GuideTarget::PullRequest(102)))
    );
}

fn sample_stack_map_section() -> (
    bcode_code_review_models::Section,
    std::collections::BTreeMap<String, bcode_code_review_models::Citation>,
) {
    use bcode_code_review_models::{
        BodyFormat, Citation, CitationRelation, ReviewLineInterval, ReviewLineSide, RevisionRef,
        Section, SectionKind, SectionState, Verification,
    };

    let raw_body = "<p>Did the source list zero reports, or did the site fail to load?</p>\
        <bc-stack-map>\
            <bc-layer pr=\"101\" title=\"Check the load result\">Distinguishes an empty list from a failed page load \
                <bc-cite ref=\"c1\">check_load</bc-cite></bc-layer>\
            <bc-layer pr=\"102\" title=\"Keep the last saved copy\">Keeps the earlier saved copy when loading fails</bc-layer>\
        </bc-stack-map>\
        <button id=\"fail\" onclick=\"document.getElementById('outcome').textContent='Result: kept the last saved copy because the site failed to load';\">Simulate site timeout</button>\
        <p id=\"outcome\">Result: saved zero reports from a healthy page</p>";

    let citations = std::collections::BTreeMap::from([(
        "c1".to_owned(),
        Citation {
            id: "c1".to_owned(),
            source_id: Some("layer-1".to_owned()),
            path: "src/fetch.rs".to_owned(),
            side: ReviewLineSide::New,
            lines: ReviewLineInterval { start: 10, end: 14 },
            revision: RevisionRef::commit("abc1234"),
            blob_oid: None,
            quote_hash: String::new(),
            excerpt: "fn check_load()".to_owned(),
            relation: CitationRelation::Changed,
            verification: Verification::Verified {
                at_ms: 1,
                adjusted_from: None,
            },
        },
    )]);
    let section = Section {
        id: "s4".to_owned(),
        kind: SectionKind::Topic {
            key: "layer_map".to_owned(),
        },
        title: "Layer map".to_owned(),
        body: raw_body.to_owned(),
        findings: Vec::new(),
        citations: vec!["c1".to_owned()],
        children: Vec::new(),
        state: SectionState::Written,
        refreshed_from: None,
        body_format: BodyFormat::Html,
        parts: Vec::new(),
        checks: Vec::new(),
    };
    (section, citations)
}

#[test]
fn interactive_stack_map_passes_lint_updates_from_keyboard_and_activates_diff_links() {
    use bcode_code_review::guide::lint::lint_section;
    use bmux_html_models::Modifiers;

    let (section, citations) = sample_stack_map_section();
    assert_eq!(
        lint_section(&section, &citations),
        Vec::new(),
        "interactive controls alongside <bc-stack-map> pass pipeline visual lint"
    );

    let html = GuideHtml::with(Some(bmux_html::HtmlEngine::simulator()));
    let body = HtmlBody::new(
        "s4",
        &section.body,
        &|id: &str| {
            (id == "c1").then(|| bcode_code_review::guide::html::CiteBadge {
                text: "[1]".to_owned(),
                class: "verified",
            })
        },
        None,
        &bcode_page::style::PagePalette::dark(),
    );
    let normalized = |rendering: &PageRendering| {
        text_of(rendering)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };

    let (key, rendering) = laid_out(&html, &body);
    assert!(html.is_live(&key));
    let before = normalized(&rendering);
    assert!(
        before.contains("saved zero reports from a healthy page"),
        "{before}"
    );

    // Operate the real <button> from the keyboard (Tab through focusable elements, then Enter).
    html.focus(Some(key.clone()));
    let mut updated = false;
    for _ in 0..8 {
        html.step_focus(false, &|task| task());
        html.input(
            key.clone(),
            InputEvent::Key {
                key: "Enter".to_owned(),
                modifiers: Modifiers::default(),
            },
            &|task| task(),
        );
        let (_, current) = laid_out(&html, &body);
        if normalized(&current).contains("kept the last saved copy because the site failed to load")
        {
            updated = true;
            break;
        }
    }
    assert!(
        updated,
        "keyboard Tab + Enter on the <button> visibly updates the plain-language result"
    );

    // Drain any link activations from stepping, then verify the diff citation link still activates.
    let _ = html.take_activations();
    let (_, after) = laid_out(&html, &body);
    let cite_rect = after
        .snapshot
        .links
        .iter()
        .find(|link| link_target(&link.href) == Some(BodyLink::Citation("c1".to_owned())))
        .expect("citation link stays present alongside interactive controls")
        .rects[0];
    html.input(
        key,
        InputEvent::Click {
            point: CellPoint::new(cite_rect.col, cite_rect.row),
        },
        &|task| task(),
    );
    assert_eq!(
        html.take_activations(),
        [GuideActivation::Link(BodyLink::Citation("c1".to_owned()))]
    );
}

/// The built-in engine lays `html` out `width` cells wide (with graphics) in `palette`.
#[cfg(feature = "html-pages")]
fn styled(html: &str, width: u16, palette: &bcode_page::style::PagePalette) -> PageRendering {
    let guide = GuideHtml::with(Some(bmux_html::HtmlEngine::native()));
    let body = HtmlBody::new("s1", html, &|_: &str| None, None, palette);
    match guide.shown(&body, width, palette.dark, &|task| task()) {
        Shown::Ready(rendering) => rendering,
        other => panic!("not laid out: {other:?}"),
    }
}

#[cfg(feature = "html-pages")]
fn run_color(rendering: &PageRendering, text: &str) -> Option<[u8; 3]> {
    rendering
        .snapshot
        .runs
        .iter()
        .find(|run| run.text.contains(text))
        .unwrap_or_else(|| panic!("no run {text:?}: {}", text_of(rendering)))
        .style
        .color
        .map(|color| [color.r, color.g, color.b])
}

#[cfg(feature = "html-pages")]
#[test]
fn the_base_stylesheet_draws_tables_links_and_code_and_the_author_wins() {
    let palette = bcode_page::style::PagePalette::dark();
    let rendering = styled(
        "<style>a.mine { color: #00ff00 }</style>\
         <table><thead><tr><th>Report</th><th>After</th></tr></thead>\
         <tbody><tr><td>first<br>row</td><td>x</td></tr><tr><td>second</td><td>y</td></tr></tbody></table>\
         <p><a href=\"https://example.com\">theme link</a> and <code>code()</code></p>\
         <p><a class=\"mine\" href=\"https://example.com\">author link</a></p>\
         <p style=\"color: #ff0000\">inline style</p>",
        80,
        &palette,
    );
    let snapshot = &rendering.snapshot;
    let surface = palette.surface;
    let rgb = |color: &bmux_html_models::Rgba| [color.r, color.g, color.b];
    assert!(
        snapshot
            .boxes
            .iter()
            .any(|found| found.style.background.as_ref().map(rgb) == Some(surface)),
        "the header row is a band in the palette's surface"
    );
    let header = snapshot
        .runs
        .iter()
        .find(|run| run.text.contains("Report"))
        .expect("header");
    assert!(header.style.bold, "header cells are bold");
    let first = snapshot
        .runs
        .iter()
        .find(|run| run.text.contains("first"))
        .unwrap();
    let x = snapshot.runs.iter().find(|run| run.text == "x").unwrap();
    assert_eq!(
        first.origin.row, x.origin.row,
        "cells align to the top of their row"
    );
    assert_eq!(run_color(&rendering, "theme link"), Some(palette.accent));
    assert_eq!(run_color(&rendering, "code()"), Some(palette.accent_alt));
    assert_eq!(
        run_color(&rendering, "author link"),
        Some([0, 255, 0]),
        "an author rule wins over the base sheet"
    );
    assert_eq!(
        run_color(&rendering, "inline style"),
        Some([255, 0, 0]),
        "an inline style wins"
    );
    let plain = snapshot
        .runs
        .iter()
        .find(|run| run.text.contains("second"))
        .unwrap();
    assert_eq!(
        plain.style.color, None,
        "unstyled text keeps the terminal's foreground"
    );
}

#[cfg(feature = "html-pages")]
#[test]
fn components_lay_out_side_by_side_when_wide_and_stacked_when_narrow() {
    let palette = bcode_page::style::PagePalette::light();
    let html = bcode_code_review::guide::html::render(
        "<bc-before-after title=\"Texas\"><bc-before>one class</bc-before><bc-after>two classes</bc-after></bc-before-after>\
         <bc-flow><bc-node title=\"Filing\">rows</bc-node><bc-node title=\"Parser\" edge=\"parses\">typed</bc-node><bc-node title=\"Gold\">kept</bc-node></bc-flow>\
         <bc-callout kind=\"risk\" title=\"Loss\">data</bc-callout>\
         <bc-stack-map><bc-layer pr=\"1\" title=\"Bottom\">base</bc-layer><bc-layer pr=\"2\" title=\"Top\">more</bc-layer></bc-stack-map>\
         <bc-impact><bc-area path=\"src/a.rs\" change=\"modified\">note</bc-area><bc-area path=\"src/b.rs\" change=\"added\">new</bc-area></bc-impact>\
         <bc-timeline><bc-event when=\"#1\" title=\"Start\">go</bc-event></bc-timeline>",
        &|_: &str| None,
        bcode_code_review::guide::html::CiteLinks::Bcode,
    );
    let row_of = |rendering: &PageRendering, text: &str| {
        rendering
            .snapshot
            .runs
            .iter()
            .find(|run| run.text.contains(text))
            .unwrap_or_else(|| panic!("no {text:?}: {}", text_of(rendering)))
            .origin
    };
    for width in [100_u16, 30, 12, 1] {
        let rendering = styled(&html, width, &palette);
        for run in &rendering.snapshot.runs {
            let right = run.origin.col
                + run
                    .clusters
                    .iter()
                    .map(|cluster| cluster.offset + u32::from(cluster.width))
                    .max()
                    .unwrap_or(0);
            assert!(
                right <= u32::from(width).max(rendering.snapshot.cols),
                "{:?} overflows {width} columns",
                run.text
            );
        }
        let before = row_of(&rendering, "Before");
        let after = row_of(&rendering, "After");
        let top = row_of(&rendering, "Top");
        let bottom = row_of(&rendering, "Bottom");
        assert!(
            top.row < bottom.row,
            "the top layer is drawn first ({width})"
        );
        if width >= 100 {
            assert_eq!(before.row, after.row, "cards side by side when wide");
            assert_eq!(
                row_of(&rendering, "Filing").row,
                row_of(&rendering, "Gold").row,
                "a flow fits on one row when wide"
            );
            assert!(text_of(&rendering).contains("parses"));
        } else if width >= 12 {
            assert!(after.row > before.row, "cards stack when narrow ({width})");
        }
    }
}

#[cfg(feature = "html-pages")]
#[test]
fn a_mermaid_block_is_drawn_natively_as_an_image() {
    set_graphics(true);
    let palette = bcode_page::style::PagePalette::dark();
    let rendering = styled(
        &bcode_page::diagrams::block_html("flowchart LR\n  A[Filing] --> B[Parser]"),
        80,
        &palette,
    );
    let island = rendering
        .snapshot
        .islands
        .iter()
        .find(|island| island.kind == bmux_html_models::IslandKind::Svg)
        .expect("the diagram is an SVG island");
    let raster = rendering.rasters.get(&island.id).expect("rasterized");
    let accent = raster
        .rgba
        .chunks(4)
        .filter(|pixel| {
            pixel[3] > 200
                && pixel[..3]
                    .iter()
                    .zip(palette.accent)
                    .all(|(have, want)| have.abs_diff(want) < 40)
        })
        .count();
    assert!(accent > 50, "drawn in the theme's accent: {accent} pixels");
}

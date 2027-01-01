//! Diagram blocks are drawn natively by `bmux_mermaid`, offline, with no script or JS
//! engine, and cached by content.

use std::collections::BTreeMap;
use std::time::Instant;

use bcode_page_models::{PageId, PagePolicy};

use super::*;
use crate::{PageCancellation, PageEngineConfig, PageLayoutWorker};

fn page(id: &str, html: &str) -> PageRef {
    bcode_page::page_ref(
        PageId::new(id).unwrap(),
        None,
        None,
        PagePolicy::default(),
        html,
        &BTreeMap::new(),
    )
}

/// A page with a flowchart and a broken diagram is laid out: with graphics the flowchart
/// becomes an SVG figure, without it a box-drawing text grid; the broken one keeps its source
/// with the reason, and both are reused from the cache.
fn scenario(engine: bmux_html::HtmlEngine, raster: bool) {
    let worker = PageLayoutWorker::with_engine(engine);
    assert!(!worker.has_library_reader(), "nothing is fetched or read");
    let palette = bcode_page::style::PagePalette::dark();
    let html = bcode_page::style::apply(
        "<h2>Flow</h2><pre class=\"mermaid\">flowchart LR\n  A[Filing] --&gt; B[Parser]\n  B --&gt; C[Gold]</pre>\
         <pre class=\"mermaid\">this is not a diagram ((</pre>",
        &palette,
    );
    let page = page("flow", &html);
    let started = Instant::now();
    let expanded = worker.prepared(&page, true, true);
    let first = started.elapsed();
    let expanded_html = expanded.html.as_deref().unwrap();
    assert!(
        expanded_html.contains("<figure class=\"bc-diagram\" role=\"img\"><svg"),
        "{}",
        bcode_page::bounded(expanded_html, 4000)
    );
    assert!(expanded_html.contains("Filing") && expanded_html.contains("Parser"));
    assert!(
        expanded_html.contains("bc-diagram-failed")
            && expanded_html.contains("this is not a diagram"),
        "a diagram that cannot be drawn keeps its source"
    );
    assert!(
        expanded_html.contains(&bcode_page::style::hex(palette.accent)),
        "drawn in the palette's colors"
    );
    assert_ne!(expanded.render_key(), page.render_key());
    let again = Instant::now();
    let cached = worker.prepared(&page, true, true);
    assert!(Arc::ptr_eq(&cached, &expanded) || cached.html == expanded.html);
    assert!(again.elapsed() <= first, "the second expansion is cached");
    let text = worker.prepared(&page, true, false);
    let text_html = text.html.as_deref().unwrap();
    assert!(
        text_html.contains("bc-diagram-cells")
            && text_html.contains('┌')
            && text_html.contains("Filing")
            && !text_html.contains("<svg"),
        "without graphics the diagram is drawn as text: {}",
        bcode_page::bounded(text_html, 4000)
    );
    if raster {
        let rendering = worker
            .layout(&page, 80, true, true, &PageCancellation::default())
            .expect("layout");
        let island = rendering
            .snapshot
            .islands
            .iter()
            .find(|island| island.kind == bmux_html::models::IslandKind::Svg)
            .expect("the diagram is an SVG island");
        let raster = rendering.rasters.get(&island.id).expect("rasterized");
        let accent = palette.accent;
        let near = |pixel: &[u8], color: [u8; 3]| {
            pixel[3] > 200
                && pixel[..3]
                    .iter()
                    .zip(color)
                    .all(|(have, want)| have.abs_diff(want) < 40)
        };
        let strokes = raster
            .rgba
            .chunks(4)
            .filter(|pixel| near(pixel, accent))
            .count();
        assert!(
            strokes > 50,
            "node borders are drawn in the accent: {strokes} pixels"
        );
        let lit = raster.rgba.chunks(4).filter(|pixel| pixel[3] > 200).count();
        assert!(lit > 500, "the diagram has pixels: {lit}");
    }
}

#[test]
fn diagram_blocks_are_drawn_natively_offline() {
    scenario(bmux_html::HtmlEngine::simulator(), false);
}

#[cfg(any(feature = "html-pages", feature = "html-pages-quickjs"))]
#[test]
fn diagrams_rasterize_in_the_builtin_engine() {
    scenario(bmux_html::HtmlEngine::native(), true);
}

/// A ```` ```mermaid ```` fence of a markdown page is drawn by the renderer alone: there is
/// no engine, document or script behind it.
#[test]
fn a_mermaid_fence_renders_with_no_js_engine() {
    use bcode_page::diagrams::{MarkdownRun, block_html, markdown_fences};
    let html: String =
        markdown_fences("Intro\n\n```mermaid\nsequenceDiagram\n  Alice->>Bob: hi\n```\n")
            .into_iter()
            .map(|run| match run {
                MarkdownRun::Markdown(text) => format!("<p>{text}</p>"),
                MarkdownRun::Mermaid(source) => block_html(&source),
            })
            .collect();
    let renderer = DiagramRenderer::new();
    let page = Arc::new(page("fence", &html));
    let svg = renderer.expand(&page, false, true);
    let svg = svg.html.as_deref().unwrap();
    assert!(
        svg.contains("<svg") && svg.contains("Alice") && svg.contains("Bob"),
        "{svg}"
    );
    assert!(!svg.contains("<script"), "the drawing needs no script");
    let cells = renderer.expand(&page, false, false);
    let cells = cells.html.as_deref().unwrap();
    assert!(
        cells.contains("bc-diagram-grid") && cells.contains("Alice"),
        "{cells}"
    );
}

/// With scripts turned off (`[page] js = "off"`) a page's diagram still lays out.
#[test]
fn diagrams_lay_out_with_scripts_off() {
    let worker = PageLayoutWorker::with_engine_config(
        bmux_html::HtmlEngine::simulator(),
        PageEngineConfig {
            scripts: false,
            ..PageEngineConfig::default()
        },
    );
    let page = page(
        "noscript",
        "<pre class=\"mermaid\">flowchart TD\n  Start --&gt; Stop</pre>",
    );
    let rendering = worker
        .layout(&page, 60, false, false, &PageCancellation::default())
        .expect("layout");
    let text: String = rendering
        .snapshot
        .runs
        .iter()
        .map(|run| run.text.as_str())
        .collect();
    assert!(
        text.contains("Start") && text.contains("Stop") && text.contains('─'),
        "the diagram is drawn as text: {text}"
    );
}

#[test]
fn the_host_theme_colors_the_drawing_and_the_diagram_config_overrides_it() {
    let palette = bcode_page::style::PagePalette::dark();
    let config = palette.mermaid_config();
    let accent = bcode_page::style::hex(palette.accent);
    let Drawn::Svg(themed) = draw("flowchart LR\n  A --> B", &config, DiagramForm::Svg) else {
        panic!("drawn");
    };
    assert!(themed.contains(&accent), "{themed}");
    let own = "%%{init: {\"themeVariables\": {\"primaryBorderColor\": \"#ff0000\"}}}%%\nflowchart LR\n  A --> B";
    let Drawn::Svg(overridden) = draw(own, &config, DiagramForm::Svg) else {
        panic!("drawn");
    };
    assert!(overridden.contains("#ff0000"), "{overridden}");
    let Drawn::Cells(cells) = draw("flowchart LR\n  A --> B", &config, DiagramForm::Cells) else {
        panic!("drawn");
    };
    assert!(
        cells.contains(&accent),
        "box drawing takes the stroke color: {cells}"
    );
}

#[test]
fn oversized_or_hostile_sources_are_refused_or_escaped() {
    let long = format!(
        "flowchart TD\n{}",
        "A --> B\n".repeat(MAX_SOURCE_BYTES / 8 + 1)
    );
    assert!(matches!(
        draw(&long, "{}", DiagramForm::Svg),
        Drawn::Failed(reason) if reason.contains("longer than")
    ));
    let hostile = "flowchart LR\n  A[\"<script>x</script> \u{1b}[31m\"] --> B";
    for form in [DiagramForm::Svg, DiagramForm::Cells] {
        match draw(hostile, "{}", form) {
            Drawn::Svg(out) | Drawn::Cells(out) => {
                assert!(!out.contains("<script"), "{out}");
                assert!(!out.contains('\u{1b}'), "{out}");
            }
            Drawn::Failed(reason) => panic!("{reason}"),
        }
    }
}

#[test]
fn pages_without_styles_of_their_own_get_the_host_palette() {
    let worker = PageLayoutWorker::with_engine(bmux_html::HtmlEngine::simulator());
    let bare = page("bare", "<table><tr><td>x</td></tr></table>");
    let styled = page(
        "styled",
        "<style>td { color: red }</style><table><tr><td>x</td></tr></table>",
    );
    assert_eq!(
        worker.prepared(&bare, true, false).html,
        bare.html,
        "no palette, no sheet"
    );
    worker.set_palette(Some(bcode_page::style::PagePalette::dark()));
    let prepared = worker.prepared(&bare, true, false);
    assert!(
        prepared
            .html
            .as_deref()
            .unwrap()
            .contains(bcode_page::style::BASE_STYLE_MARK)
    );
    assert_ne!(prepared.render_key(), bare.render_key());
    assert_eq!(
        worker.prepared(&styled, true, false).html,
        styled.html,
        "a page with its own styles is laid out as written"
    );
}

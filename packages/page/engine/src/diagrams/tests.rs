//! The built-in Mermaid draws diagram blocks from the binary, offline, cached by content.

use super::*;
use crate::{PageCancellation, PageLayoutWorker};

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

/// A page with a flowchart and a broken diagram is laid out: the flowchart becomes an SVG
/// figure drawn from the built-in bundle (there is no library reader, session or network),
/// the broken one keeps its source with the reason, and both are reused from the cache.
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
        "a diagram Mermaid cannot draw keeps its source"
    );
    assert!(
        expanded_html.contains(&bcode_page::style::hex(palette.accent)),
        "drawn in the palette's colors"
    );
    assert_ne!(expanded.render_key(), page.render_key());
    let again = Instant::now();
    let cached = worker.prepared(&page, true, true);
    assert!(Arc::ptr_eq(&cached, &expanded) || cached.html == expanded.html);
    assert!(again.elapsed() < first, "the second expansion is cached");
    let unexpanded = worker.prepared(&page, true, false);
    assert_eq!(
        unexpanded.html, page.html,
        "without graphics the source shows as text"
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
fn the_built_in_mermaid_draws_diagram_blocks_offline() {
    scenario(bmux_html::HtmlEngine::simulator(), false);
}

#[cfg(feature = "html-pages")]
#[test]
fn diagrams_rasterize_in_the_builtin_engine() {
    scenario(bmux_html::HtmlEngine::blitz(), true);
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

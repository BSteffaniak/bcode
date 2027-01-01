#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
#![cfg(any(feature = "html-pages", feature = "html-pages-quickjs"))]

//! The page engine this binary's `html-pages` feature builds runs page scripts.
//!
//! The crates that host pages cannot show this themselves: their dev-dependencies enable a
//! script engine, whatever their `html-pages` feature does. This crate's do not.

use bcode_page_engine::{PageCancellation, PageLayoutWorker};

#[test]
fn page_scripts_change_the_document_and_draw_canvases() {
    let page = bcode_page::fence_page_ref(
        &bcode_page::fence::page_fences(
            "```page\n<p id=x>static</p><canvas id=c width=80 height=40></canvas><script>document.getElementById('x').textContent = 'script' + 'ed'; var g = document.getElementById('c').getContext('2d'); g.fillStyle = '#3a6'; g.fillRect(0, 0, 80, 40);</script>\n```\n",
        )[0],
        &bcode_page_models::PagePolicy::default(),
    );
    let rendering = PageLayoutWorker::builtin()
        .expect("html-pages includes the built-in engine")
        .layout(&page, 40, true, true, &PageCancellation::default())
        .expect("the page is laid out");
    let text: String = rendering
        .snapshot
        .runs
        .iter()
        .map(|run| run.text.as_str())
        .collect();
    assert!(text.contains("scripted"), "the script ran: {text:?}");
    assert!(
        rendering.rasters.values().any(|raster| raster
            .rgba
            .chunks(4)
            .any(|pixel| pixel == [0x33, 0xaa, 0x66, 0xff])),
        "the script's fill is in the canvas"
    );
}

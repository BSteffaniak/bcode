//! Libraries load once by digest, are capped and verified, and real libraries run from them.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bcode_page_models::{AssetDigest, AssetRef, PageId, PageLibrary, PagePolicy};

use super::*;
use crate::{PageCancellation, PageEngineConfig, PageLayoutWorker};

const MERMAID: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/libraries/mermaid-10.9.1.min.js"
);
const MERMAID_PATH: &str = "ext/5d2c0a9e7f11-mermaid.min.js";

/// Serves artifact references from memory and counts reads.
#[derive(Default)]
struct MapReader {
    references: BTreeMap<(String, String), Vec<u8>>,
    reads: AtomicUsize,
}

impl LibraryReader for MapReader {
    fn read_range(
        &self,
        _session: SessionId,
        artifact_id: &str,
        reference_key: &str,
        offset: u64,
        length: u32,
    ) -> Result<(Vec<u8>, u64), String> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        let bytes = self
            .references
            .get(&(artifact_id.to_owned(), reference_key.to_owned()))
            .ok_or_else(|| "not found".to_owned())?;
        let start = usize::try_from(offset).unwrap().min(bytes.len());
        let end = (start + length as usize).min(bytes.len());
        Ok((bytes[start..end].to_vec(), bytes.len() as u64))
    }
}

fn library(path: &str, bytes: &[u8]) -> PageLibrary {
    PageLibrary {
        path: path.to_owned(),
        asset: AssetRef {
            digest: AssetDigest(hex::encode(sha2::Sha256::digest(bytes))),
            content_type: "text/javascript".to_owned(),
            byte_len: bytes.len() as u64,
        },
    }
}

fn page(id: &str, html: &str, libraries: Vec<PageLibrary>, artifact: &str) -> PageRef {
    let mut page = bcode_page::page_ref_with_libraries(
        PageId::new(id).unwrap(),
        None,
        None,
        PagePolicy::default(),
        html,
        &BTreeMap::new(),
        libraries,
    );
    page.library_artifact = Some(artifact.to_owned());
    page
}

fn worker(reader: Arc<MapReader>, config: PageEngineConfig) -> PageLayoutWorker {
    let worker = PageLayoutWorker::with_engine_config(bmux_html::HtmlEngine::simulator(), config);
    worker.set_session(Some(SessionId::new()));
    worker.set_library_reader(Some(reader));
    worker
}

fn diagram(label: &str) -> String {
    format!(
        r#"<!doctype html><html><body><div id="out"></div>
<script src="{MERMAID_PATH}"></script>
<script>
  mermaid.initialize({{ startOnLoad: false }});
  mermaid.render('flow', 'graph TD; A[{label}]-->B{{Decide}}; B-->C[Done];')
    .then((r) => {{ document.getElementById('out').innerHTML = r.svg; window.rendered = true; }})
    .catch((e) => {{ window.failure = String(e); }});
</script></body></html>"#
    )
}

/// Two pages load Mermaid from one verified, shared copy and draw a flowchart; with
/// `labels`, the rasterized diagram must show its node labels (HTML in `<foreignObject>`,
/// drawn as SVG text).
fn mermaid_scenario(engine: bmux_html::HtmlEngine, labels: bool) {
    let bytes = std::fs::read(MERMAID).expect("vendored Mermaid");
    let mermaid = library(MERMAID_PATH, &bytes);
    let key = bcode_page_models::library_reference_key(&mermaid.asset.digest);
    let reader = Arc::new(MapReader {
        references: BTreeMap::from([
            (("first-artifact".to_owned(), key.clone()), bytes.clone()),
            (("second-artifact".to_owned(), key), bytes.clone()),
        ]),
        ..MapReader::default()
    });
    let mut config = PageEngineConfig::default();
    // Unoptimized test builds evaluate the bundle much slower than release builds.
    config.limits.script_turn_ms = 300_000;
    let worker = PageLayoutWorker::with_engine_config(engine, config);
    worker.set_session(Some(SessionId::new()));
    worker.set_library_reader(Some(Arc::clone(&reader) as Arc<dyn LibraryReader>));
    let first = page(
        "first",
        &diagram("Start"),
        vec![mermaid.clone()],
        "first-artifact",
    );
    let second = page(
        "second",
        &diagram("Again"),
        vec![mermaid],
        "second-artifact",
    );
    assert!(
        first.html.as_deref().unwrap().len() < 4096,
        "the page carries a reference, not the 3 MB library"
    );
    let cancellation = PageCancellation::default();
    let reads_before = reader.reads.load(Ordering::SeqCst);
    for page in [&first, &second] {
        worker
            .layout(page, 80, false, false, &cancellation)
            .expect("layout");
        let document = worker.document(page).expect("document");
        for frame in 1..=10 {
            document.tick(Duration::from_millis(frame * 16)).unwrap();
        }
        assert_eq!(
            document
                .evaluate("String(window.rendered || window.failure)")
                .unwrap(),
            "true",
            "{:?}",
            document.take_console()
        );
        assert!(
            document
                .evaluate(
                    "String(Array.from(document.querySelectorAll('#out *')).filter((e) => \
                     e.tagName.toLowerCase() === 'foreignobject').length)",
                )
                .unwrap()
                .parse::<u32>()
                .unwrap()
                >= 3,
            "node labels are HTML in foreignObject"
        );
        let rendering = worker
            .layout(page, 80, false, true, &cancellation)
            .expect("layout with graphics");
        let island = rendering
            .snapshot
            .islands
            .iter()
            .find(|island| island.kind == bmux_html::models::IslandKind::Svg)
            .expect("the diagram is an SVG island");
        if labels {
            let raster = rendering.rasters.get(&island.id).expect("rasterized");
            let dark = raster
                .rgba
                .chunks(4)
                .filter(|pixel| pixel[3] > 200 && pixel[0] < 90 && pixel[1] < 90 && pixel[2] < 90)
                .count();
            assert!(
                dark > 50,
                "labels are drawn as SVG text: {dark} dark pixels"
            );
        }
    }
    let reads = reader.reads.load(Ordering::SeqCst) - reads_before;
    assert!(
        reads <= bytes.len().div_ceil(LIBRARY_READ_CHUNK as usize),
        "the library is read at most once for both pages, in bounded ranges: {reads} reads"
    );
}

#[test]
fn pages_share_one_verified_copy_of_mermaid() {
    mermaid_scenario(bmux_html::HtmlEngine::simulator(), false);
}

#[cfg(feature = "html-pages")]
#[test]
fn mermaid_draws_its_labels_in_the_builtin_engine() {
    mermaid_scenario(bmux_html::HtmlEngine::blitz(), true);
}

#[test]
fn libraries_over_the_cap_or_not_matching_their_digest_are_refused() {
    let bytes = b"window.lib = 1;".repeat(100);
    let lib = library("ext/aaaaaaaaaaaa-lib.js", &bytes);
    let key = bcode_page_models::library_reference_key(&lib.asset.digest);
    let html = r#"<script src="ext/aaaaaaaaaaaa-lib.js"></script><p>x</p>"#;
    let reader = Arc::new(MapReader {
        references: BTreeMap::from([
            (("a".to_owned(), key.clone()), bytes),
            (("tampered".to_owned(), key), b"window.lib = 2;".repeat(100)),
        ]),
        ..MapReader::default()
    });
    let capped = worker(
        Arc::clone(&reader),
        PageEngineConfig {
            max_library_bytes: 100,
            ..PageEngineConfig::default()
        },
    );
    let cancellation = PageCancellation::default();
    let error = capped
        .layout(
            &page("capped", html, vec![lib.clone()], "a"),
            40,
            false,
            false,
            &cancellation,
        )
        .unwrap_err();
    assert!(error.contains("larger than 100 bytes"), "{error}");
    assert_eq!(reader.reads.load(Ordering::SeqCst), 0, "nothing is read");
    let worker = worker(Arc::clone(&reader), PageEngineConfig::default());
    let error = worker
        .layout(
            &page("tampered", html, vec![lib.clone()], "tampered"),
            40,
            false,
            false,
            &cancellation,
        )
        .unwrap_err();
    assert!(error.contains("does not match its digest"), "{error}");
    let page = page("good", html, vec![lib], "a");
    worker
        .layout(&page, 40, false, false, &cancellation)
        .expect("a verified library loads");
    let document = worker.document(&page).unwrap();
    assert_eq!(document.evaluate("String(window.lib)").unwrap(), "1");
    let inlined = worker.self_contained(&page).expect("self-contained");
    assert!(inlined.libraries.is_empty() && inlined.library_artifact.is_none());
    assert!(
        inlined
            .html
            .unwrap()
            .contains("data:text/javascript;base64,")
    );
}

//! Libraries load once by digest, are capped and verified, and pages run them.

use std::sync::atomic::{AtomicUsize, Ordering};

use bcode_page_models::{AssetDigest, AssetRef, PageId, PageLibrary, PagePolicy};

use super::*;
use crate::{PageCancellation, PageEngineConfig, PageLayoutWorker};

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

/// Two pages in different artifacts load one library from one verified, shared copy, read
/// once in bounded ranges, and each runs it.
#[test]
fn pages_share_one_verified_copy_of_a_library() {
    let mut bytes = b"window.shared = (window.shared || 0) + 1;\n".to_vec();
    while bytes.len() <= LIBRARY_READ_CHUNK as usize * 2 {
        bytes.extend_from_slice(b"// padding to span several bounded reads\n");
    }
    let path = "ext/5d2c0a9e7f11-shared.js";
    let shared = library(path, &bytes);
    let key = bcode_page_models::library_reference_key(&shared.asset.digest);
    let reader = Arc::new(MapReader {
        references: BTreeMap::from([
            (("first-artifact".to_owned(), key.clone()), bytes.clone()),
            (("second-artifact".to_owned(), key), bytes.clone()),
        ]),
        ..MapReader::default()
    });
    let worker = worker(Arc::clone(&reader), PageEngineConfig::default());
    let html = format!("<script src=\"{path}\"></script><p>x</p>");
    let first = page("first", &html, vec![shared.clone()], "first-artifact");
    let second = page("second", &html, vec![shared], "second-artifact");
    assert!(
        first.html.as_deref().unwrap().len() < 4096,
        "the page carries a reference, not the library"
    );
    let cancellation = PageCancellation::default();
    for page in [&first, &second] {
        worker
            .layout(page, 80, false, false, &cancellation)
            .expect("layout");
        let document = worker.document(page).expect("document");
        assert_eq!(document.evaluate("String(window.shared)").unwrap(), "1");
    }
    let reads = reader.reads.load(Ordering::SeqCst);
    assert!(
        reads <= bytes.len().div_ceil(LIBRARY_READ_CHUNK as usize),
        "the library is read at most once for both pages, in bounded ranges: {reads} reads"
    );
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

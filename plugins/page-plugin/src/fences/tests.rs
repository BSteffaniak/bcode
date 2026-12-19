//! Fence promotion and resources against a real page store and a table fetcher.

use std::collections::BTreeMap;
use std::sync::Mutex;

use bcode_page::resources::{Fetched, Transport};
use bcode_page_models::{FenceResourcesRequest, PageId};

use super::*;
use crate::{PluginPageConfig, SourcesConfig};

const CHART: &str = "https://cdn.jsdelivr.net/npm/chart.js@4.4.1/dist/chart.umd.min.js";

#[derive(Default)]
struct TableFetcher {
    responses: BTreeMap<String, Vec<u8>>,
    requests: Mutex<Vec<String>>,
}

impl Fetcher for TableFetcher {
    fn fetch(
        &self,
        url: &url::Url,
        transport: &Transport,
        _max_bytes: u64,
        _timeout: std::time::Duration,
    ) -> Result<Fetched, String> {
        transport.admits(url)?;
        self.requests.lock().unwrap().push(url.to_string());
        let body = self
            .responses
            .get(url.as_str())
            .ok_or_else(|| "the server answered 404 Not Found".to_owned())?;
        Ok(Fetched {
            bytes: body.clone(),
            content_type: None,
            url: url.clone(),
        })
    }
}

fn fetcher() -> TableFetcher {
    TableFetcher {
        responses: BTreeMap::from([(CHART.to_owned(), b"window.Chart=1;".to_vec())]),
        ..TableFetcher::default()
    }
}

fn message(root: &std::path::Path) -> ObserveMessageRequest {
    ObserveMessageRequest {
        artifact_root: root.display().to_string(),
        message_sequence: 7,
        created_at_ms: 1,
        text: format!(
            "Here:\n\n```page id=chart\n<canvas id=c></canvas><script src=\"{CHART}\"></script>\n```\n"
        ),
        agent_id: Some("build".to_owned()),
    }
}

fn config(allow: &[&str], deny: &[&str]) -> PluginPageConfig {
    PluginPageConfig {
        sources: SourcesConfig {
            allow: allow.iter().map(|host| (*host).to_owned()).collect(),
            ask: Vec::new(),
            deny: deny.iter().map(|host| (*host).to_owned()).collect(),
        },
        ..PluginPageConfig::default()
    }
}

#[test]
fn allowed_resources_are_fetched_when_the_message_completes() {
    let dir = tempfile::tempdir().unwrap();
    let fetcher = fetcher();
    let response = observe_message(
        &fetcher,
        &config(&["cdn.jsdelivr.net"], &[]),
        &message(dir.path()),
    )
    .unwrap();
    let update = &response.updates[0];
    assert_eq!(update.page_id.as_str(), "chart");
    assert_eq!(update.message_sequence, 7);
    assert_eq!(update.pending.len(), 0);
    let page = shown(update);
    let html = page.html.clone().unwrap();
    assert!(
        html.contains("src=\"ext/"),
        "a library is referenced, not inlined: {html}"
    );
    assert_eq!(page.libraries.len(), 1);
    assert_eq!(
        page.library_artifact.as_deref(),
        Some(bcode_page_models::PAGE_STORE_ARTIFACT_ID)
    );
    // The page store serves the library by digest in bounded ranges.
    let digest = page.libraries[0].asset.digest.0.clone();
    let range = library_range(&bcode_page_models::ReadLibraryRangeRequest {
        artifact_root: dir.path().display().to_string(),
        digest,
        offset: 7,
        length: 4,
    })
    .unwrap();
    assert_eq!(range.total_bytes, b"window.Chart=1;".len() as u64);
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(&range.bytes_base64)
            .unwrap(),
        b"Char"
    );
    assert_eq!(*fetcher.requests.lock().unwrap(), [CHART]);
    // The same message again (a reopened or replayed session) writes and fetches nothing.
    let again = observe_message(
        &fetcher,
        &config(&["cdn.jsdelivr.net"], &[]),
        &message(dir.path()),
    )
    .unwrap();
    assert_eq!(again.updates.len(), 0);
    assert_eq!(fetcher.requests.lock().unwrap().len(), 1);
}

#[test]
fn asked_resources_wait_durably_until_the_user_decides() {
    let dir = tempfile::tempdir().unwrap();
    let fetcher = fetcher();
    let config = config(&[], &[]);
    let response = observe_message(&fetcher, &config, &message(dir.path())).unwrap();
    let update = &response.updates[0];
    assert_eq!(update.pending, [CHART]);
    assert!(
        update.page.is_none(),
        "nothing fetched yet: the fence shows as written"
    );
    assert_eq!(
        fetcher.requests.lock().unwrap().len(),
        0,
        "nothing fetched before approval"
    );
    let fence = FenceResourcesRequest {
        artifact_root: dir.path().display().to_string(),
        page_id: "chart".to_owned(),
        source_digest: update.source_digest.clone(),
    };
    // Durable: a fresh plugin process reads the same pending state.
    let waiting = pending(&fence).unwrap();
    assert_eq!(waiting.urls, [CHART]);
    assert_eq!(waiting.message_sequence, 7);
    assert_eq!(waiting.agent_id.as_deref(), Some("build"));
    let approved = resolve(
        &fetcher,
        &config,
        &ResolveFenceResourcesRequest {
            fence: fence.clone(),
            approved: true,
            urls: vec![CHART.to_owned()],
        },
    )
    .unwrap();
    let update = &approved.updates[0];
    assert_eq!(update.pending.len(), 0);
    assert!(
        shown(update)
            .html
            .is_some_and(|html| html.contains("src=\"ext/"))
    );
    assert_eq!(pending(&fence).unwrap().urls.len(), 0);
    // A repeated decision changes nothing.
    let repeated = resolve(
        &fetcher,
        &config,
        &ResolveFenceResourcesRequest {
            fence,
            approved: true,
            urls: vec![CHART.to_owned()],
        },
    )
    .unwrap();
    assert_eq!(repeated.updates.len(), 0);
    assert_eq!(fetcher.requests.lock().unwrap().len(), 1);
}

#[test]
fn denied_resources_are_recorded_as_not_fetched() {
    let dir = tempfile::tempdir().unwrap();
    let fetcher = fetcher();
    let by_config = observe_message(
        &fetcher,
        &config(&[], &["cdn.jsdelivr.net"]),
        &message(dir.path()),
    )
    .unwrap();
    let update = &by_config.updates[0];
    assert_eq!(update.pending.len(), 0);
    assert_eq!(update.not_fetched[0].url, CHART);
    assert_eq!(update.not_fetched[0].reason, "denied by [page] sources");

    let other = tempfile::tempdir().unwrap();
    let asked = observe_message(&fetcher, &config(&[], &[]), &message(other.path())).unwrap();
    let denied = resolve(
        &fetcher,
        &config(&[], &[]),
        &ResolveFenceResourcesRequest {
            fence: FenceResourcesRequest {
                artifact_root: other.path().display().to_string(),
                page_id: "chart".to_owned(),
                source_digest: asked.updates[0].source_digest.clone(),
            },
            approved: false,
            urls: vec![CHART.to_owned()],
        },
    )
    .unwrap();
    let update = &denied.updates[0];
    assert_eq!(update.pending.len(), 0);
    assert_eq!(update.not_fetched[0].reason, DENIED_BY_USER);
    assert!(update.page.is_none());
    assert_eq!(
        fetcher.requests.lock().unwrap().len(),
        0,
        "nothing was ever fetched"
    );
}

#[test]
fn fences_without_resources_are_promoted_as_before() {
    let dir = tempfile::tempdir().unwrap();
    let mut request = message(dir.path());
    request.text = "```page id=plain\n<p>hi</p>\n```\n".to_owned();
    let response = observe_message(&fetcher(), &config(&[], &[]), &request).unwrap();
    assert_eq!(response.updates.len(), 0);
    let store = PageStore::for_artifact_root(dir.path());
    let record = store
        .latest(&PageId::new("plain").unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(record.owner, PageOwner::Message { sequence: 7 });
}

#[test]
fn a_second_fence_reuses_the_stored_library_without_fetching_or_asking() {
    let dir = tempfile::tempdir().unwrap();
    let fetcher = fetcher();
    let config = config(&[], &[]);
    let first = observe_message(&fetcher, &config, &message(dir.path())).unwrap();
    let fence = FenceResourcesRequest {
        artifact_root: dir.path().display().to_string(),
        page_id: "chart".to_owned(),
        source_digest: first.updates[0].source_digest.clone(),
    };
    resolve(
        &fetcher,
        &config,
        &ResolveFenceResourcesRequest {
            fence,
            approved: true,
            urls: vec![CHART.to_owned()],
        },
    )
    .unwrap();
    let mut second = message(dir.path());
    second.message_sequence = 9;
    second.text = second.text.replace("id=chart", "id=again");
    let response = observe_message(&fetcher, &config, &second).unwrap();
    let update = &response.updates[0];
    assert_eq!(
        update.pending.len(),
        0,
        "a stored library is not asked about"
    );
    assert!(update.page.is_some(), "the reused library renders");
    let page = shown(update);
    assert_eq!(page.libraries.len(), 1);
    assert_eq!(fetcher.requests.lock().unwrap().len(), 1, "fetched once");
    assert_eq!(
        std::fs::read_dir(dir.path().join("pages/assets"))
            .unwrap()
            .count(),
        1,
        "stored once"
    );
}

#[test]
fn library_ranges_refuse_unknown_digests() {
    let dir = tempfile::tempdir().unwrap();
    let missing = library_range(&bcode_page_models::ReadLibraryRangeRequest {
        artifact_root: dir.path().display().to_string(),
        digest: "a".repeat(64),
        offset: 0,
        length: 8,
    });
    assert!(missing.is_err());
    let invalid = library_range(&bcode_page_models::ReadLibraryRangeRequest {
        artifact_root: dir.path().display().to_string(),
        digest: "../x".to_owned(),
        offset: 0,
        length: 8,
    });
    assert!(invalid.is_err());
}

/// The page an update shows, read back from its artifact metadata.
fn shown(update: &bcode_page_models::FenceResourcesUpdate) -> bcode_page_models::PageRef {
    serde_json::from_value(update.page.clone().expect("a shown page")).expect("a page reference")
}

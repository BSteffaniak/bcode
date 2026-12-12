use super::*;
use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::thread;

#[test]
fn default_and_explicit_static_urls_use_the_generated_artifact() {
    for base in [
        DEFAULT_REMOTE_CATALOG_URL,
        "https://example.org/models/v1/catalog.json",
    ] {
        let client = RemoteCatalogClient::new(RemoteCatalogOptions {
            base_url: base.into(),
            disabled: false,
            ..RemoteCatalogOptions::disabled()
        })
        .unwrap();
        assert_eq!(
            client.catalog_url().unwrap().as_str(),
            if base == DEFAULT_REMOTE_CATALOG_URL {
                "https://models.bmux.dev/v1/catalog.json"
            } else {
                base
            }
        );
    }
}

fn serve(
    responses: Vec<String>,
) -> (
    RemoteCatalogClient,
    tempfile::TempDir,
    thread::JoinHandle<Vec<String>>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cache = tempfile::tempdir().unwrap();
    let client = RemoteCatalogClient::new(RemoteCatalogOptions {
        base_url: format!("http://{}", listener.local_addr().unwrap()),
        cache_dir: cache.path().to_owned(),
        disabled: false,
        ..RemoteCatalogOptions::disabled()
    })
    .unwrap();
    let server = thread::spawn(move || {
        responses
            .into_iter()
            .map(|response| {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let request = BufReader::new(&socket)
                    .lines()
                    .map(std::result::Result::unwrap)
                    .take_while(|line| !line.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n");
                write!(socket, "HTTP/1.1 {response}").unwrap();
                request.to_ascii_lowercase()
            })
            .collect()
    });
    (client, cache, server)
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn ok(document: &CatalogDocument) -> String {
    let body = serde_json::to_string(document).unwrap();
    format!(
        "200 OK\r\nConnection: close\r\nETag: W/\"revision\"\r\nLast-Modified: Wed, 21 Oct 2015 07:28:00 GMT\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

#[test]
fn conditional_refresh_commits_document_with_validators() {
    let document = CatalogDocument::empty("first", "2026-01-01T00:00:00Z");
    let (client, cache, server) = serve(vec![
        ok(&document),
        "304 Not Modified\r\nConnection: close\r\n\r\n".into(),
    ]);
    let path = cache.path().join("catalog.json");
    let rt = runtime();
    assert_eq!(rt.block_on(client.fetch_catalog()).unwrap(), document);
    assert_eq!(rt.block_on(client.fetch_catalog()).unwrap(), document);
    assert_eq!(
        serde_json::from_slice::<CatalogDocument>(&fs::read(&path).unwrap()).unwrap(),
        document
    );
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH)
        .unwrap();
    assert_eq!(
        client.inspect_cached_catalog().state,
        CatalogCacheState::Expired
    );
    assert_eq!(rt.block_on(client.refresh_catalog()).unwrap(), document);
    assert_eq!(
        client.inspect_cached_catalog().state,
        CatalogCacheState::Fresh
    );
    let requests = server.join().unwrap();
    assert!(requests[0].starts_with("get /api/v1/catalog http/1.1"));
    assert!(!requests[0].contains("if-none-match"));
    assert!(requests[1].contains("if-none-match: w/\"revision\""));
    assert!(requests[1].contains("if-modified-since: wed, 21 oct 2015 07:28:00 gmt"));
    assert!(!requests[1].contains("authorization:"));
}

#[test]
fn unsuccessful_refresh_preserves_legacy_cache_and_respects_expiry() {
    let document = CatalogDocument::empty("baseline", "2026-01-01T00:00:00Z");
    let mut incompatible = document.clone();
    incompatible.schema_version = "future".into();
    let (mut client, cache, server) = serve(vec![
        "304 Not Modified\r\nConnection: close\r\n\r\n".into(),
        "200 OK\r\nContent-Length: 1\r\n\r\n{".into(),
        ok(&incompatible),
        format!(
            "200 OK\r\nContent-Length: {}\r\n\r\n",
            MAX_CACHED_JSON_BYTES + 1
        ),
    ]);
    client.options.fresh_for = Duration::ZERO;
    let path = cache.path().join("catalog.json");
    let original = serde_json::to_vec(&document).unwrap();
    fs::write(&path, &original).unwrap();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(10))
        .unwrap();
    let rt = runtime();
    for _ in 0..4 {
        assert_eq!(rt.block_on(client.fetch_catalog()).unwrap(), document);
        assert_eq!(fs::read(&path).unwrap(), original);
    }
    assert!(
        server
            .join()
            .unwrap()
            .iter()
            .all(|request| !request.contains("if-none-match"))
    );
    assert_eq!(rt.block_on(client.fetch_catalog()).unwrap(), document);
    client.options.max_stale = Duration::from_secs(1);
    assert!(rt.block_on(client.fetch_catalog()).is_err());
    assert_eq!(fs::read_dir(cache.path()).unwrap().count(), 1);
}

#[test]
fn corrupt_and_cross_endpoint_caches_cannot_authorize_revalidation() {
    let document = CatalogDocument::empty("original", "2026-01-01T00:00:00Z");
    let (mut client, cache, server) = serve(vec![
        ok(&document),
        "304 Not Modified\r\nConnection: close\r\n\r\n".into(),
    ]);
    let path = cache.path().join("catalog.json");
    fs::write(&path, b"broken").unwrap();
    let rt = runtime();
    assert_eq!(rt.block_on(client.fetch_catalog()).unwrap(), document);
    let original = fs::read(&path).unwrap();
    client.options.base_url.push_str("/other");
    assert!(rt.block_on(client.fetch_catalog()).is_err());
    assert_eq!(fs::read(path).unwrap(), original);
    let requests = server.join().unwrap();
    assert!(!requests[1].contains("if-none-match"));
    assert!(!requests[1].contains("if-modified-since"));
}

#[test]
fn remote_support_cannot_override_local_denials_or_add_targets() {
    use bcode_model_catalog_models::BcodeSupportStatus;
    let mut local = crate::load_embedded_catalog().unwrap();
    let mut remote = local.clone();
    let entry = local
        .providers
        .get_mut("openai")
        .unwrap()
        .models
        .get_mut("gpt-5.6-sol")
        .unwrap();
    entry.bcode_support = BcodeSupportStatus::Unsupported;
    let denied = entry.deployments.pop().unwrap().target;
    entry.unsupported_by.insert(denied.clone());
    let provider = remote.providers.get_mut("openai").unwrap();
    let claim = provider.models.get_mut("gpt-5.6-sol").unwrap();
    claim.bcode_support = BcodeSupportStatus::Supported;
    claim.supported_by.insert(denied.clone());
    let mut new = claim.clone();
    new.model_id = "remote-only".to_owned();
    provider.models.insert(new.model_id.clone(), new);
    overlay_remote_catalog(&mut local, &remote);
    let models = &local.providers["openai"].models;
    let entry = &models["gpt-5.6-sol"];
    assert_eq!(entry.bcode_support, BcodeSupportStatus::Unsupported);
    assert!(entry.unsupported_by.contains(&denied));
    assert!(
        entry
            .deployments
            .iter()
            .all(|deployment| deployment.target != denied)
    );
    assert!(models["remote-only"].supported_by.is_empty());
    assert!(models["remote-only"].deployments.is_empty());
    assert_eq!(
        models["remote-only"].bcode_support,
        BcodeSupportStatus::Unknown
    );
}

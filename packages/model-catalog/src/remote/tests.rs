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
    assert_eq!(models["remote-only"].deployments, []);
    assert_eq!(
        models["remote-only"].bcode_support,
        BcodeSupportStatus::Unknown
    );
}

/// One provider whose every field that the overlay may change differs between the two sides.
fn full_provider(remote: bool) -> ProviderCatalog {
    let side = if remote { "remote" } else { "local" };
    let number = if remote { 20_000 } else { 10_000 };
    let target = serde_json::json!({
        "provider": "bedrock",
        "auth_mode": "bearer_token",
        "api_surface": "messages",
        "integration": "bcode",
    });
    let with_target = |mut value: serde_json::Value| {
        value
            .as_object_mut()
            .unwrap()
            .extend(target.as_object().unwrap().clone());
        value
    };
    let capabilities = serde_json::json!({
        "text_input": remote,
        "image_input": remote,
        "text_output": remote,
        "tool_use": remote,
        "parallel_tool_calls": remote,
        "required_tool_choice": remote,
        "named_tool_choice": remote,
        "strict_tool_schemas": remote,
        "structured_outputs": remote,
        "reasoning": remote,
        "prompt_cache": remote,
        "explicit_prompt_cache": remote,
        "prompt_cache_ttl_seconds": [number],
        "prompt_cache_min_prefix_tokens": number,
        "native_web_search": remote,
    });
    let reasoning = serde_json::json!({
        "effort_values": [side],
        "default_effort": side,
        "summary_values": [side],
        "default_summary": side,
        "raw_reasoning_supported": remote,
    });
    let pricing = serde_json::json!({
        "currency": side,
        "unit": "per_million_tokens",
        "input_micros": number,
        "revision": side,
    });
    let value = serde_json::json!({
        "provider_id": side,
        "display_name": side,
        "kind": if remote { "other" } else { "bedrock" },
        "website_url": side,
        "default_model_id": side,
        "default_codex_model_id": side,
        "fallback_model_ids": [side],
        "defaults": { "context_window": number },
        "error_handling": { "recoverable_error_patterns": [
            { "id": "shared", "enabled_by_default": remote, "match": { "code": side } },
            { "id": side, "enabled_by_default": true, "match": { "code": side } },
        ]},
        "models": { "model": {
            "model_id": side,
            "display_name": side,
            "aliases": [side],
            "status": if remote { "deprecated" } else { "stable" },
            "bcode_support": if remote { "unsupported" } else { "supported" },
            "context_window": number,
            "max_output_tokens": number,
            "max_image_input_base64_bytes": number,
            "family": side,
            "provider_model_kind": side,
            "replaced_by": side,
            "notes": side,
            "documentation_url": side,
            "pricing": pricing,
            "capabilities": capabilities,
            "reasoning": reasoning,
            "api_surface": if remote { "messages" } else { "converse" },
            "thinking_mode": if remote { "adaptive" } else { "budget" },
            "supported_by": [{ "provider": side, "auth_mode": "key", "api_surface": "messages" }],
            "unsupported_by": if remote { vec![target.clone()] } else { Vec::new() },
            "deployments": [with_target(serde_json::json!({
                "context_window": number,
                "max_output_tokens": number,
                "capabilities": capabilities,
                "reasoning": reasoning,
                "reasoning_replay": if remote { "reasoning" } else { "reasoning_content" },
                "pricing": pricing,
            }))],
            "live": { "source": side },
            "source": { "pricing": side, "metadata": side, "last_verified_at": side },
        }},
    });
    serde_json::from_value(value).unwrap()
}

/// Assert that the overlay changed every field of a record, except the fields in `kept`.
fn assert_overlaid(
    record: &str,
    kept: &[&str],
    local: &serde_json::Value,
    remote: &serde_json::Value,
    merged: &serde_json::Value,
) {
    for (field, remote) in remote.as_object().unwrap() {
        let (local, merged) = (&local[field], &merged[field]);
        if kept.contains(&field.as_str()) {
            assert_eq!(
                merged, local,
                "{record}.{field} belongs to the local catalog"
            );
        } else {
            assert_ne!(
                local, remote,
                "{record}.{field}: give both sides of `full_provider` a different value"
            );
            assert_ne!(merged, local, "{record}.{field} ignores the remote catalog");
        }
    }
}

#[test]
fn a_downloaded_catalog_changes_every_field_it_may_change() {
    let (local, remote) = (full_provider(false), full_provider(true));
    let mut merged = local.clone();
    overlay_provider(&mut merged, &remote);
    let [local, remote, merged] =
        [local, remote, merged].map(|provider| serde_json::to_value(provider).unwrap());

    for (path, kept) in [
        ("", ["provider_id", "kind"].as_slice()),
        (
            "/models/model",
            &[
                "model_id",
                "bcode_support",
                "supported_by",
                "unsupported_by",
            ],
        ),
        ("/models/model/capabilities", &[]),
        ("/models/model/reasoning", &[]),
        ("/models/model/source", &[]),
        (
            "/models/model/deployments/0",
            &[
                "provider",
                "auth_mode",
                "api_surface",
                "integration",
                "reasoning_replay",
            ],
        ),
        ("/models/model/deployments/0/capabilities", &[]),
        ("/models/model/deployments/0/reasoning", &[]),
    ] {
        let [local, remote, merged] =
            [&local, &remote, &merged].map(|provider| provider.pointer(path).unwrap());
        assert_overlaid(path, kept, local, remote, merged);
    }
}

#[test]
fn a_downloaded_catalog_cannot_switch_reasoning_replay_on() {
    let (mut merged, remote) = (full_provider(false), full_provider(true));
    let replay =
        |provider: &ProviderCatalog| provider.models["model"].deployments[0].reasoning_replay;
    merged.models.get_mut("model").unwrap().deployments[0].reasoning_replay = None;
    assert!(replay(&remote).is_some());
    overlay_provider(&mut merged, &remote);
    assert_eq!(replay(&merged), None);
}

#[test]
fn remote_retry_rules_replace_by_id_and_keep_the_other_local_rules() {
    let mut merged = full_provider(false);
    overlay_provider(&mut merged, &full_provider(true));
    let rules = merged
        .error_handling
        .recoverable_error_patterns
        .iter()
        .map(|rule| {
            (
                rule.id.as_str(),
                rule.enabled_by_default,
                rule.r#match.code.as_deref(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        rules,
        [
            ("shared", true, Some("remote")),
            ("local", true, Some("local")),
            ("remote", true, Some("remote")),
        ]
    );
}

#[test]
fn values_that_a_remote_catalog_omits_stay_local() {
    let local = full_provider(false);
    let mut remote: ProviderCatalog = serde_json::from_value(serde_json::json!({
        "provider_id": "local",
        "display_name": "local",
        "kind": "bedrock",
        "models": { "model": {
            "model_id": "local", "display_name": "local", "status": "stable",
        }},
    }))
    .unwrap();
    remote.models.get_mut("model").unwrap().live = Some(LiveModelMetadata::default());
    let mut merged = local.clone();
    overlay_provider(&mut merged, &remote);
    // Live metadata always names the catalog that the entry was read from.
    merged.models.get_mut("model").unwrap().live = local.models["model"].live.clone();
    assert_eq!(merged, local);
}

//! Tool behavior against a real page store in a temporary artifact root.

use super::*;

fn invocation(name: &str, arguments: serde_json::Value, root: &Path) -> ToolInvocationRequest {
    ToolInvocationRequest {
        tool_call_id: format!("call-{name}"),
        name: name.to_owned(),
        arguments,
        preparation_descriptor: json!({"artifact_root": root}),
    }
}

fn artifact_page(response: &ToolInvocationResponse) -> PageRef {
    assert!(!response.is_error, "{}", response.output);
    let Some(ToolInvocationResult::Artifact { artifact }) = &response.result else {
        panic!("artifact expected");
    };
    assert_eq!(artifact.schema, PAGE_ARTIFACT_SCHEMA);
    assert_eq!(artifact.producer_plugin_id, PAGE_PLUGIN_ID);
    serde_json::from_value(artifact.metadata.clone()).expect("page ref metadata")
}

#[test]
fn create_update_and_patch_produce_versioned_page_artifacts() {
    let dir = tempfile::tempdir().unwrap();
    let plugin = PagePlugin::default();
    let config = PluginPageConfig::default();
    let created = plugin.invoke_tool(
        &invocation(
            PAGE_CREATE,
            json!({"page_id": "summary", "title": "Summary", "html": "<h1>Hi</h1><p id=\"status\">pending</p><a href=\"javascript:x\">x</a>"}),
            dir.path(),
        ),
        &config,
    );
    let page = artifact_page(&created);
    assert_eq!(page.page_id.as_str(), "summary");
    assert_eq!(page.version, Some(bcode_page_models::PageVersion(1)));
    assert!(!page.html.as_deref().unwrap().contains("javascript"));
    assert!(
        created
            .output
            .starts_with("Created page `summary` v1 \"Summary\".")
    );
    assert!(created.output.contains("pending"));
    assert!(
        created.output.len() < 4096,
        "model-visible output is bounded"
    );

    let duplicate = plugin.invoke_tool(
        &invocation(
            PAGE_CREATE,
            json!({"page_id": "summary", "html": "x"}),
            dir.path(),
        ),
        &config,
    );
    assert!(duplicate.is_error);

    let patched = plugin.invoke_tool(
        &invocation(
            PAGE_UPDATE,
            json!({"page_id": "summary", "patch": {"element_id": "status", "html": "<p id=\"status\">done</p>"}}),
            dir.path(),
        ),
        &config,
    );
    let page = artifact_page(&patched);
    assert_eq!(page.version, Some(bcode_page_models::PageVersion(2)));
    let html = page.html.unwrap();
    assert!(
        html.contains(">done</p>") && !html.contains("pending"),
        "{html}"
    );
    assert_eq!(page.title.as_deref(), Some("Summary"));

    let missing = plugin.invoke_tool(
        &invocation(
            PAGE_UPDATE,
            json!({"page_id": "summary", "patch": {"element_id": "nope", "html": ""}}),
            dir.path(),
        ),
        &config,
    );
    assert!(missing.is_error && missing.output.contains("nope"));

    let opened = plugin.invoke_tool(
        &invocation(
            PAGE_OPEN,
            json!({"page_id": "summary", "version": 1}),
            dir.path(),
        ),
        &config,
    );
    assert_eq!(
        artifact_page(&opened).version,
        Some(bcode_page_models::PageVersion(1))
    );
}

#[test]
fn another_sessions_page_is_reported_as_not_this_sessions_with_a_way_forward() {
    let parent = tempfile::tempdir().unwrap();
    let child = tempfile::tempdir().unwrap();
    let plugin = PagePlugin::default();
    let config = PluginPageConfig::default();
    artifact_page(&plugin.invoke_tool(
        &invocation(
            PAGE_CREATE,
            json!({"page_id": "overview", "html": "<p>parent</p>"}),
            parent.path(),
        ),
        &config,
    ));

    let update = plugin.invoke_tool(
        &invocation(
            PAGE_UPDATE,
            json!({"page_id": "overview", "html": "<p>child</p>"}),
            child.path(),
        ),
        &config,
    );
    assert!(update.is_error);
    assert!(
        update
            .output
            .contains("this session has no page `overview`")
            && update
                .output
                .contains("belong to the session that wrote them")
            && update.output.contains("page_id `overview`"),
        "{}",
        update.output
    );
    let open = plugin.invoke_tool(
        &invocation(PAGE_OPEN, json!({"page_id": "overview"}), child.path()),
        &config,
    );
    assert!(open.is_error && open.output.contains("this session has no page"));

    // The way forward the error names works: the child publishes its own page with that id.
    let created = plugin.invoke_tool(
        &invocation(
            PAGE_CREATE,
            json!({"page_id": "overview", "html": "<p>child</p>"}),
            child.path(),
        ),
        &config,
    );
    assert_eq!(artifact_page(&created).page_id.as_str(), "overview");
}

#[test]
fn assets_are_inlined_into_the_rendered_page() {
    let dir = tempfile::tempdir().unwrap();
    let plugin = PagePlugin::default();
    let response = plugin.invoke_tool(
        &invocation(
            PAGE_CREATE,
            json!({"html": "<img alt=\"dot\" src=\"dot.png\">", "assets": {"dot.png": {"base64": "AQID", "content_type": "image/png"}}}),
            dir.path(),
        ),
        &PluginPageConfig::default(),
    );
    let page = artifact_page(&response);
    assert_eq!(page.page_id.as_str(), "page-1");
    assert!(page.html.unwrap().contains("data:image/png;base64,AQID"));
}

#[test]
fn configuration_narrows_page_policy_and_sessions_without_storage_fail_clearly() {
    let dir = tempfile::tempdir().unwrap();
    let plugin = PagePlugin::default();
    let config = PluginPageConfig {
        js: Some("off".to_owned()),
        network: Some("deny".to_owned()),
        ..PluginPageConfig::default()
    };
    let response = plugin.invoke_tool(
        &invocation(
            PAGE_CREATE,
            json!({"html": "<p>x</p>", "policy": {"js": "on", "network_hosts": ["cdn.example"]}}),
            dir.path(),
        ),
        &config,
    );
    let page = artifact_page(&response);
    assert_eq!(page.policy.js, ScriptPolicy::Off);
    assert_eq!(page.policy.network, NetworkPolicy::Deny);
    let mut no_root = invocation(PAGE_CREATE, json!({"html": "x"}), dir.path());
    no_root.preparation_descriptor = json!({});
    assert!(plugin.invoke_tool(&no_root, &config).is_error);
}

#[test]
fn a_configuration_that_cannot_be_read_does_not_become_the_default() {
    let read = |config| {
        PluginPageConfig::of(&PluginConfigContext {
            config,
            ..Default::default()
        })
    };
    let denied = json!({"js": "off", "sources": {"deny": ["cdn.example"]}});
    assert_eq!(read(denied.clone()).unwrap().sources.deny, ["cdn.example"]);
    let mut broken = denied;
    broken["network_hosts"] = json!("cdn.example");
    assert!(read(broken).unwrap_err().contains("cannot be read"));
    assert!(read(serde_json::Value::Null).is_ok());
}

#[test]
fn preparation_asks_before_opening_outside_the_transcript() {
    let request = |arguments: serde_json::Value| bcode_tool::ToolPreparationRequest {
        invocation: bcode_tool::ToolInvocationDescriptor {
            invocation_id: "c".to_owned(),
            tool_name: PAGE_OPEN.to_owned(),
            arguments,
        },
        host_context: vec![bcode_tool::ToolHostContextEntry {
            schema: bcode_tool::TOOL_ARTIFACT_CONTEXT_SCHEMA.to_owned(),
            schema_version: bcode_tool::TOOL_ARTIFACT_CONTEXT_SCHEMA_VERSION,
            payload: json!({"root": "/tmp/artifacts"}),
        }],
    };
    let definition = tool_definitions()
        .into_iter()
        .find(|definition| definition.name == PAGE_OPEN)
        .unwrap();
    let config = PluginPageConfig::default();
    let browser = page_policy_operation(
        &request(json!({"page_id": "a", "target": "browser"})),
        &definition,
        &config,
    )
    .unwrap();
    assert!(browser.requires_permission);
    let inline = page_policy_operation(
        &request(json!({"page_id": "a", "target": "inline"})),
        &definition,
        &config,
    )
    .unwrap();
    assert!(!inline.requires_permission);
    assert_eq!(
        inline.descriptor,
        json!({"artifact_root": "/tmp/artifacts", "open": "inline"})
    );
}

#[test]
fn the_page_service_serves_client_page_refs() {
    let plugin = PagePlugin::default();
    let page = bcode_page::fence_page_ref(
        &bcode_page::fence::page_fences("```page id=x\n<p>hello</p>\n```\n")[0],
        &PagePolicy::default(),
    );
    let request = |session: &str| ServePageRequest {
        page: serde_json::to_value(&page).unwrap(),
        session_id: Some(session.to_owned()),
    };
    let config = PluginPageConfig::default();
    let url = plugin.serve_for_client(request("s1"), &config).unwrap().url;
    assert!(url.starts_with("http://127.0.0.1:") && url.ends_with("/pages/x/1/"));
    let other = plugin.serve_for_client(request("s2"), &config).unwrap().url;
    assert_ne!(url, other, "a page belongs to its session");
    plugin.server.shutdown();
}

#[test]
fn pages_the_tool_serves_have_their_components_and_belong_to_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let plugin = PagePlugin::default();
    let config = PluginPageConfig::default();
    artifact_page(&plugin.invoke_tool(
        &invocation(
            PAGE_CREATE,
            json!({"page_id": "a", "html": "<bc-file path=\"a.rs\">a</bc-file>"}),
            dir.path(),
        ),
        &config,
    ));
    let store = PageStore::for_artifact_root(dir.path());
    let record = store.latest(&PageId::new("a").unwrap()).unwrap().unwrap();
    let url = plugin
        .serve_record(&store, dir.path(), &record, &config, Some("s1".to_owned()))
        .unwrap();
    let get = |url: &str| {
        let (authority, path) = url
            .strip_prefix("http://")
            .and_then(|rest| rest.split_once('/'))
            .unwrap();
        let mut stream = std::net::TcpStream::connect(authority).unwrap();
        std::io::Write::write_all(
            &mut stream,
            format!("GET /{path} HTTP/1.1\r\nHost: {authority}\r\n\r\n").as_bytes(),
        )
        .unwrap();
        let mut response = String::new();
        std::io::Read::read_to_string(&mut stream, &mut response).unwrap();
        response
    };
    // The host page frames the page's own document.
    let host_page = get(&url);
    let frame = host_page.split("data-src=\"").nth(1).unwrap();
    let response = get(frame.split('"').next().unwrap());
    assert!(
        response.contains("bcode://open?file=a.rs") && !response.contains("<bc-file"),
        "{response}"
    );
    assert!(plugin.server.take_messages("s1").serving);
    assert!(!plugin.server.take_messages("s2").serving);
    plugin.server.shutdown();
}

#[test]
fn a_stored_place_outside_the_transcript_is_asked_about_and_named() {
    let dir = tempfile::tempdir().unwrap();
    let plugin = PagePlugin::default();
    let config = PluginPageConfig::default();
    let open = json!({"page_id": "report"});
    // Not written yet, and no target: nothing outside may open.
    let unknown = prepare(PAGE_OPEN, open.clone(), &config, dir.path());
    assert!(!unknown.requires_permission);
    for (id, place) in [("report", "browser"), ("inside", "panel")] {
        artifact_page(&plugin.invoke_tool(
            &invocation(
                PAGE_CREATE,
                json!({"page_id": id, "html": "<p>x</p>", "policy": {"open": place}}),
                dir.path(),
            ),
            &config,
        ));
    }
    let refused = plugin.invoke_tool(
        &prepared_invocation(PAGE_OPEN, open.clone(), &unknown),
        &config,
    );
    assert!(
        refused.is_error && refused.output.contains("call page_open again"),
        "{}",
        refused.output
    );
    assert!(!plugin.server.take_messages("s").serving, "nothing opened");

    let descriptor = |preparation: &bcode_plugin_sdk::ToolPolicyPreparation| {
        serde_json::from_value::<PageDescriptor>(preparation.descriptor.clone()).unwrap()
    };
    let browser = prepare(PAGE_OPEN, open.clone(), &config, dir.path());
    assert!(browser.requires_permission);
    assert_eq!(
        browser.operation,
        bcode_plugin_sdk::ToolPolicyOperation::Mutating
    );
    assert_eq!(
        browser.summary.as_deref(),
        Some("Opens page `report` in your browser")
    );
    assert_eq!(descriptor(&browser).open, Some(PageOpen::Browser));

    let as_file = PluginPageConfig {
        browser: Some("file".to_owned()),
        ..PluginPageConfig::default()
    };
    let file = prepare(PAGE_OPEN, open, &as_file, dir.path());
    assert!(file.requires_permission);
    assert_eq!(descriptor(&file).open, Some(PageOpen::File));
    assert!(file.summary.unwrap().starts_with("Exports page `report`"));

    let panel = prepare(PAGE_OPEN, json!({"page_id": "inside"}), &config, dir.path());
    assert!(!panel.requires_permission && panel.summary.is_none());
}

#[test]
fn a_page_opens_where_the_preparation_said() {
    let dir = tempfile::tempdir().unwrap();
    let plugin = PagePlugin::default();
    let config = PluginPageConfig::default();
    let create = |open: &str| json!({"page_id": "a", "html": "<p>x</p>", "policy": {"open": open}});
    artifact_page(&plugin.invoke_tool(
        &invocation(PAGE_CREATE, create("inline"), dir.path()),
        &config,
    ));
    let preparation = prepare(PAGE_OPEN, json!({"page_id": "a"}), &config, dir.path());
    assert!(!preparation.requires_permission);
    // The stored place changes before the call runs.
    std::fs::remove_dir_all(dir.path().join("pages")).unwrap();
    artifact_page(&plugin.invoke_tool(
        &invocation(PAGE_CREATE, create("browser"), dir.path()),
        &config,
    ));
    let opened = plugin.invoke_tool(
        &prepared_invocation(PAGE_OPEN, json!({"page_id": "a"}), &preparation),
        &config,
    );
    assert!(opened.output.contains("Shown inline."), "{}", opened.output);
}

/// Answers from a fixed table and counts requests; never reaches the network.
#[derive(Default)]
struct TableFetcher {
    responses: BTreeMap<String, Vec<u8>>,
    requests: std::sync::Mutex<Vec<String>>,
}

impl Fetcher for TableFetcher {
    fn fetch(
        &self,
        url: &url::Url,
        transport: &Transport,
        max_bytes: u64,
        _timeout: std::time::Duration,
    ) -> Result<bcode_page::resources::Fetched, String> {
        transport.admits(url)?;
        self.requests.lock().unwrap().push(url.to_string());
        let body = self
            .responses
            .get(url.as_str())
            .ok_or_else(|| "the server answered 404 Not Found".to_owned())?;
        if body.len() as u64 > max_bytes {
            return Err(format!("it is larger than {max_bytes} bytes"));
        }
        Ok(bcode_page::resources::Fetched {
            bytes: body.clone(),
            content_type: None,
            url: url.clone(),
        })
    }
}

const CHART: &str = "https://cdn.jsdelivr.net/npm/chart.js@4.4.1/dist/chart.umd.min.js";

fn prepare(
    name: &str,
    arguments: serde_json::Value,
    config: &PluginPageConfig,
    root: &Path,
) -> bcode_plugin_sdk::ToolPolicyPreparation {
    let request = bcode_tool::ToolPreparationRequest {
        invocation: bcode_tool::ToolInvocationDescriptor {
            invocation_id: "c".to_owned(),
            tool_name: name.to_owned(),
            arguments,
        },
        host_context: vec![bcode_tool::ToolHostContextEntry {
            schema: bcode_tool::TOOL_ARTIFACT_CONTEXT_SCHEMA.to_owned(),
            schema_version: bcode_tool::TOOL_ARTIFACT_CONTEXT_SCHEMA_VERSION,
            payload: json!({"root": root}),
        }],
    };
    let definition = tool_definitions()
        .into_iter()
        .find(|definition| definition.name == name)
        .unwrap();
    page_policy_operation(&request, &definition, config).unwrap()
}

fn prepared_invocation(
    name: &str,
    arguments: serde_json::Value,
    preparation: &bcode_plugin_sdk::ToolPolicyPreparation,
) -> ToolInvocationRequest {
    ToolInvocationRequest {
        tool_call_id: format!("call-{name}"),
        name: name.to_owned(),
        arguments,
        preparation_descriptor: preparation.descriptor.clone(),
    }
}

#[test]
fn preparation_asks_for_external_resources_the_source_policy_does_not_decide() {
    let dir = tempfile::tempdir().unwrap();
    let html = format!(
        r#"<script src="{CHART}"></script><img src="https://img.example/a.png"><img src="https://blocked.example/b.png"><img src="http://plain.example/c.png"><img src="local.png">"#
    );
    let config = PluginPageConfig {
        sources: SourcesConfig {
            allow: vec!["img.example".to_owned()],
            ask: Vec::new(),
            deny: vec!["blocked.example".to_owned()],
        },
        ..PluginPageConfig::default()
    };
    let preparation = prepare(PAGE_CREATE, json!({"html": html}), &config, dir.path());
    assert!(preparation.requires_permission);
    assert_eq!(
        preparation.operation,
        bcode_plugin_sdk::ToolPolicyOperation::Web {
            url: Some(CHART.to_owned())
        },
        "only the asked URL is a web operation the approval lists"
    );
    let descriptor: PageDescriptor = serde_json::from_value(preparation.descriptor).unwrap();
    assert_eq!(
        descriptor.fetch,
        ["https://img.example/a.png".to_owned(), CHART.to_owned()]
    );
    assert_eq!(
        descriptor
            .skipped
            .iter()
            .map(|skipped| (skipped.url.as_str(), skipped.reason.as_str()))
            .collect::<Vec<_>>(),
        [
            ("https://blocked.example/b.png", "denied by [page] sources"),
            (
                "http://plain.example/c.png",
                "only https resources are fetched"
            ),
        ]
    );

    let several = prepare(
        PAGE_UPDATE,
        json!({"page_id": "p", "patch": {"element_id": "x", "html": "<div id=x><script src=\"https://a.example/1.js\"></script><script src=\"https://b.example/2.js\"></script></div>"}}),
        &PluginPageConfig::default(),
        dir.path(),
    );
    assert!(matches!(
        several.operation,
        bcode_plugin_sdk::ToolPolicyOperation::Compound { ref operations } if operations.len() == 2
    ));

    let plain = prepare(
        PAGE_CREATE,
        json!({"html": "<p>no resources</p>"}),
        &config,
        dir.path(),
    );
    assert!(!plain.requires_permission);
    assert_eq!(
        plain.operation,
        bcode_plugin_sdk::ToolPolicyOperation::ReadOnly
    );
}

#[test]
fn approved_resources_are_fetched_into_assets_and_failures_reported() {
    let dir = tempfile::tempdir().unwrap();
    let fetcher = Arc::new(TableFetcher {
        responses: BTreeMap::from([(CHART.to_owned(), b"window.Chart=1;".to_vec())]),
        ..TableFetcher::default()
    });
    let plugin = PagePlugin::with_fetcher(fetcher.clone());
    let config = PluginPageConfig {
        sources: SourcesConfig {
            deny: vec!["blocked.example".to_owned()],
            ..SourcesConfig::default()
        },
        ..PluginPageConfig::default()
    };
    let arguments = json!({"page_id": "chart", "html": format!(
        r#"<script src="{CHART}"></script><img src="https://missing.example/x.png" alt="x"><img src="https://blocked.example/b.png" alt="b">"#
    )});
    let preparation = prepare(PAGE_CREATE, arguments.clone(), &config, dir.path());
    let response = plugin.invoke_tool(
        &prepared_invocation(PAGE_CREATE, arguments, &preparation),
        &config,
    );
    let page = artifact_page(&response);
    let html = page.html.clone().unwrap();
    assert!(
        html.contains("<script src=\"ext/"),
        "the rendered page references the fetched library: {html}"
    );
    assert!(!html.contains("cdn.jsdelivr.net"));
    assert_eq!(page.libraries.len(), 1);
    assert!(
        response.output.contains("Fetched 1 external resource"),
        "{}",
        response.output
    );
    assert!(
        response
            .output
            .contains("https://missing.example/x.png: the server answered 404 Not Found"),
        "{}",
        response.output
    );
    assert!(
        response
            .output
            .contains("https://blocked.example/b.png: denied by [page] sources"),
        "{}",
        response.output
    );
    assert_eq!(
        *fetcher.requests.lock().unwrap(),
        [CHART, "https://missing.example/x.png"],
        "denied resources are never requested"
    );

    // The same library in another version of the page is stored once.
    let arguments =
        json!({"page_id": "chart", "html": format!(r#"<p>v2</p><script src="{CHART}"></script>"#)});
    let preparation = prepare(PAGE_UPDATE, arguments.clone(), &config, dir.path());
    let updated = plugin.invoke_tool(
        &prepared_invocation(PAGE_UPDATE, arguments, &preparation),
        &config,
    );
    assert!(!updated.is_error, "{}", updated.output);
    let blobs = std::fs::read_dir(dir.path().join("pages").join("assets"))
        .unwrap()
        .count();
    assert_eq!(blobs, 1, "fetched bytes are stored content-addressed");
    let store = PageStore::for_artifact_root(dir.path());
    let latest = store
        .latest(&PageId::new("chart").unwrap())
        .unwrap()
        .unwrap();
    assert!(
        latest.source.html.contains("src=\"ext/"),
        "{}",
        latest.source.html
    );
}

#[test]
fn unapproved_urls_are_not_fetched_even_when_the_html_changes() {
    let dir = tempfile::tempdir().unwrap();
    let fetcher = Arc::new(TableFetcher::default());
    let plugin = PagePlugin::with_fetcher(fetcher.clone());
    let config = PluginPageConfig::default();
    let preparation = prepare(
        PAGE_CREATE,
        json!({"html": "<p>x</p>"}),
        &config,
        dir.path(),
    );
    // An invocation whose arguments differ from what was prepared fetches nothing new.
    let response = plugin.invoke_tool(
        &prepared_invocation(
            PAGE_CREATE,
            json!({"html": format!(r#"<script src="{CHART}"></script>"#)}),
            &preparation,
        ),
        &config,
    );
    assert!(!response.is_error);
    assert_eq!(*fetcher.requests.lock().unwrap(), Vec::<String>::new());
}

fn artifact(response: &ToolInvocationResponse) -> &bcode_tool::ToolArtifact {
    let Some(ToolInvocationResult::Artifact { artifact }) = &response.result else {
        panic!("artifact expected: {}", response.output);
    };
    artifact
}

#[test]
fn pages_share_a_library_without_fetching_or_asking_again() {
    let dir = tempfile::tempdir().unwrap();
    let library = vec![b';'; 2 * bcode_page::MAX_INLINE_RENDER_BYTES];
    let fetcher = Arc::new(TableFetcher {
        responses: BTreeMap::from([(CHART.to_owned(), library.clone())]),
        ..TableFetcher::default()
    });
    let plugin = PagePlugin::with_fetcher(fetcher.clone());
    let config = PluginPageConfig::default();
    let write = |page_id: &str| {
        let arguments = json!({"page_id": page_id, "html": format!(
            r#"<p>{page_id}</p><script src="{CHART}"></script>"#
        )});
        let preparation = prepare(PAGE_CREATE, arguments.clone(), &config, dir.path());
        let response = plugin.invoke_tool(
            &prepared_invocation(PAGE_CREATE, arguments, &preparation),
            &config,
        );
        (preparation, response)
    };
    let (first_preparation, first) = write("one");
    assert!(first_preparation.requires_permission);
    let (second_preparation, second) = write("two");
    assert!(
        !second_preparation.requires_permission,
        "a stored library reaches no network, so nothing is asked"
    );
    assert_eq!(
        *fetcher.requests.lock().unwrap(),
        [CHART],
        "the second page reuses the stored copy"
    );
    assert!(second.output.contains("Fetched 1 external resource"));
    for response in [&first, &second] {
        let page = artifact_page(response);
        let html = page
            .html
            .as_deref()
            .expect("a large library still renders inline");
        assert!(html.len() < 4096, "the library is not inlined");
        let artifact = artifact(response);
        assert_eq!(
            page.library_artifact.as_deref(),
            Some(artifact.artifact_id.as_str())
        );
        let digest = &page.libraries[0].asset.digest;
        assert_eq!(digest.0, bcode_page::sha256_hex(&library));
        let reference = artifact
            .refs
            .iter()
            .find(|reference| reference.key == bcode_page_models::library_reference_key(digest))
            .expect("the artifact serves the library");
        assert_eq!(
            dir.path().join(reference.storage_uri.as_deref().unwrap()),
            dir.path().join("pages/assets").join(&digest.0)
        );
        assert_eq!(reference.byte_len, Some(library.len() as u64));
    }
    assert_eq!(
        std::fs::read_dir(dir.path().join("pages/assets"))
            .unwrap()
            .count(),
        1
    );
}

#[test]
fn the_library_cap_is_configurable() {
    let dir = tempfile::tempdir().unwrap();
    let fetcher = Arc::new(TableFetcher {
        responses: BTreeMap::from([(CHART.to_owned(), vec![b';'; 2 * 1024 * 1024])]),
        ..TableFetcher::default()
    });
    let plugin = PagePlugin::with_fetcher(fetcher);
    let config = PluginPageConfig {
        limits: LimitsConfig {
            library_mb: Some(1),
        },
        ..PluginPageConfig::default()
    };
    let arguments = json!({"html": format!(r#"<script src="{CHART}"></script>"#)});
    let preparation = prepare(PAGE_CREATE, arguments.clone(), &config, dir.path());
    let response = plugin.invoke_tool(
        &prepared_invocation(PAGE_CREATE, arguments, &preparation),
        &config,
    );
    assert_eq!(artifact_page(&response).libraries.len(), 0);
    assert!(
        response.output.contains("larger than 1048576 bytes"),
        "{}",
        response.output
    );
}

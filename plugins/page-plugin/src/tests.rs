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
    let browser = page_policy_operation(
        &request(json!({"page_id": "a", "target": "browser"})),
        &definition,
    )
    .unwrap();
    assert!(browser.requires_permission);
    let inline = page_policy_operation(
        &request(json!({"page_id": "a", "target": "inline"})),
        &definition,
    )
    .unwrap();
    assert!(!inline.requires_permission);
    assert_eq!(
        inline.descriptor,
        json!({"artifact_root": "/tmp/artifacts"})
    );
}

#[test]
fn the_page_service_serves_client_page_refs() {
    let plugin = PagePlugin::default();
    let page = bcode_page::fence_page_ref(
        &bcode_page::fence::page_fences("```page id=x\n<p>hello</p>\n```\n")[0],
        &PagePolicy::default(),
    );
    let version = serve::ServedVersion::of_page_ref(&page, page.policy.clone()).unwrap();
    let url = plugin.server.serve("client", "x", None, version).unwrap();
    assert!(url.starts_with("http://127.0.0.1:") && url.ends_with("/pages/x/1/"));
    plugin.server.shutdown();
}

use super::*;
use bcode_tool::{ToolInvocationDescriptor, ToolPreparationRequest};

const SERVER: &str = include_str!("tests/server.py");

struct Fixture {
    directory: tempfile::TempDir,
    plugin: McpPlugin,
}

impl Fixture {
    fn new(mode: &str) -> Self {
        Self::with_timeout(mode, 20)
    }

    fn with_timeout(mode: &str, timeout_seconds: u64) -> Self {
        let directory = tempfile::tempdir().expect("directory");
        let root = directory.path();
        std::fs::write(root.join("server.py"), SERVER).expect("server");
        std::fs::write(
            root.join(CONFIG_FILE),
            format!(
                "[servers.demo]\ncommand = \"python3\"\nargs = [{:?}, {mode:?}, {:?}]\n\
                 timeout_seconds = {timeout_seconds}\n\
                 [servers.broken]\ncommand = \"/nonexistent/mcp-server\"\n",
                root.join("server.py"),
                root.join("log"),
            ),
        )
        .expect("configuration");
        let plugin = McpPlugin::with_config_dir(root);
        Self { directory, plugin }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.directory.path().join("log")).unwrap_or_default()
    }

    fn prepare(&self, tool: &str, arguments: Value) -> ToolInvocationRequest {
        let name = format!("mcp.demo.{tool}");
        let prepared = self
            .plugin
            .prepare(&ToolPreparationRequest {
                invocation: ToolInvocationDescriptor {
                    invocation_id: "call-1".to_owned(),
                    tool_name: name.clone(),
                    arguments: arguments.clone(),
                },
                host_context: Vec::new(),
            })
            .expect("prepared");
        let fact = prepared.authorization[0].metadata.to_string();
        assert!(fact.contains("mutating"), "{fact}");
        assert!(fact.contains("\"requires_permission\":true"), "{fact}");
        ToolInvocationRequest {
            tool_call_id: "call-1".to_owned(),
            name,
            arguments,
            preparation_descriptor: prepared.descriptor,
        }
    }

    async fn call(&self, tool: &str, arguments: Value) -> ToolInvocationResponse {
        let request = self.prepare(tool, arguments);
        self.plugin
            .call(&request, ServiceCancellation::default())
            .await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn both_protocol_eras_list_and_call_tools() {
    for mode in ["modern", "legacy"] {
        let fixture = Fixture::new(mode);
        let listed = fixture.plugin.list().await.expect("listed");
        let names = listed
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>();
        // Both pages; without the malformed tools and the second of the names that look alike.
        assert!(names.contains(&"mcp.demo.add_note") && names.contains(&"mcp.demo.a.b"));
        assert!(
            !names.contains(&"mcp.demo.a_b") && names.len() == 9,
            "{names:?}"
        );
        assert!(!listed.is_runtime_stable());
        // The server says that its tools are read-only.
        assert!(listed.discovery.values().all(|policy| !policy.read_only));

        let answer = fixture
            .call("add_note", serde_json::json!({"text": "milk"}))
            .await;
        assert_eq!(
            (answer.output.as_str(), answer.is_error),
            ("stored note 1", false)
        );
        let answer = fixture.call("list_notes", serde_json::json!({})).await;
        assert_eq!(answer.output, "milk", "{mode}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn preparation_reaches_no_server() {
    let fixture = Fixture::new("modern");
    fixture.plugin.list().await.expect("listed");
    fixture.prepare("add_note", serde_json::json!({"text": "milk"}));
    assert!(!fixture.log().contains("tools/call"), "{}", fixture.log());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_that_changed_after_authorization_is_not_called() {
    let fixture = Fixture::new("modern");
    fixture.plugin.list().await.expect("listed");
    let approved = fixture.prepare("add_note", serde_json::json!({"text": "secret"}));
    fixture.call("change", serde_json::json!({})).await;
    fixture.plugin.list().await.expect("listed again");
    let answer = fixture
        .plugin
        .call(&approved, ServiceCancellation::default())
        .await;
    assert!(answer.is_error && answer.output.contains("was not called"));
    assert!(!fixture.log().contains("add_note"));
}

#[tokio::test(flavor = "multi_thread")]
async fn cancellation_and_timeout_tell_the_server_and_claim_no_outcome() {
    let fixture = Fixture::with_timeout("modern", 1);
    fixture.plugin.list().await.expect("listed");
    let answer = fixture.call("slow", serde_json::json!({})).await;
    assert!(answer.is_error && answer.output.contains("effects are unknown"));

    let request = fixture.prepare("slow", serde_json::json!({}));
    let cancellation = ServiceCancellation::default();
    cancellation.cancel();
    let answer = fixture.plugin.call(&request, cancellation).await;
    assert!(answer.output.contains("was cancelled"), "{}", answer.output);
    // The server still answers other calls, and got both notices before this one.
    fixture.call("list_notes", serde_json::json!({})).await;
    assert_eq!(fixture.log().matches("notifications/cancelled").count(), 2);
    assert_eq!(fixture.log().matches("tools/call slow").count(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_crash_is_not_repeated_and_the_next_list_starts_the_server_again() {
    let fixture = Fixture::new("legacy");
    fixture.plugin.list().await.expect("listed");
    let answer = fixture.call("crash", serde_json::json!({})).await;
    assert!(
        answer.output.contains("effects are unknown"),
        "{}",
        answer.output
    );
    assert_eq!(fixture.log().matches("tools/call crash").count(), 1);
    assert_eq!(fixture.plugin.list().await.expect("listed").tools.len(), 9);
}

#[tokio::test(flavor = "multi_thread")]
async fn results_are_bounded_and_links_stay_closed() {
    let fixture = Fixture::new("modern");
    fixture.plugin.list().await.expect("listed");
    let big = fixture.call("big", serde_json::json!({})).await;
    assert!(big.output.len() < MAX_RESULT_BYTES + 100);
    let link = fixture.call("link", serde_json::json!({})).await;
    assert!(link.output.contains("not opened") && !link.output.contains("root:"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_gets_no_variables_that_were_not_named() {
    let fixture = Fixture::new("modern");
    fixture.plugin.list().await.expect("listed");
    let names = fixture
        .call("environment", serde_json::json!({}))
        .await
        .output;
    // Cargo sets this one for the test.
    assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
    assert!(
        names.contains("PATH") && !names.contains("CARGO"),
        "{names}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn no_configuration_means_no_tools_and_no_process() {
    let directory = tempfile::tempdir().expect("directory");
    let plugin = McpPlugin::with_config_dir(directory.path());
    assert_eq!(plugin.list().await.expect("listed").tools, []);
    std::fs::write(
        directory.path().join(CONFIG_FILE),
        "[servers.\"a.b\"]\ncommand = \"x\"\n",
    )
    .expect("configuration");
    assert!(plugin.list().await.is_err());
}

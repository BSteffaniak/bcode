//! Review tools driven through their provider handlers, as the daemon calls them: listed,
//! prepared with the host's workspace context, and invoked with the preparation's descriptor.

use bcode_code_review::testing::fixture::{FixtureSpec, GitFixture};
use bcode_code_review::{CodeReviewConfig, ReviewData, ReviewStore};
use bcode_code_review_models::{
    BindReviewAssistantRequest, GetReviewWorkspaceRequest, ListDraftsRequest,
    REVIEW_ASSISTANT_BINDING_SCHEMA_VERSION, ResolveReviewSourcesRequest, ReviewAssistantBinding,
    ReviewFileHunksRequest, ReviewLineKind, ReviewTarget, ReviewWorkspace,
};
use bcode_plugin_sdk::definition::invocation_services::{HostAnswer, InvocationHost};
use bcode_plugin_sdk::prelude::ServiceResponse;
use bcode_plugin_sdk::{
    InvocationHostPort, NestedCall, PluginConfigContext, ServiceOutcome, read_admission,
};
use bcode_tool::{ToolInvocationResponse, ToolPreparationResponse};
use serde_json::{Value, json};

struct Harness {
    fixture: GitFixture,
    state: tempfile::TempDir,
    plugin: crate::CodeReviewPlugin,
    /// The plugin's `guide` table.
    guide: Option<Value>,
    /// The `read` rules of the agent.
    rules: &'static str,
}

/// Answers which files the call with this operation may read, by the real policy.
struct Rules(
    bcode_agent_policy::AgentConfig,
    bcode_plugin_sdk::ToolPolicyOperation,
    std::path::PathBuf,
);

impl InvocationHost for Rules {
    fn call_service(&self, call: NestedCall) -> HostAnswer<ServiceOutcome> {
        let paths = read_admission::requested(&call).expect("a read admission");
        let readable = bcode_agent_policy::readable_paths(
            &self.0,
            &policy_request(self.1.clone()),
            &self.2,
            &paths,
        );
        let answer = read_admission::answer(paths.len(), Some(readable));
        Box::pin(std::future::ready(answer))
    }
}

fn serving(host: impl InvocationHost + 'static) -> InvocationHostPort {
    InvocationHostPort::serving(
        std::sync::Arc::new(host),
        bcode_plugin_sdk::ServiceCancellation::default(),
    )
}

/// An agent with these read rules.
fn agent(rules: &str) -> bcode_agent_policy::AgentConfig {
    let rules: Value = serde_json::from_str(rules).expect("rules");
    serde_json::from_value(json!({ "permission": { "read": rules } })).expect("agent")
}

/// The operation that a prepared call declares.
fn declared_operation(
    prepared: &ToolPreparationResponse,
    tool: &str,
) -> bcode_plugin_sdk::ToolPolicyOperation {
    bcode_agent_profile::tool_policy_authorization_metadata(&prepared.authorization, tool)
        .expect("facts")
        .operation
}

/// The question about a call with this declared operation.
fn policy_request(
    operation: bcode_plugin_sdk::ToolPolicyOperation,
) -> bcode_agent_profile::EvaluateToolCallRequest {
    bcode_agent_profile::EvaluateToolCallRequest {
        session_id: bcode_session_models::SessionId::new(),
        agent_id: "build".to_owned(),
        client_profile: None,
        tool_name: "code_review.file_content".to_owned(),
        operation,
        aliases: Vec::new(),
        requires_permission: false,
        claimed: false,
        policy_profile: None,
        cwd: None,
        authorized_worktree: None,
        effective_config_toml: None,
    }
}

impl Harness {
    fn new() -> Self {
        Self::with_fixture(GitFixture::generate(FixtureSpec::small()))
    }

    fn with_fixture(fixture: GitFixture) -> Self {
        Self {
            fixture,
            state: tempfile::tempdir().expect("state"),
            plugin: crate::CodeReviewPlugin::default(),
            guide: None,
            rules: "{}",
        }
    }

    fn config(&self) -> Value {
        let mut config = json!({ "state_dir": self.state.path() });
        if let Some(guide) = &self.guide {
            config["guide"] = guide.clone();
        }
        config
    }

    fn store(&self) -> ReviewStore {
        ReviewStore::new(CodeReviewConfig {
            state_dir: Some(self.state.path().to_path_buf()),
            ..CodeReviewConfig::default()
        })
    }

    fn settings(&self) -> PluginConfigContext {
        PluginConfigContext {
            config: self.config(),
            ..PluginConfigContext::default()
        }
    }

    fn prepare(&self, tool: &str, arguments: &Value, session: &str) -> ToolPreparationResponse {
        self.prepare_raw(tool, arguments, session)
            .unwrap_or_else(|response| panic!("{tool}: {:?}", response.error))
    }

    fn prepare_raw(
        &self,
        tool: &str,
        arguments: &Value,
        session: &str,
    ) -> Result<ToolPreparationResponse, ServiceResponse> {
        let request = serde_json::from_value(json!({
            "invocation": {"invocation_id": "call-1", "tool_name": tool, "arguments": arguments},
            "host_context": [{
                "schema": bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA,
                "schema_version": bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA_VERSION,
                "payload": {"working_directory": self.fixture.root(), "workspace_id": session},
            }],
        }))
        .expect("preparation request");
        super::prepare_call(&self.settings(), &request)
    }

    /// Prepare and invoke `tool` as `session` does.
    fn call(&self, tool: &str, arguments: &Value, session: &str) -> ToolInvocationResponse {
        let prepared = self.prepare(tool, arguments, session);
        let host = serving(Rules(
            agent(self.rules),
            declared_operation(&prepared, tool),
            self.fixture.root().to_path_buf(),
        ));
        futures::executor::block_on(self.invoke(tool, arguments, prepared, &host))
    }

    /// Invoke `tool` as it was `prepared`, with `host`.
    async fn invoke(
        &self,
        tool: &str,
        arguments: &Value,
        prepared: ToolPreparationResponse,
        host: &InvocationHostPort,
    ) -> ToolInvocationResponse {
        let invocation = serde_json::from_value(json!({
            "tool_call_id": "call-1",
            "name": tool,
            "arguments": arguments,
            "preparation_descriptor": prepared.descriptor,
        }))
        .expect("invocation request");
        super::invoke_call(
            &self.plugin.data,
            &self.plugin.runtime,
            &self.settings(),
            invocation,
            host,
        )
        .await
    }

    fn ok(&self, tool: &str, arguments: &Value, session: &str) -> String {
        let response = self.call(tool, arguments, session);
        assert!(!response.is_error, "{tool}: {}", response.output);
        response.output
    }

    fn json(&self, tool: &str, arguments: &Value, session: &str) -> Value {
        let output = self.ok(tool, arguments, session);
        serde_json::from_str(&output).unwrap_or_else(|error| panic!("{tool}: {error}: {output}"))
    }

    /// The transient last-commit review the app would show, bound to `session`.
    fn bind(&self, session: &str) -> ReviewWorkspace {
        self.bind_sources(session, false)
    }

    /// The transient last-commit review, with the pull request `o/r#7` among its sources when
    /// `pull_request` (only the last commit is resolved), bound to `session`.
    fn bind_sources(&self, session: &str, pull_request: bool) -> ReviewWorkspace {
        let mut kinds = vec![bcode_code_review_models::ReviewSourceKind::LastCommit];
        if pull_request {
            kinds.push(bcode_code_review_models::ReviewSourceKind::PullRequest {
                provider: "github".to_owned(),
                repository: "o/r".to_owned(),
                number: 7,
            });
        }
        let workspace =
            bcode_code_review::scope::transient_workspace(self.fixture.root(), None, kinds);
        let resolved = ReviewData::default()
            .resolve_sources(&ResolveReviewSourcesRequest {
                browse: bcode_code_review_models::BrowseOptions::default(),
                repo_path: self.fixture.root().display().to_string(),
                sources: workspace.sources[..1].to_vec(),
                provider_resolutions: Vec::new(),
            })
            .expect("resolve");
        self.store()
            .bind_assistant(BindReviewAssistantRequest {
                repo_path: self.fixture.root().to_path_buf(),
                binding: ReviewAssistantBinding {
                    schema_version: REVIEW_ASSISTANT_BINDING_SCHEMA_VERSION,
                    session_id: session.to_owned(),
                    workspace: workspace.clone(),
                    resolved: resolved.sources,
                    stacks: bcode_code_review_models::ReviewAssistantStacks::from_stacks(
                        &resolved.stacks,
                    ),
                    created_at_ms: 0,
                    updated_at_ms: 0,
                    started: None,
                    detached_at_ms: None,
                    guide_grant: None,
                },
            })
            .expect("bind");
        workspace
    }

    /// The first added line of `path` in the last commit.
    fn added_line(&self, path: &str) -> u32 {
        let data = ReviewData::default();
        let resolved = data
            .resolve_sources(&ResolveReviewSourcesRequest {
                browse: bcode_code_review_models::BrowseOptions::default(),
                repo_path: self.fixture.root().display().to_string(),
                sources: ReviewWorkspace::from_target(
                    self.fixture.root(),
                    ReviewTarget::LastCommit,
                )
                .sources,
                provider_resolutions: Vec::new(),
            })
            .expect("resolve");
        let hunks = data
            .file_hunks_get(&ReviewFileHunksRequest {
                repo_path: self.fixture.root().display().to_string(),
                source: resolved.sources[0].clone(),
                path: path.to_owned(),
                old_path: None,
                context_lines: Some(0),
                ignore_whitespace: false,
                max_lines: None,
            })
            .expect("hunks");
        hunks
            .hunks
            .iter()
            .flat_map(|hunk| &hunk.lines)
            .find(|line| line.kind == ReviewLineKind::Added)
            .and_then(|line| line.new_line)
            .expect("an added line")
    }
}

const SESSION: &str = "11111111-2222-4333-8444-555555555555";

#[test]
fn reads_are_read_only_and_changes_ask_for_permission() {
    let harness = Harness::new();
    let list = super::list();
    let names: Vec<&str> = list.tools.iter().map(|tool| tool.name.as_str()).collect();
    for name in [
        "code_review.list_reviews",
        "code_review.find_paths",
        "code_review.summary",
        "code_review.list_files",
        "code_review.file_diff",
        "code_review.file_content",
        "code_review.list_threads",
        "code_review.get_thread",
        "code_review.pull_request",
        "code_review.navigate",
        "code_review.add_comment",
        "code_review.reply",
        "code_review.resolve_thread",
        "code_review.mark_viewed",
        "code_review.suggest_change",
        "code_review.publish",
        "code_review.add_comments",
        "code_review.resolve_threads",
        "code_review.create_review",
        "code_review.update_review",
        "code_review.delete_review",
    ] {
        assert!(names.contains(&name), "{name} is listed");
        let read_only = list.discovery.get(name).expect("discovery").read_only;
        let prepared = harness.prepare(name, &json!({}), SESSION);
        let metadata = &prepared.authorization[0].metadata;
        let expected = match name {
            "code_review.add_comment"
            | "code_review.reply"
            | "code_review.resolve_thread"
            | "code_review.mark_viewed"
            | "code_review.suggest_change"
            | "code_review.add_comments"
            | "code_review.resolve_threads"
            | "code_review.create_review"
            | "code_review.update_review"
            | "code_review.delete_review" => ("mutating", true, "code_review.write"),
            "code_review.publish" => ("mutating", true, "code_review.publish"),
            // It reads GitHub with the user's credentials, so web rules decide it too.
            "code_review.pull_request" => ("compound", false, "code_review.read"),
            _ => ("read_only", false, "code_review.read"),
        };
        assert_eq!(metadata["operation"]["kind"], expected.0, "{name}");
        assert_eq!(metadata["requires_permission"], expected.1, "{name}");
        assert_eq!(metadata["permission_category"], expected.2, "{name}");
        assert_eq!(read_only, !expected.1, "{name}");
        assert_eq!(prepared.descriptor["session_id"], SESSION, "{name}");
    }
}

#[test]
fn the_default_agents_are_offered_every_review_tool_they_may_use() {
    let list = super::list();
    let config = bcode_default_agents_plugin::default_config();
    let active = |agent: &str| {
        bcode_agent_policy::active_tools_for(&bcode_agent_policy::agent_config(&config, agent))
    };
    let (build, plan) = (
        active(bcode_agent_policy::BUILD_AGENT),
        active(bcode_agent_policy::PLAN_AGENT),
    );
    assert!(
        list.tools
            .iter()
            .any(|tool| tool.name == "code_review.get_thread")
    );
    for tool in &list.tools {
        let name = &tool.name;
        assert!(build.contains(name), "build agent is offered {name}");
        let read_only = list.discovery.get(name).expect("discovery").read_only;
        assert_eq!(plan.contains(name), read_only, "plan agent and {name}");
    }
}

#[test]
fn a_bound_session_reads_the_review_it_assists() {
    let harness = Harness::new();
    harness.bind(SESSION);
    let path = GitFixture::modified_path(0);

    let summary = harness.json("code_review.summary", &json!({}), SESSION);
    assert!(
        summary["files"].as_u64().unwrap_or_default() > 0,
        "{summary}"
    );
    assert_eq!(summary["id"], Value::Null, "an unsaved review has no id");

    let files = harness.json("code_review.list_files", &json!({}), SESSION);
    assert!(
        files["files"]
            .as_array()
            .expect("files")
            .iter()
            .any(|file| file["path"] == path.as_str() && file["viewed"] == false),
        "{files}"
    );

    let line = harness.added_line(&path);
    let diff = harness.ok("code_review.file_diff", &json!({"path": path}), SESSION);
    assert!(diff.contains("@@ -"), "{diff}");
    let number = line.to_string();
    assert!(
        diff.lines().any(|row| {
            let mut columns = row.split_whitespace();
            columns.next() == Some(number.as_str())
                && columns.next().is_some_and(|marked| marked.starts_with('+'))
        }),
        "line {line} is numbered as added: {diff}"
    );
    let content = harness.ok(
        "code_review.file_content",
        &json!({"path": path, "start_line": line, "count": 1}),
        SESSION,
    );
    assert!(
        content.contains(&format!("lines {line}-{line}")),
        "{content}"
    );

    let missing = harness.call(
        "code_review.file_diff",
        &json!({"path": "no/such/file.rs"}),
        SESSION,
    );
    assert!(missing.is_error && missing.output.contains("not_found"));

    let unbound = harness.call("code_review.summary", &json!({}), "another-session");
    assert!(
        unbound.is_error && unbound.output.contains("review_not_bound"),
        "{}",
        unbound.output
    );
}

#[test]
fn writes_land_where_the_review_app_reads_them() {
    let harness = Harness::new();
    let workspace = harness.bind(SESSION);
    let path = GitFixture::modified_path(0);
    let line = harness.added_line(&path);

    let written = harness.json(
        "code_review.add_comment",
        &json!({"path": path, "line": line, "body": "Why this value?", "kind": "question"}),
        SESSION,
    );
    let thread_id = written["thread_id"].as_str().expect("thread").to_owned();

    // The app lists annotations under the review's annotation scope.
    let (target, scope) = bcode_code_review::scope::annotation_scope(&workspace);
    let drafts = harness
        .store()
        .list_drafts(&ListDraftsRequest {
            repo_path: harness.fixture.root().display().to_string(),
            target,
            scope: Some(scope),
        })
        .expect("drafts")
        .drafts;
    assert_eq!(drafts.len(), 1);
    let anchor = &drafts[0].anchor;
    assert_eq!(anchor.file_path, path);
    assert_eq!(anchor.new_line, Some(line));
    assert_eq!(anchor.line_kind, ReviewLineKind::Added);
    assert_eq!(anchor.source_id.as_deref(), Some("source-1"));
    assert_eq!(drafts[0].body, "Why this value?");

    harness.ok(
        "code_review.reply",
        &json!({"thread_id": thread_id, "body": "Because of the limit."}),
        SESSION,
    );
    harness.ok(
        "code_review.resolve_thread",
        &json!({"thread_id": thread_id}),
        SESSION,
    );
    let threads = harness.json(
        "code_review.list_threads",
        &json!({"include_resolved": true}),
        SESSION,
    );
    let thread = &threads["threads"][0];
    assert_eq!(thread["resolved"], true, "{threads}");
    assert_eq!(thread["kind"], "question");
    assert_eq!(thread["comments"].as_array().map(Vec::len), Some(2));
    let open = harness.json("code_review.list_threads", &json!({}), SESSION);
    assert_eq!(open["threads"].as_array().map(Vec::len), Some(0));
    assert_eq!(open["omitted"], 1);

    harness.ok(
        "code_review.mark_viewed",
        &json!({"paths": [path]}),
        SESSION,
    );
    let record = harness
        .store()
        .get_workspace(GetReviewWorkspaceRequest {
            repo_path: harness.fixture.root().display().to_string(),
            workspace_id: bcode_code_review::scope::annotation_workspace_id(&workspace),
        })
        .expect("record")
        .workspace
        .expect("viewed record");
    assert!(record.viewed_files.contains(&path));
    let files = harness.json("code_review.list_files", &json!({}), SESSION);
    assert!(
        files["files"]
            .as_array()
            .expect("files")
            .iter()
            .any(|file| file["path"] == path.as_str() && file["viewed"] == true),
        "{files}"
    );

    harness.ok(
        "code_review.suggest_change",
        &json!({"path": path, "line": line, "replacement": "let limit = 10;", "body": "Name it."}),
        SESSION,
    );
    let threads = harness.json("code_review.list_threads", &json!({}), SESSION);
    let suggestion = threads["suggestions"][0]["body"]
        .as_str()
        .expect("suggestion");
    assert!(
        suggestion.contains("```suggestion\nlet limit = 10;\n```"),
        "{suggestion}"
    );

    let navigated = harness.ok(
        "code_review.navigate",
        &json!({"path": path, "line": line}),
        SESSION,
    );
    assert!(navigated.contains(&format!("{path}:{line}")), "{navigated}");
    let bad_line = harness.call(
        "code_review.add_comment",
        &json!({"path": path, "line": 0, "body": "x"}),
        SESSION,
    );
    assert!(bad_line.is_error && bad_line.output.contains("invalid_arguments"));
}

#[test]
fn publishing_previews_unless_asked_to_submit() {
    let harness = Harness::new();
    harness.bind(SESSION);
    harness.ok(
        "code_review.add_comment",
        &json!({"body": "Looks good overall."}),
        SESSION,
    );
    let preview = harness.ok("code_review.publish", &json!({}), SESSION);
    assert!(preview.contains("Looks good overall."), "{preview}");
    harness.ok(
        "code_review.publish",
        &json!({"publisher": "markdown_file", "submit": true, "output_path": "exports/review.md"}),
        SESSION,
    );
    let output = harness.fixture.root().join("exports/review.md");
    let written = std::fs::read_to_string(&output).expect("published file");
    assert!(written.contains("Looks good overall."), "{written}");
}

#[test]
fn publishing_writes_only_inside_the_working_directory_and_declares_the_file() {
    let harness = Harness::new();
    let declared = harness.fixture.root().join("exports/review.md");
    // The same place declares the same path, so a write rule for it applies to every spelling.
    for output_path in [
        "exports/review.md",
        "./exports/review.md",
        "exports/.//review.md",
    ] {
        let prepared = harness.prepare(
            "code_review.publish",
            &json!({"publisher": "markdown_file", "submit": true, "output_path": output_path}),
            SESSION,
        );
        let operation = &prepared.authorization[0].metadata["operation"];
        assert_eq!(
            operation["operations"][1]["paths"],
            json!([declared]),
            "{operation}"
        );
    }
    let read = harness.fixture.root().join("src/a.rs");
    for path in ["src/a.rs", "./src/a.rs", "src/.//a.rs"] {
        for tool in ["code_review.file_diff", "code_review.file_content"] {
            let prepared = harness.prepare(tool, &json!({"path": path}), SESSION);
            let operation = prepared.authorization[0].metadata["operation"].to_string();
            assert!(
                operation.contains(&json!(read).to_string()),
                "{tool} {path}: {operation}"
            );
        }
    }
    let outside = harness.state.path().join("review.md");
    for output_path in [
        outside.display().to_string(),
        "../review.md".to_owned(),
        "exports/../../review.md".to_owned(),
    ] {
        let response = harness.prepare_raw(
            "code_review.publish",
            &json!({"publisher": "markdown_file", "submit": true, "output_path": output_path}),
            SESSION,
        );
        assert!(response.is_err(), "{output_path} is refused");
    }
    assert!(!outside.exists());
}

#[test]
fn publishing_without_a_path_declares_the_default_file_it_writes() {
    let harness = Harness::new();
    let submit = json!({"publisher": "json_file", "submit": true});
    assert!(
        harness
            .prepare_raw("code_review.publish", &submit, SESSION)
            .is_err(),
        "a session without a review has no file to declare"
    );
    harness.bind(SESSION);
    let preview = harness.prepare("code_review.publish", &json!({}), SESSION);
    assert_eq!(
        preview.authorization[0].metadata["operation"]["kind"], "mutating",
        "a preview writes no file"
    );
    let reviews = harness.fixture.root().join(".bcode/reviews");
    for (publisher, extension) in [
        ("local_markdown", "md"),
        ("markdown_file", "md"),
        ("json_file", "json"),
    ] {
        let submit = json!({"publisher": publisher, "submit": true});
        let prepared = harness.prepare("code_review.publish", &submit, SESSION);
        let operations = &prepared.authorization[0].metadata["operation"]["operations"];
        let declared = std::path::PathBuf::from(
            operations[1]["paths"][0]
                .as_str()
                .unwrap_or_else(|| panic!("a declared write: {operations}")),
        );
        assert_eq!(declared.parent(), Some(reviews.as_path()));
        assert_eq!(
            declared.extension().and_then(std::ffi::OsStr::to_str),
            Some(extension)
        );
        assert!(!declared.exists());
        harness.ok("code_review.publish", &submit, SESSION);
        assert!(declared.is_file(), "the declared file is the one written");
        std::fs::remove_file(&declared).expect("remove");
    }
}

#[cfg(unix)]
#[test]
fn publishing_refuses_links() {
    use std::os::unix::fs::symlink;
    let harness = Harness::new();
    harness.bind(SESSION);
    let root = harness.fixture.root();
    let outside = tempfile::tempdir().expect("outside");
    std::fs::create_dir_all(root.join("kept")).expect("directory");
    symlink(outside.path(), root.join("out")).expect("link");
    symlink(outside.path().join("new.md"), root.join("file.md")).expect("link");
    symlink("kept", root.join("within")).expect("link");
    symlink(outside.path(), root.join(".bcode")).expect("link");
    for publisher in ["local_markdown", "markdown_file", "json_file"] {
        for path in ["out/a.md", "file.md", "within/a.md", ""] {
            let response = harness.call(
                "code_review.publish",
                &json!({"publisher": publisher, "submit": true, "output_path": path}),
                SESSION,
            );
            assert!(response.is_error, "{publisher} {path}: {}", response.output);
        }
    }
    for directory in [outside.path(), &root.join("kept")] {
        assert_eq!(std::fs::read_dir(directory).expect("list").count(), 0);
    }
}

#[test]
fn file_reads_declare_the_file_so_read_rules_apply() {
    let harness = Harness::new();
    for tool in ["code_review.file_diff", "code_review.file_content"] {
        let prepared = harness.prepare(tool, &json!({"path": "src/.env"}), SESSION);
        let operation = &prepared.authorization[0].metadata["operation"];
        let declared = harness
            .fixture
            .root()
            .join("src/.env")
            .display()
            .to_string();
        assert!(
            operation.to_string().contains(&declared),
            "{tool}: {operation}"
        );
        let escaping = harness.prepare_raw(tool, &json!({"path": "../secret"}), SESSION);
        assert!(
            escaping.is_err(),
            "{tool} refuses paths outside the repository"
        );
    }
}

/// However a path is written, a rule for the file that the tool reads decides.
#[test]
fn a_denied_file_is_denied_under_every_spelling_that_the_tools_read() {
    use bcode_agent_profile::AgentDecision;

    let harness = Harness::new();
    let agent = agent(r#"{"**": "allow", "**/.env": "deny"}"#);
    for tool in [
        "code_review.file_diff",
        "code_review.file_content",
        "code_review.diff_hunks",
        "code_review.related_files",
    ] {
        for (path, expected) in [
            (".env", AgentDecision::Deny),
            (" .env", AgentDecision::Deny),
            ("./.env\n", AgentDecision::Deny),
            (" ././src/.env ", AgentDecision::Deny),
            (" src/lib.rs", AgentDecision::Allow),
        ] {
            let prepared = harness.prepare(tool, &json!({ "path": path }), SESSION);
            let facts = bcode_agent_profile::tool_policy_authorization_metadata(
                &prepared.authorization,
                tool,
            )
            .expect("facts");
            let request = policy_request(facts.operation);
            let evaluation =
                bcode_agent_policy::evaluate_tool_call(&agent, &request, harness.fixture.root());
            assert_eq!(evaluation.response.decision, expected, "{tool} {path:?}");
        }
    }
}

/// A renamed file has two names. The call names one, and the rules are asked about the other.
#[test]
fn the_other_name_of_a_renamed_file_is_read_only_when_the_rules_allow_it() {
    let mut harness = Harness::new();
    harness.bind(SESSION);
    let (old, new) = GitFixture::renamed_paths(0);
    let reads = [
        (
            "code_review.file_content",
            json!({"path": new, "side": "old"}),
        ),
        (
            "code_review.file_content",
            json!({"path": old, "side": "new"}),
        ),
        ("code_review.file_diff", json!({"path": new})),
        ("code_review.file_diff", json!({"path": old})),
        ("code_review.diff_hunks", json!({"path": new})),
    ];
    harness.rules = r#"{"**": "allow"}"#;
    for (tool, arguments) in &reads {
        harness.ok(tool, arguments, SESSION);
    }
    harness.rules = r#"{"**": "allow", "**/old/**": "deny", "**/moved/**": "deny"}"#;
    for (tool, arguments) in &reads {
        let response = harness.call(tool, arguments, SESSION);
        assert!(
            response.is_error && response.output.contains("not_readable"),
            "{tool} {arguments}: {}",
            response.output
        );
    }
    // A call that reads the allowed side only is not refused for the other.
    harness.rules = r#"{"**": "allow", "**/old/**": "deny"}"#;
    harness.ok(
        "code_review.file_content",
        &json!({"path": new, "side": "new"}),
        SESSION,
    );
}

/// The review of the last commit of the repository at `directory`, made by the session.
fn review_of(harness: &Harness, directory: &std::path::Path) -> String {
    let arguments = json!({"sources": [{"kind": "last_commit"}], "directory": directory});
    let review = created(harness, &arguments);
    review["id"].as_str().expect("id").to_owned()
}

/// A review of another repository, or of a linked worktree, reads the files there. So the rules
/// for that place decide, whether they deny a file or ask about it.
#[test]
fn a_review_of_another_repository_or_worktree_is_judged_by_the_paths_there() {
    use bcode_agent_profile::AgentDecision::{Allow, Ask, Deny};

    let mut harness = Harness::new();
    harness.bind(SESSION);
    let other = GitFixture::generate(FixtureSpec::small());
    let places = tempfile::tempdir().expect("directory");
    let worktree = places
        .path()
        .canonicalize()
        .expect("root")
        .join("private-tree");
    let worktree_name = worktree.to_str().expect("a path");
    harness
        .fixture
        .run(&["worktree", "add", "-q", "--detach", worktree_name]);
    for root in [other.root(), worktree.as_path()] {
        let review = review_of(&harness, root);
        let path = GitFixture::modified_path(0);
        let head =
            harness
                .fixture
                .git(&["-C", root.to_str().expect("a path"), "rev-parse", "HEAD"]);
        let reads = [
            (
                "code_review.file_content",
                json!({"path": path, "review": review}),
            ),
            (
                "code_review.file_content",
                json!({"path": path, "review": review, "revision": head.trim()}),
            ),
            (
                "code_review.file_diff",
                json!({"path": path, "review": review}),
            ),
            (
                "code_review.diff_hunks",
                json!({"path": path, "review": review}),
            ),
        ];
        let below = format!("{}/**", root.display());
        for action in ["allow", "ask", "deny"] {
            let rules = json!({"**": "allow", below.as_str(): action}).to_string();
            let rules: &'static str = Box::leak(rules.into_boxed_str());
            harness.rules = rules;
            for (tool, arguments) in &reads {
                let prepared = harness.prepare(tool, arguments, SESSION);
                let judged = bcode_agent_policy::evaluate_tool_call(
                    &agent(rules),
                    &policy_request(declared_operation(&prepared, tool)),
                    harness.fixture.root(),
                );
                let expected = match action {
                    "allow" => Allow,
                    "ask" => Ask,
                    _ => Deny,
                };
                assert_eq!(judged.response.decision, expected, "{tool} {arguments}");
                // The tool itself reads what was allowed or approved, and nothing else.
                let response = harness.call(tool, arguments, SESSION);
                assert_eq!(
                    response.is_error,
                    action == "deny",
                    "{tool} {arguments}: {}",
                    response.output
                );
                if action == "deny" {
                    assert!(
                        response.output.contains("not_readable"),
                        "{}",
                        response.output
                    );
                }
            }
        }
    }
}

/// The review can change between the question about the call and the call itself.
#[test]
fn a_file_is_judged_by_the_repository_that_it_is_read_from() {
    let harness = Harness::new();
    harness.bind(SESSION);
    let other = GitFixture::generate(FixtureSpec::small());
    let review = review_of(&harness, other.root());
    let path = GitFixture::modified_path(0);
    let rules = json!({"**": "allow", format!("{}/**", other.root().display()): "deny"});
    let prepared = harness.prepare(
        "code_review.file_content",
        &json!({ "path": path }),
        SESSION,
    );
    let host = serving(Rules(
        agent(&rules.to_string()),
        declared_operation(&prepared, "code_review.file_content"),
        harness.fixture.root().to_path_buf(),
    ));
    let response = futures::executor::block_on(harness.invoke(
        "code_review.file_content",
        &json!({"path": path, "review": review}),
        prepared,
        &host,
    ));
    assert!(
        response.is_error && response.output.contains("not_readable"),
        "{}",
        response.output
    );
}

/// `src/limit.rs`, which the last commit changes, and files that use it in `src` and `secret`.
fn limit_repository() -> GitFixture {
    let fixture = GitFixture::empty();
    for (path, text) in [
        ("src/limit.rs", "pub fn limit() {}\n"),
        ("src/open.rs", "use crate::limit;\n"),
        ("secret/one.rs", "use crate::limit;\nfn limit() {}\n"),
        ("secret/two.rs", "use crate::limit;\n"),
    ] {
        let path = fixture.root().join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
        std::fs::write(path, text).expect("file");
    }
    fixture.run(&["add", "."]);
    fixture.run(&["commit", "-q", "-m", "first"]);
    std::fs::write(
        fixture.root().join("src/limit.rs"),
        "pub fn limit() {}\n// more\n",
    )
    .expect("file");
    fixture.run(&["commit", "-q", "-am", "second"]);
    fixture
}

/// What a search finds in files that the rules do not let the call read is only counted.
#[test]
fn files_that_may_not_be_read_are_left_out_of_what_is_found_and_counted() {
    let mut harness = Harness::with_fixture(limit_repository());
    harness.bind(SESSION);
    let search = json!({"query": "limit"});
    let related = json!({"path": "src/limit.rs"});
    let check = json!({"citations": [{
        "path": "src/open.rs", "start_line": 1, "end_line": 1,
        "quote": "nothing like this is written there", "symbol": "limit",
    }]});
    let calls = [
        ("code_review.search_code", &search),
        ("code_review.related_files", &related),
        ("code_review.guide.check", &check),
    ];
    harness.rules = r#"{"**": "allow"}"#;
    for (tool, arguments) in calls {
        let output = harness.ok(tool, arguments, SESSION);
        assert!(output.contains("secret/one.rs"), "{tool}: {output}");
        assert!(!output.contains("not_readable"), "{tool}: {output}");
    }
    harness.rules = r#"{"**": "allow", "**/secret/**": "deny"}"#;
    for ((tool, arguments), left_out) in calls.into_iter().zip([2, 2, 1]) {
        let output = harness.ok(tool, arguments, SESSION);
        assert!(!output.contains("secret"), "{tool}: {output}");
        assert!(
            output
                .replace(' ', "")
                .contains(&format!("\"not_readable\":{left_out}")),
            "{tool}: {output}"
        );
        assert!(
            output.contains("src/limit.rs"),
            "{tool} keeps the rest: {output}"
        );
    }
    // The text of a cited file is not given either.
    harness.rules = r#"{"**": "allow", "**/open.rs": "deny"}"#;
    let output = harness.ok("code_review.guide.check", &check, SESSION);
    assert!(
        output.contains(bcode_code_review_models::GUIDE_CITE_UNREADABLE)
            && !output.contains("use crate"),
        "{output}"
    );
}

/// A host that says of no call which files it may read.
struct Failing;

impl InvocationHost for Failing {
    fn call_service(&self, _call: NestedCall) -> HostAnswer<ServiceOutcome> {
        Box::pin(std::future::ready(ServiceOutcome::failed(
            "policy_unavailable",
            "the rules are gone",
        )))
    }
}

#[test]
fn a_host_that_fails_lets_a_waiting_tool_read_nothing() {
    let harness = Harness::with_fixture(limit_repository());
    harness.bind(SESSION);
    let path = "src/limit.rs";
    for (tool, arguments) in [
        ("code_review.file_content", json!({ "path": path })),
        ("code_review.search_code", json!({"query": "limit"})),
        ("code_review.related_files", json!({ "path": path })),
    ] {
        let prepared = harness.prepare(tool, &arguments, SESSION);
        let response = futures::executor::block_on(harness.invoke(
            tool,
            &arguments,
            prepared,
            &serving(Failing),
        ));
        assert!(
            response.is_error
                && response.output.contains("the rules are gone")
                && response.output.contains("not_readable"),
            "{tool}: {}",
            response.output
        );
    }
}

/// A host that never answers, and tells when it was asked.
struct Silent(std::sync::mpsc::Sender<()>);

impl InvocationHost for Silent {
    fn call_service(&self, _call: NestedCall) -> HostAnswer<ServiceOutcome> {
        let _ = self.0.send(());
        Box::pin(std::future::pending())
    }
}

#[test]
fn a_tool_that_waits_for_an_answer_ends_when_its_call_is_dropped() {
    use std::time::{Duration, Instant};

    let harness = Harness::new();
    harness.bind(SESSION);
    let arguments = json!({"path": GitFixture::modified_path(0)});
    let prepared = harness.prepare("code_review.file_content", &arguments, SESSION);
    let (asked, was_asked) = std::sync::mpsc::channel();
    let host = serving(Silent(asked));
    let idle = std::sync::Arc::strong_count(&harness.plugin.data);
    let mut call =
        Box::pin(harness.invoke("code_review.file_content", &arguments, prepared, &host));
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    let deadline = Instant::now() + Duration::from_secs(30);
    while was_asked.try_recv().is_err() {
        assert!(call.as_mut().poll(&mut context).is_pending());
        assert!(Instant::now() < deadline, "the tool did not ask");
        std::thread::sleep(Duration::from_millis(5));
    }
    // The running tool holds the review data.
    assert!(std::sync::Arc::strong_count(&harness.plugin.data) > idle);
    drop(call);
    while std::sync::Arc::strong_count(&harness.plugin.data) > idle {
        assert!(Instant::now() < deadline, "the tool still waits");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(was_asked.try_recv().is_err(), "it asked for nothing more");
}

/// The pull request threads the review app read, as the snapshot it keeps holds them: an
/// outdated thread written on a file the review no longer changes, a resolved one, and a
/// resolved one shown in another file, each with `replies` replies.
fn pull_snapshot(replies: usize) -> bcode_code_review_models::ReviewConversationSnapshot {
    use bcode_code_review_models::{
        DiffSide, Participant, ParticipantKind, PullThreadRecord, RemoteAnchor, RemoteComment,
        RemoteThread, ReviewConversationSnapshot, ThreadPlacement, pull_thread_ref,
    };
    let comment = |index: usize, login: &str, body: String| RemoteComment {
        id: format!("C{index}"),
        author: Participant {
            login: login.to_owned(),
            name: None,
            kind: ParticipantKind::User,
            url: None,
            is_viewer: false,
        },
        body,
        created_at_ms: Some(1_000 + u64::try_from(index).unwrap_or_default()),
        updated_at_ms: None,
        url: Some(format!("https://github.com/o/r/pull/7#discussion_r{index}")),
        review_id: None,
    };
    let mut comments = vec![comment(
        0,
        "kevin",
        "This retry loop never backs off.".to_owned(),
    )];
    comments.extend((1..=replies).map(|index| comment(index, "ana", format!("reply {index}"))));
    let outdated = PullThreadRecord {
        id: pull_thread_ref("o/r", 7, "PRRT_1"),
        provider: "github".to_owned(),
        provider_label: "GitHub".to_owned(),
        repository: "o/r".to_owned(),
        number: 7,
        location: "the review".to_owned(),
        placement: ThreadPlacement::OnLayer,
        thread: RemoteThread {
            id: "PRRT_1".to_owned(),
            anchor: RemoteAnchor {
                path: "src/retry.rs".to_owned(),
                side: DiffSide::New,
                original_line: Some(14),
                original_start_line: Some(12),
                original_commit_oid: Some("0ld".to_owned()),
                diff_hunk: Some("@@ -10,3 +10,6 @@ fn send()\n+loop {\n+    send()?;".to_owned()),
                ..RemoteAnchor::default()
            },
            resolved: false,
            outdated: true,
            can_reply: true,
            can_resolve: true,
            comments,
        },
    };
    let mut resolved = outdated.clone();
    resolved.id = pull_thread_ref("o/r", 7, "PRRT_2");
    resolved.thread.id = "PRRT_2".to_owned();
    resolved.thread.resolved = true;
    resolved.thread.outdated = false;
    resolved.thread.anchor.path = "README.md".to_owned();
    resolved.location = "README.md".to_owned();
    let mut moved = resolved.clone();
    moved.id = pull_thread_ref("o/r", 7, "PRRT_3");
    moved.thread.id = "PRRT_3".to_owned();
    moved.thread.anchor.path = "src/old_name.rs".to_owned();
    moved.location = "src/shown.rs:3".to_owned();
    moved.placement = ThreadPlacement::Moved;
    ReviewConversationSnapshot {
        threads: vec![outdated, resolved, moved],
        omitted: 0,
        read_at_ms: 42,
    }
}

#[test]
fn pull_request_threads_are_listed_and_read_from_the_apps_snapshot() {
    let harness = Harness::new();
    let workspace = harness.bind_sources(SESSION, true);

    // Before the app read the pull request threads, there are none, and the listing says why.
    let listed = harness.json("code_review.list_threads", &json!({}), SESSION);
    assert_eq!(listed["pull_request_threads"]["total"], 0, "{listed}");
    assert!(
        listed["pull_request_threads"]["note"]
            .as_str()
            .is_some_and(|note| note.contains("has not read")),
        "{listed}"
    );
    let unread = harness.call(
        "code_review.get_thread",
        &json!({"thread_id": "o/r#7:PRRT_1"}),
        SESSION,
    );
    assert!(
        unread.is_error && unread.output.contains("has not read"),
        "{}",
        unread.output
    );

    harness.save_snapshot(&workspace, pull_snapshot(6));

    let listed = harness.json("code_review.list_threads", &json!({}), SESSION);
    let page = &listed["pull_request_threads"];
    assert_eq!(page["total"], 1, "resolved ones are left out: {listed}");
    assert_eq!(page["omitted_resolved"], 2);
    assert_eq!(page["read_at_ms"], 42);
    let thread = &page["threads"][0];
    assert_eq!(thread["thread_id"], "o/r#7:PRRT_1");
    assert_eq!(thread["origin"], "pull_request");
    assert_eq!(thread["pull_request"], "o/r#7");
    assert_eq!(thread["outdated"], true);
    assert_eq!(thread["placement"], "on_layer");
    assert_eq!(thread["written_on"]["path"], "src/retry.rs");
    assert_eq!(thread["written_on"]["original_lines"], "12-14");
    assert_eq!(thread["written_on"]["commit"], "0ld");
    assert_eq!(thread["authors"], json!(["kevin", "ana"]));
    // A listing shows the first comment and the latest ones, and says what it left out.
    let bodies: Vec<&str> = thread["comments"]
        .as_array()
        .expect("comments")
        .iter()
        .filter_map(|comment| comment["body"].as_str())
        .collect();
    assert_eq!(
        bodies,
        [
            "This retry loop never backs off.",
            "reply 4",
            "reply 5",
            "reply 6"
        ]
    );
    assert_eq!(thread["comments_omitted"], 3);
    assert!(
        thread.get("diff_hunk").is_none(),
        "hunks only in full reads"
    );

    let all = harness.json(
        "code_review.list_threads",
        &json!({"include_resolved": true, "limit": 1}),
        SESSION,
    );
    let page = &all["pull_request_threads"];
    assert_eq!(
        (page["total"].as_u64(), page["next_offset"].as_u64()),
        (Some(3), Some(1))
    );
    let second = harness.json(
        "code_review.list_threads",
        &json!({"include_resolved": true, "limit": 1, "offset": 1}),
        SESSION,
    );
    assert_eq!(
        second["pull_request_threads"]["threads"][0]["thread_id"],
        "o/r#7:PRRT_2"
    );
    assert_eq!(second["pull_request_threads"]["next_offset"], 2);
    let on_file = harness.json(
        "code_review.list_threads",
        &json!({"include_resolved": true, "path": "README.md"}),
        SESSION,
    );
    assert_eq!(on_file["pull_request_threads"]["total"], 1, "{on_file}");

    let full = harness.json(
        "code_review.get_thread",
        &json!({"thread_id": "o/r#7:PRRT_1"}),
        SESSION,
    );
    assert_eq!(full["comments"].as_array().map(Vec::len), Some(7), "{full}");
    assert_eq!(full["comments"][6]["body"], "reply 6");
    assert!(
        full["diff_hunk"]
            .as_str()
            .is_some_and(|hunk| hunk.ends_with("+    send()?;")),
        "{full}"
    );
    assert_eq!(full["url"], "https://github.com/o/r/pull/7#discussion_r0");
}

impl Harness {
    /// Keep `snapshot` as the review app would for the review bound with `workspace`.
    fn save_snapshot(
        &self,
        workspace: &ReviewWorkspace,
        snapshot: bcode_code_review_models::ReviewConversationSnapshot,
    ) {
        let (target, scope) = bcode_code_review::scope::annotation_scope(workspace);
        self.store()
            .save_conversation(bcode_code_review_models::SaveReviewConversationRequest {
                repo_path: self.fixture.root().display().to_string(),
                target,
                scope: Some(scope),
                snapshot,
            })
            .expect("save");
    }
}

#[test]
fn listing_pull_request_threads_by_path_matches_the_whole_file() {
    let harness = Harness::new();
    let workspace = harness.bind_sources(SESSION, true);
    harness.save_snapshot(&workspace, pull_snapshot(1));
    // By where it was written or where the review shows it.
    for (path, total) in [
        ("README", 0),
        ("README.md.orig", 0),
        ("src/retry", 0),
        ("src/retry.rs", 1),
        ("src/shown", 0),
        ("src/shown.rs", 1),
    ] {
        let listed = harness.json(
            "code_review.list_threads",
            &json!({"include_resolved": true, "path": path}),
            SESSION,
        );
        assert_eq!(
            listed["pull_request_threads"]["total"], total,
            "{path}: {listed}"
        );
    }
}

#[test]
fn a_large_listing_is_shortened_to_whole_pages_that_continue() {
    let harness = Harness::new();
    let workspace = harness.bind_sources(SESSION, true);
    let mut snapshot = pull_snapshot(5);
    let template = snapshot.threads[0].clone();
    snapshot.threads = (0..90)
        .map(|index| {
            let mut record = template.clone();
            record.thread.id = format!("PRRT_{index}");
            record.id = bcode_code_review_models::pull_thread_ref("o/r", 7, &record.thread.id);
            for comment in &mut record.thread.comments {
                comment.body = format!("{index} {}", "\"quoted\" ".repeat(200));
            }
            record
        })
        .collect();
    harness.save_snapshot(&workspace, snapshot);

    let mut seen = Vec::new();
    let mut offset = 0;
    loop {
        let output = harness.ok(
            "code_review.list_threads",
            &json!({"limit": 100, "offset": offset}),
            SESSION,
        );
        assert!(
            output.len() <= bcode_code_review::assistant::MAX_THREADS_OUTPUT_BYTES,
            "{}",
            output.len()
        );
        let listed: Value = serde_json::from_str(&output).expect("whole JSON");
        let page = &listed["pull_request_threads"];
        assert_eq!(page["total"], 90);
        assert_eq!(page["read_at_ms"], 42);
        let threads = page["threads"].as_array().expect("threads");
        assert!(!threads.is_empty(), "every page shows a thread");
        seen.extend(
            threads
                .iter()
                .filter_map(|thread| thread["thread_id"].as_str().map(str::to_owned)),
        );
        match page["next_offset"].as_u64() {
            Some(next) => offset = usize::try_from(next).expect("offset"),
            None => break,
        }
    }
    assert!(offset > 0, "the listing was shortened to pages");
    let expected: Vec<String> = (0..90).map(|index| format!("o/r#7:PRRT_{index}")).collect();
    assert_eq!(seen, expected, "every thread once, in order");
}

#[test]
fn a_long_thread_keeps_its_hunk_and_its_first_and_latest_comments() {
    let harness = Harness::new();
    let workspace = harness.bind_sources(SESSION, true);
    let mut snapshot = pull_snapshot(20);
    let record = &mut snapshot.threads[0];
    for (index, comment) in record.thread.comments.iter_mut().enumerate() {
        comment.body = format!("comment {index} {}", "y".repeat(8 * 1024));
    }
    let hunk: Vec<String> = (0..2_000).map(|line| format!("+line {line}")).collect();
    record.thread.anchor.diff_hunk = Some(hunk.join("\n"));
    harness.save_snapshot(&workspace, snapshot);

    let output = harness.ok(
        "code_review.get_thread",
        &json!({"thread_id": "o/r#7:PRRT_1"}),
        SESSION,
    );
    assert!(
        output.len() <= bcode_code_review::assistant::MAX_THREADS_OUTPUT_BYTES,
        "{}",
        output.len()
    );
    let full: Value = serde_json::from_str(&output).expect("whole JSON");
    let hunk = full["diff_hunk"].as_str().expect("the hunk is kept");
    assert!(
        hunk.starts_with(bcode_code_review::assistant::fit::HUNK_CUT),
        "{hunk:.80}"
    );
    assert!(hunk.ends_with("+line 1999"), "the commented end is kept");
    let comments = full["comments"].as_array().expect("comments");
    let first = comments
        .first()
        .and_then(|comment| comment["body"].as_str());
    let latest = comments.last().and_then(|comment| comment["body"].as_str());
    assert!(first.is_some_and(|body| body.starts_with("comment 0 ")));
    assert!(latest.is_some_and(|body| body.starts_with("comment 20 ")));
    let omitted = full["comments_omitted"].as_u64().expect("omitted counted");
    assert_eq!(
        usize::try_from(omitted).expect("count") + comments.len(),
        21,
        "{omitted} left out"
    );
}

#[test]
fn a_review_without_pull_requests_shows_no_pull_request_threads() {
    let harness = Harness::new();
    let with_pull = harness.bind_sources(SESSION, true);
    harness.save_snapshot(&with_pull, pull_snapshot(1));
    let summary = harness.json("code_review.summary", &json!({}), SESSION);
    assert_eq!(summary["pull_request_threads"], 3, "{summary}");

    // A snapshot left for a review that no longer has pull request sources is not shown.
    let without = harness.bind(SESSION);
    harness.save_snapshot(&without, pull_snapshot(1));
    let listed = harness.json("code_review.list_threads", &json!({}), SESSION);
    let page = &listed["pull_request_threads"];
    assert_eq!(page["total"], 0, "{listed}");
    assert!(page.get("note").is_none(), "{listed}");
    let summary = harness.json("code_review.summary", &json!({}), SESSION);
    assert_eq!(summary["pull_request_threads"], 0, "{summary}");
    let read = harness.call(
        "code_review.get_thread",
        &json!({"thread_id": "o/r#7:PRRT_1"}),
        SESSION,
    );
    assert!(
        read.is_error && read.output.contains("no pull requests"),
        "{}",
        read.output
    );
}

#[test]
fn pull_request_threads_are_not_replied_to_or_resolved_by_the_tools() {
    let harness = Harness::new();
    harness.bind(SESSION);
    for (tool, arguments) in [
        (
            "code_review.reply",
            json!({"thread_id": "o/r#7:PRRT_1", "body": "Fixed."}),
        ),
        (
            "code_review.resolve_thread",
            json!({"thread_id": "o/r#7:PRRT_1"}),
        ),
    ] {
        // The write still asks first like any other.
        let prepared = harness.prepare(tool, &arguments, SESSION);
        assert_eq!(
            prepared.authorization[0].metadata["requires_permission"], true,
            "{tool}"
        );
        let response = harness.call(tool, &arguments, SESSION);
        assert!(response.is_error, "{tool}");
        assert!(
            response.output.contains("pull request thread")
                && response.output.contains("local threads only"),
            "{tool}: {}",
            response.output
        );
    }
}

#[test]
fn a_detached_session_must_name_its_review() {
    let harness = Harness::new();
    let workspace = harness.bind(SESSION);
    let mut binding = harness
        .store()
        .assistant_binding(&bcode_code_review_models::GetReviewAssistantRequest {
            repo_path: harness.fixture.root().to_path_buf(),
            lookup: bcode_code_review_models::ReviewAssistantLookup::Session {
                session_id: SESSION.to_owned(),
            },
        })
        .expect("binding")
        .binding
        .expect("bound");
    binding.detached_at_ms = Some(1);
    harness
        .store()
        .bind_assistant(BindReviewAssistantRequest {
            repo_path: std::path::PathBuf::from(workspace.repo_root),
            binding,
        })
        .expect("detach");

    let detached = harness.call("code_review.summary", &json!({}), SESSION);
    assert!(detached.is_error, "{}", detached.output);
    assert!(
        detached.output.contains("review_not_bound")
            && detached
                .output
                .contains(bcode_code_review::assistant::DETACHED_MESSAGE),
        "{}",
        detached.output
    );
}

/// Reviews created through the tool, by kind.
fn created(harness: &Harness, arguments: &Value) -> Value {
    harness.json("code_review.create_review", arguments, SESSION)["review"].clone()
}

fn stored(harness: &Harness, root: &std::path::Path, id: &str) -> ReviewWorkspace {
    harness
        .store()
        .get_workspace(GetReviewWorkspaceRequest {
            repo_path: root.display().to_string(),
            workspace_id: id.to_owned(),
        })
        .expect("get")
        .workspace
        .expect("saved")
}

#[test]
#[allow(clippy::too_many_lines)]
fn reviews_are_created_from_every_kind_of_source_and_listed() {
    use bcode_code_review_models::ReviewSourceKind as Kind;
    let harness = Harness::new();
    harness.fixture.run(&[
        "remote",
        "add",
        "origin",
        "https://github.com/acme/widgets.git",
    ]);
    let root = harness.fixture.root().to_path_buf();
    let kinds = |harness: &Harness, arguments: Value| -> (Value, Vec<Kind>) {
        let review = created(harness, &arguments);
        let id = review["id"].as_str().expect("id").to_owned();
        let kinds = stored(harness, &root, &id)
            .sources
            .into_iter()
            .map(|source| source.kind)
            .collect();
        (review, kinds)
    };
    let (review, stack) = kinds(
        &harness,
        json!({"sources": [{"kind": "stack_layers", "layers": [101, 102, 103], "titles": ["Base", "Middle", "Top"]}]}),
    );
    assert_eq!(review["kind"], "stack_step_through");
    assert_eq!(review["pull_requests"], json!([101, 102, 103]));
    assert_eq!(
        stack[0],
        Kind::StackLayer {
            provider: "github".to_owned(),
            repository: "acme/widgets".to_owned(),
            number: 101
        }
    );
    assert!(
        review["sources"][0]
            .as_str()
            .is_some_and(|label| label == "#101 Base"),
        "{review}"
    );
    let (review, pull) = kinds(
        &harness,
        json!({"sources": [{"kind": "pull_request", "url": "https://github.com/o/r/pull/7"}], "title": "Seven"}),
    );
    assert_eq!(
        (review["title"].as_str(), review["kind"].as_str()),
        (Some("Seven"), Some("pull_request"))
    );
    assert_eq!(
        pull,
        vec![Kind::PullRequest {
            provider: "github".to_owned(),
            repository: "o/r".to_owned(),
            number: 7
        }]
    );
    let (_, branch) = kinds(
        &harness,
        json!({"sources": [{"kind": "branch", "base": "fixture/base", "head": "main"}]}),
    );
    assert!(matches!(
        &branch[0],
        Kind::BranchCompare {
            merge_base: true,
            ..
        }
    ));
    let (_, range) = kinds(
        &harness,
        json!({"sources": [{"kind": "range", "base": "main~1", "head": "main"}, {"kind": "commits", "revs": ["main"]}]}),
    );
    assert!(matches!(
        &range[..],
        [
            Kind::CommitRange {
                merge_base: false,
                ..
            },
            Kind::Commits { .. }
        ]
    ));
    // Uncommitted changes in a directory: limited to it.
    let (review, scoped) = kinds(
        &harness,
        json!({"sources": [{"kind": "working_tree"}], "directory": "src/mod_000"}),
    );
    assert_eq!(
        scoped,
        vec![Kind::WorkingTreePaths {
            paths: vec!["src/mod_000".to_owned()],
            staged: true,
            unstaged: true
        }]
    );
    assert_eq!(review["kind"], "working_tree_paths");
    let id = review["id"].as_str().expect("id").to_owned();
    let files = harness.json("code_review.list_files", &json!({"review": id}), SESSION);
    let paths: Vec<&str> = files["files"]
        .as_array()
        .expect("files")
        .iter()
        .filter_map(|file| file["path"].as_str())
        .collect();
    assert!(
        !paths.is_empty() && paths.iter().all(|path| path.starts_with("src/mod_000/")),
        "{paths:?}"
    );

    // A directory in another repository creates the review there.
    let other = GitFixture::generate(FixtureSpec::small());
    let elsewhere = harness.json(
        "code_review.create_review",
        &json!({"sources": [{"kind": "staged"}], "directory": other.root().join("src")}),
        SESSION,
    );
    assert_eq!(elsewhere["other_repository"], true, "{elsewhere}");
    let id = elsewhere["review"]["id"].as_str().expect("id").to_owned();
    let other_root = other.root().canonicalize().expect("root");
    assert!(matches!(
        &stored(&harness, &other_root, &id).sources[0].kind,
        Kind::WorkingTreePaths {
            staged: true,
            unstaged: false,
            ..
        }
    ));

    // Listing: newest first, searchable by pull request number.
    let listed = harness.json("code_review.list_reviews", &json!({}), SESSION);
    assert_eq!(
        listed["reviews"].as_array().map(Vec::len),
        Some(5),
        "{listed}"
    );
    let found = harness.json(
        "code_review.list_reviews",
        &json!({"query": "#102"}),
        SESSION,
    );
    assert_eq!(found["reviews"][0]["kind"], "stack_step_through", "{found}");
    let bad = harness.call(
        "code_review.create_review",
        &json!({"sources": [{"kind": "pull_request"}]}),
        SESSION,
    );
    assert!(
        bad.is_error && bad.output.contains("number"),
        "{}",
        bad.output
    );
}

#[test]
fn reviews_are_renamed_archived_restored_and_deleted_in_batches() {
    let harness = Harness::new();
    let first = created(&harness, &json!({"sources": [{"kind": "last_commit"}]}));
    let second = created(&harness, &json!({"sources": [{"kind": "staged"}]}));
    let (first, second) = (
        first["id"].as_str().expect("id").to_owned(),
        second["id"].as_str().expect("id").to_owned(),
    );
    let renamed = harness.json(
        "code_review.update_review",
        &json!({"review": first, "title": "Renamed"}),
        SESSION,
    );
    assert_eq!(
        renamed["items"][0]["result"]["title"], "Renamed",
        "{renamed}"
    );
    let archived = harness.json(
        "code_review.update_review",
        &json!({"reviews": [first, second, "missing"], "archived": true}),
        SESSION,
    );
    assert_eq!(
        (archived["succeeded"].as_u64(), archived["failed"].as_u64()),
        (Some(2), Some(1)),
        "{archived}"
    );
    let listed = harness.json("code_review.list_reviews", &json!({}), SESSION);
    assert_eq!(listed["reviews"].as_array().map(Vec::len), Some(0));
    let all = harness.json(
        "code_review.list_reviews",
        &json!({"include_archived": true}),
        SESSION,
    );
    assert_eq!(all["reviews"][0]["archived"], true);
    harness.ok(
        "code_review.update_review",
        &json!({"review": second, "archived": false}),
        SESSION,
    );
    let listed = harness.json("code_review.list_reviews", &json!({}), SESSION);
    assert_eq!(listed["reviews"][0]["id"], second.as_str());
    let deleted = harness.json(
        "code_review.delete_review",
        &json!({"reviews": [first, second]}),
        SESSION,
    );
    assert_eq!(deleted["succeeded"], 2, "{deleted}");
    let all = harness.json(
        "code_review.list_reviews",
        &json!({"include_archived": true}),
        SESSION,
    );
    assert_eq!(all["reviews"].as_array().map(Vec::len), Some(0));
    let nothing = harness.call("code_review.delete_review", &json!({}), SESSION);
    assert!(nothing.is_error);
}

#[test]
#[allow(clippy::too_many_lines)]
fn files_are_marked_viewed_by_list_glob_layer_and_unchanged_since_a_pass() {
    let harness = Harness::new();
    let review = created(
        &harness,
        &json!({"sources": [{"kind": "range", "base": "fixture/base", "head": "main"}, {"kind": "last_commit"}]}),
    );
    let id = review["id"].as_str().expect("id").to_owned();
    let files = |harness: &Harness| -> Vec<(String, bool)> {
        let listed = harness.json("code_review.list_files", &json!({"review": id}), SESSION);
        listed["files"]
            .as_array()
            .expect("files")
            .iter()
            .map(|file| {
                (
                    file["path"].as_str().expect("path").to_owned(),
                    file["viewed"] == true,
                )
            })
            .collect()
    };
    let all_files = files(&harness);
    let first = GitFixture::modified_path(0);
    let listed = harness.json(
        "code_review.mark_viewed",
        &json!({"review": id, "paths": [first, "nope.rs"]}),
        SESSION,
    );
    assert_eq!(listed["changed"], json!([first]), "{listed}");
    assert_eq!(listed["changed_count"], 1);
    assert_eq!(listed["unchanged"], json!([]), "{listed}");
    assert_eq!(listed["not_found"], json!(["nope.rs"]));
    let again = harness.json(
        "code_review.mark_viewed",
        &json!({"review": id, "paths": [first]}),
        SESSION,
    );
    assert_eq!(
        (again["changed_count"].as_u64(), again["unchanged"].clone()),
        (Some(0), json!([first]))
    );
    let globbed = harness.json(
        "code_review.mark_viewed",
        &json!({"review": id, "glob": "src/**/*.rs"}),
        SESSION,
    );
    let expected_glob = all_files
        .iter()
        .filter(|(path, _)| {
            path.starts_with("src/")
                && std::path::Path::new(path)
                    .extension()
                    .is_some_and(|ext| ext == "rs")
                && *path != first
        })
        .map(|(path, _)| path.clone())
        .collect::<std::collections::BTreeSet<_>>();
    let changed: std::collections::BTreeSet<String> = globbed["changed"]
        .as_array()
        .expect("changed")
        .iter()
        .filter_map(|path| path.as_str().map(str::to_owned))
        .collect();
    assert_eq!(changed, expected_glob, "{globbed}");
    // Unmark every file of the second source (a layer named by its source id).
    let unmarked = harness.json(
        "code_review.mark_viewed",
        &json!({"review": id, "layers": ["source-2"], "all": true, "viewed": false}),
        SESSION,
    );
    assert!(
        unmarked["message"]
            .as_str()
            .is_some_and(|message| message.contains("not viewed")),
        "{unmarked}"
    );
    let bad = harness.call(
        "code_review.mark_viewed",
        &json!({"review": id, "layers": ["#999"]}),
        SESSION,
    );
    assert!(
        bad.is_error && bad.output.contains("#999"),
        "{}",
        bad.output
    );
    // Paths that name nothing are a mistake, not every file.
    let before = files(&harness);
    for viewed in [true, false] {
        let blank = harness.call(
            "code_review.mark_viewed",
            &json!({"review": id, "paths": ["", "  "], "viewed": viewed}),
            SESSION,
        );
        assert!(
            blank.is_error && blank.output.contains("paths"),
            "{}",
            blank.output
        );
    }
    assert_eq!(files(&harness), before);
    // Everything off, then a pass recorded on the same revisions: every file is unchanged since.
    harness.ok(
        "code_review.mark_viewed",
        &json!({"review": id, "all": true, "viewed": false}),
        SESSION,
    );
    assert!(files(&harness).iter().all(|(_, viewed)| !viewed));
    let none = harness.json(
        "code_review.mark_viewed",
        &json!({"review": id, "unchanged_since_look": true}),
        SESSION,
    );
    assert_eq!(none["changed_count"], 0, "no look yet: {none}");
    let mut workspace = stored(&harness, harness.fixture.root(), &id);
    let resolved = ReviewData::default()
        .resolve_sources(&ResolveReviewSourcesRequest {
            browse: bcode_code_review_models::BrowseOptions::default(),
            repo_path: harness.fixture.root().display().to_string(),
            sources: workspace.sources.clone(),
            provider_resolutions: Vec::new(),
        })
        .expect("resolve");
    for source in &resolved.sources {
        workspace.reviewed_revisions.insert(
            source.source_id.clone(),
            bcode_code_review_models::ReviewedRevision::from_resolved(source, Some(1)),
        );
    }
    harness
        .store()
        .update_workspace(bcode_code_review_models::UpdateReviewWorkspaceRequest {
            repo_path: harness.fixture.root().display().to_string(),
            workspace,
            base: None,
        })
        .expect("pass");
    let since = harness.json(
        "code_review.mark_viewed",
        &json!({"review": id, "unchanged_since_look": true}),
        SESSION,
    );
    assert!(
        since["changed_count"]
            .as_u64()
            .is_some_and(|count| count > 0),
        "{since}"
    );
}

#[test]
fn comments_and_resolutions_are_written_in_batches() {
    let harness = Harness::new();
    harness.bind(SESSION);
    let path = GitFixture::modified_path(0);
    let line = harness.added_line(&path);
    let written = harness.json(
        "code_review.add_comments",
        &json!({"comments": [
            {"path": path, "line": line, "body": "One"},
            {"body": "Overall fine", "kind": "summary"},
            {"path": "missing.rs", "body": "Nowhere"},
        ]}),
        SESSION,
    );
    assert_eq!(
        (written["succeeded"].as_u64(), written["failed"].as_u64()),
        (Some(2), Some(1)),
        "{written}"
    );
    let threads: Vec<String> = written["items"]
        .as_array()
        .expect("items")
        .iter()
        .filter_map(|item| item["result"]["thread_id"].as_str().map(str::to_owned))
        .collect();
    let resolved = harness.json(
        "code_review.resolve_threads",
        &json!({"thread_ids": threads}),
        SESSION,
    );
    assert_eq!(resolved["succeeded"], 2, "{resolved}");
    let open = harness.json("code_review.list_threads", &json!({}), SESSION);
    assert_eq!(open["threads"].as_array().map(Vec::len), Some(0), "{open}");
}

#[test]
fn a_stack_review_named_by_id_resolves_from_the_stack_it_last_opened_with() {
    use bcode_code_review_models::{
        PullRequestSummary, ReviewStack, ReviewStackLayer, ReviewStackSnapshot,
    };
    let harness = Harness::new();
    let fixture = &harness.fixture;
    let oid = |rev: &str| fixture.git(&["rev-parse", rev]).trim().to_owned();
    let branches = bcode_code_review::testing::fixture::STACK_BRANCHES;
    let layers: Vec<ReviewStackLayer> = branches
        .iter()
        .enumerate()
        .map(|(index, branch)| ReviewStackLayer {
            pull: PullRequestSummary {
                number: 101 + index as u64,
                title: format!("Layer {}", index + 1),
                author: None,
                base_branch: if index == 0 {
                    "main".to_owned()
                } else {
                    branches[index - 1].to_owned()
                },
                head_branch: (*branch).to_owned(),
                head_oid: oid(branch),
                base_oid: (index == 0).then(|| oid("main")),
                review_requested_from_me: false,
                draft: false,
                updated: None,
                url: None,
            },
            parent: (index > 0).then(|| 100 + index as u64),
        })
        .collect();
    let review = created(
        &harness,
        &json!({"sources": [{"kind": "stack_layers", "layers": [101, 102, 103], "repository": "acme/widgets"}]}),
    );
    let id = review["id"].as_str().expect("id").to_owned();
    // Without what it last opened with, the tools say how to get it resolved.
    let unresolved = harness.call("code_review.list_files", &json!({"review": id}), SESSION);
    assert!(
        unresolved.is_error && unresolved.output.contains("open_review"),
        "{}",
        unresolved.output
    );
    let root = harness.fixture.root().to_path_buf();
    let mut workspace = stored(&harness, &root, &id);
    workspace.stack_snapshots = vec![ReviewStackSnapshot {
        provider: "github".to_owned(),
        repository: "acme/widgets".to_owned(),
        stack: ReviewStack {
            trunk: "main".to_owned(),
            rooted_at_default_branch: true,
            layers,
            requested: 103,
            siblings: Vec::new(),
            warnings: Vec::new(),
        },
        confirmed_at_ms: 1,
    }];
    harness
        .store()
        .update_workspace(bcode_code_review_models::UpdateReviewWorkspaceRequest {
            repo_path: root.display().to_string(),
            workspace,
            base: None,
        })
        .expect("snapshot");
    let files = harness.json("code_review.list_files", &json!({"review": id}), SESSION);
    let paths: Vec<&str> = files["files"]
        .as_array()
        .expect("files")
        .iter()
        .filter_map(|file| file["path"].as_str())
        .collect();
    for layer in 1..=3 {
        assert!(
            paths.contains(&GitFixture::stack_layer_path(layer).as_str()),
            "{paths:?}"
        );
    }
    let marked = harness.json(
        "code_review.mark_viewed",
        &json!({"review": id, "layers": ["102"], "all": true}),
        SESSION,
    );
    assert!(
        marked["changed"]
            .as_array()
            .expect("changed")
            .iter()
            .any(|path| path == GitFixture::stack_layer_path(2).as_str()),
        "{marked}"
    );
    assert!(
        !marked["changed"]
            .as_array()
            .expect("changed")
            .iter()
            .any(|path| path == GitFixture::stack_layer_path(1).as_str()),
        "only layer 102: {marked}"
    );
}

#[test]
fn blank_optional_arguments_are_taken_as_not_given() {
    let harness = Harness::new();
    harness.bind(SESSION);
    let path = GitFixture::modified_path(0);
    let line = harness.added_line(&path);
    let written = harness.json(
        "code_review.add_comment",
        &json!({
            "path": path, "line": line, "end_line": null, "side": "", "source": "",
            "kind": "", "severity": " ", "body": "Why this value?", "review": ""
        }),
        SESSION,
    );
    assert!(written["thread_id"].is_string(), "{written}");
    let shown = harness.ok(
        "code_review.navigate",
        &json!({"path": path, "line": line, "side": "", "source": ""}),
        SESSION,
    );
    assert!(shown.contains(&path), "{shown}");
    let missing = harness.call(
        "code_review.reply",
        &json!({"thread_id": "", "body": "x"}),
        SESSION,
    );
    assert!(missing.is_error, "{}", missing.output);
    assert!(missing.output.contains("thread_id"), "{}", missing.output);
}

#[test]
fn an_empty_replacement_suggests_deleting_the_lines() {
    let harness = Harness::new();
    harness.bind(SESSION);
    let path = GitFixture::modified_path(0);
    let line = harness.added_line(&path);
    harness.ok(
        "code_review.suggest_change",
        &json!({"path": path, "line": line, "replacement": "", "body": "Drop this line.", "source": ""}),
        SESSION,
    );
    let threads = harness.json("code_review.list_threads", &json!({}), SESSION);
    let suggestion = threads["suggestions"][0]["body"]
        .as_str()
        .expect("suggestion");
    assert!(suggestion.contains("```suggestion\n\n```"), "{suggestion}");
}

#[test]
fn find_paths_names_a_folder_that_create_review_reviews_as_it_is_now() {
    let harness = Harness::new();
    let root = harness.fixture.root().to_path_buf();
    for (path, text) in [
        (
            "examples/hello-plugin/Cargo.toml",
            "[package]\nname = \"hello-plugin\"\n",
        ),
        ("examples/hello-plugin/src/lib.rs", "pub fn hello() {}\n"),
        ("examples/hello-plugin/target.log", "ignored\n"),
        (".gitignore", "*.log\n"),
    ] {
        let full = root.join(path);
        std::fs::create_dir_all(full.parent().expect("parent")).expect("mkdir");
        std::fs::write(full, text).expect("write");
    }
    let found = harness.json(
        "code_review.find_paths",
        &json!({"query": "the hello plugin"}),
        SESSION,
    );
    assert_eq!(found["ambiguous"], false, "{found}");
    let best = &found["matches"][0];
    assert_eq!(
        (
            best["path"].as_str(),
            best["kind"].as_str(),
            best["files"].as_u64()
        ),
        (Some("examples/hello-plugin/"), Some("package"), Some(2)),
        "{found}"
    );
    let review = created(
        &harness,
        &json!({"sources": [{"kind": "files", "paths": [best["path"]]}]}),
    );
    assert_eq!(review["kind"], "files", "{review}");
    let id = review["id"].as_str().expect("id").to_owned();
    assert_eq!(
        stored(&harness, &root, &id).sources[0].kind,
        bcode_code_review_models::ReviewSourceKind::FileSet {
            include: vec![bcode_code_review_models::PathSelector::Folder {
                path: "examples/hello-plugin".to_owned()
            }],
            exclude: Vec::new(),
        }
    );
    // A file added to the folder later is part of the review when it is read again.
    std::fs::write(root.join("examples/hello-plugin/src/more.rs"), "// more\n").expect("write");
    let files = harness.json("code_review.list_files", &json!({"review": id}), SESSION);
    let listed = files.to_string();
    for path in [
        "examples/hello-plugin/Cargo.toml",
        "examples/hello-plugin/src/lib.rs",
        "examples/hello-plugin/src/more.rs",
    ] {
        assert!(listed.contains(path), "{path} in {listed}");
    }
    assert!(!listed.contains("target.log"), "{listed}");
    let missing = harness.call(
        "code_review.create_review",
        &json!({"sources": [{"kind": "files", "paths": ["examples/helo-plugin"]}]}),
        SESSION,
    );
    assert!(missing.is_error);
    assert!(
        missing
            .output
            .contains("examples/helo-plugin: no such file or folder"),
        "{}",
        missing.output
    );
}

#[test]
fn list_files_says_when_a_folder_is_cut_at_the_file_limit() {
    let harness = Harness::new();
    let root = harness.fixture.root().join("bulk");
    std::fs::create_dir_all(&root).expect("mkdir");
    let limit = bcode_code_review_models::REVIEW_FILES_DEFAULT_MAX_FILES;
    for index in 0..=limit {
        std::fs::write(root.join(format!("{index:05}.txt")), "x\n").expect("write");
    }
    let review = created(
        &harness,
        &json!({"sources": [{"kind": "files", "paths": ["bulk/"]}]}),
    );
    let id = review["id"].as_str().expect("id").to_owned();
    // The answer is long enough to be cut to the output limit; the warning comes first.
    let files = harness.ok("code_review.list_files", &json!({"review": id}), SESSION);
    let head: String = files.chars().take(400).collect();
    assert!(
        head.contains(&format!(
            "resolves to {} files; showing the first {limit}",
            limit + 1
        )),
        "{head}"
    );
}

#[test]
fn create_review_can_list_ignored_files_and_find_paths_flags_weak_matches() {
    let harness = Harness::new();
    let root = harness.fixture.root().to_path_buf();
    for (path, text) in [
        ("oauth-client/src/lib.rs", "//! OAuth.\n"),
        ("generated/out.rs", "// generated\n"),
        (".gitignore", "generated/\n"),
    ] {
        let full = root.join(path);
        std::fs::create_dir_all(full.parent().expect("parent")).expect("mkdir");
        std::fs::write(full, text).expect("write");
    }
    let weak = harness.json(
        "code_review.find_paths",
        &json!({"query": "the auth module"}),
        SESSION,
    );
    assert_eq!(weak["matches"][0]["path"], "oauth-client/", "{weak}");
    assert_eq!(weak["weak"], true, "{weak}");
    let found = harness.json(
        "code_review.find_paths",
        &json!({"query": "generated", "include_ignored": true}),
        SESSION,
    );
    assert_eq!(found["matches"][0]["path"], "generated/", "{found}");
    let review = created(
        &harness,
        &json!({"sources": [{"kind": "files", "paths": ["generated/"]}], "show_ignored": true}),
    );
    let id = review["id"].as_str().expect("id").to_owned();
    assert_eq!(
        stored(&harness, &root, &id)
            .presentation
            .and_then(|presentation| presentation.show_ignored),
        Some(true)
    );
    let files = harness.json("code_review.list_files", &json!({"review": id}), SESSION);
    assert!(
        files.to_string().contains("generated/out.rs"),
        "the assistant reads the review as the app lists it: {files}"
    );
}

mod guide;
mod guide_pages;
mod guide_templates;

/// A saved review of the selected commits `revs`, with its stored workspace changed by `edit`.
fn commits_review(
    harness: &Harness,
    revs: &[&str],
    edit: impl FnOnce(&mut ReviewWorkspace),
) -> (String, String) {
    let review = created(harness, &json!({"sources": [{"kind": "last_commit"}]}));
    let id = review["id"].as_str().expect("id").to_owned();
    let root = harness.fixture.root().to_path_buf();
    let mut workspace = stored(harness, &root, &id);
    workspace.sources[0].kind = bcode_code_review_models::ReviewSourceKind::Commits {
        revs: revs.iter().map(|rev| (*rev).to_owned()).collect(),
    };
    edit(&mut workspace);
    let source_id = workspace.sources[0].id.clone();
    harness
        .store()
        .update_workspace(bcode_code_review_models::UpdateReviewWorkspaceRequest {
            repo_path: root.display().to_string(),
            workspace,
            base: None,
        })
        .expect("save sources");
    (id, source_id)
}

fn listed_files(harness: &Harness, id: &str) -> Vec<(String, bool, Option<String>)> {
    let listed = harness.json("code_review.list_files", &json!({"review": id}), SESSION);
    listed["files"]
        .as_array()
        .expect("files")
        .iter()
        .map(|file| {
            (
                file["path"].as_str().expect("path").to_owned(),
                file["viewed"] == true,
                file["source"].as_str().map(str::to_owned),
            )
        })
        .collect()
}

#[test]
fn a_selection_whose_aliases_pin_one_commit_is_an_ordinary_source() {
    let harness = Harness::new();
    let head = harness
        .fixture
        .git(&["rev-parse", "HEAD"])
        .trim()
        .to_owned();
    let (id, source_id) = commits_review(&harness, &["HEAD", &head], |_| {});
    let summary = harness.json("code_review.summary", &json!({"review": id}), SESSION);
    let sources = summary["sources"].as_array().expect("sources");
    assert_eq!(sources.len(), 1, "{summary}");
    assert_eq!(sources[0]["selector"], source_id.as_str());
    let path = GitFixture::modified_path(0);
    let files = listed_files(&harness, &id);
    assert!(
        files.iter().all(|(_, _, source)| source.is_none()),
        "{files:?}"
    );
    harness.json(
        "code_review.mark_viewed",
        &json!({"review": id, "paths": [path]}),
        SESSION,
    );
    harness.json(
        "code_review.add_comment",
        &json!({"review": id, "path": path, "body": "Plain source"}),
        SESSION,
    );
    let root = harness.fixture.root().to_path_buf();
    let workspace = stored(&harness, &root, &id);
    assert!(workspace.viewed_files.contains(&path));
    assert!(workspace.group_viewed_marks.is_empty(), "{workspace:?}");
    let (target, scope) = bcode_code_review::scope::annotation_scope(&workspace);
    let drafts = harness
        .store()
        .list_drafts(&ListDraftsRequest {
            repo_path: root.display().to_string(),
            target,
            scope: Some(scope),
        })
        .expect("drafts")
        .drafts;
    assert_eq!(drafts.len(), 1);
    assert_eq!(drafts[0].anchor.group, None);
    assert_eq!(
        drafts[0].anchor.source_id.as_deref(),
        Some(source_id.as_str())
    );
}

#[test]
fn marks_saved_before_a_selection_was_a_series_carry_over_once() {
    let harness = Harness::new();
    let path = GitFixture::modified_path(0);
    // Saved in the ungrouped format of a contiguous selection: one diff, workspace-wide marks.
    let legacy = path.clone();
    let (id, source_id) = commits_review(&harness, &["HEAD~1", "HEAD"], move |workspace| {
        bcode_code_review_models::sorted_set::insert(&mut workspace.viewed_files, legacy);
    });
    let combined = bcode_code_review_models::ReviewGroupKey::Combined { source_id }.selector();
    let files = listed_files(&harness, &id);
    let file = files
        .iter()
        .find(|(listed, _, _)| *listed == path)
        .expect("combined lists the file");
    assert!(file.1, "a legacy mark still shows viewed: {files:?}");
    assert_eq!(file.2.as_deref(), Some(combined.as_str()));

    harness.json(
        "code_review.mark_viewed",
        &json!({"review": id, "paths": [path], "viewed": false}),
        SESSION,
    );
    let root = harness.fixture.root().to_path_buf();
    let workspace = stored(&harness, &root, &id);
    assert!(workspace.group_viewed_marks.contains_key(&combined));
    // The legacy mark is still there for ordinary sources, yet is not adopted again.
    assert!(workspace.viewed_files.contains(&path));
    let files = listed_files(&harness, &id);
    assert!(
        files
            .iter()
            .all(|(listed, viewed, _)| *listed != path || !viewed),
        "{files:?}"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn every_stack_representation_stays_addressable_whichever_view_is_saved() {
    use bcode_code_review_models::{
        PullRequestSummary, ReviewSource, ReviewSourceKind, ReviewStack, ReviewStackLayer,
        ReviewStackSnapshot, ReviewStackView,
    };
    let harness = Harness::new();
    let fixture = &harness.fixture;
    let oid = |rev: &str| fixture.git(&["rev-parse", rev]).trim().to_owned();
    let branches = bcode_code_review::testing::fixture::STACK_BRANCHES;
    let layers: Vec<ReviewStackLayer> = branches
        .iter()
        .enumerate()
        .map(|(index, branch)| ReviewStackLayer {
            pull: PullRequestSummary {
                number: 101 + index as u64,
                title: format!("Layer {}", index + 1),
                author: None,
                base_branch: if index == 0 {
                    "main".to_owned()
                } else {
                    branches[index - 1].to_owned()
                },
                head_branch: (*branch).to_owned(),
                head_oid: oid(branch),
                base_oid: (index == 0).then(|| oid("main")),
                review_requested_from_me: false,
                draft: false,
                updated: None,
                url: None,
            },
            parent: (index > 0).then(|| 100 + index as u64),
        })
        .collect();
    let review = created(
        &harness,
        &json!({"sources": [{"kind": "stack_layers", "layers": [101, 102, 103], "repository": "acme/widgets"}]}),
    );
    let id = review["id"].as_str().expect("id").to_owned();
    let root = harness.fixture.root().to_path_buf();
    let mut workspace = stored(&harness, &root, &id);
    let ReviewSourceKind::StackLayer {
        provider,
        repository,
        ..
    } = workspace.sources[0].kind.clone()
    else {
        panic!("layer source");
    };
    let middle = workspace.sources[1].id.clone();
    workspace.sources.push(ReviewSource {
        id: "whole-stack".to_owned(),
        label: "Whole stack".to_owned(),
        kind: ReviewSourceKind::Stack {
            provider: provider.clone(),
            repository: repository.clone(),
            top: 103,
        },
        included: true,
    });
    workspace.stack_snapshots = vec![ReviewStackSnapshot {
        provider,
        repository,
        stack: ReviewStack {
            trunk: "main".to_owned(),
            rooted_at_default_branch: true,
            layers,
            requested: 103,
            siblings: Vec::new(),
            warnings: Vec::new(),
        },
        confirmed_at_ms: 1,
    }];
    let mut presentation = bcode_code_review_models::ReviewPresentationState::default();
    presentation.set_stack_view(ReviewStackView::Whole);
    workspace.presentation = Some(presentation);
    let save = |harness: &Harness, workspace: ReviewWorkspace| {
        harness
            .store()
            .update_workspace(bcode_code_review_models::UpdateReviewWorkspaceRequest {
                repo_path: harness.fixture.root().display().to_string(),
                workspace,
                base: None,
            })
            .expect("save");
    };
    save(&harness, workspace.clone());
    let active = |harness: &Harness| -> Vec<(String, bool)> {
        let summary = harness.json("code_review.summary", &json!({"review": id}), SESSION);
        summary["sources"]
            .as_array()
            .expect("sources")
            .iter()
            .map(|source| {
                (
                    source["selector"].as_str().expect("selector").to_owned(),
                    source["active"] == true,
                )
            })
            .collect()
    };
    let whole_view = active(&harness);
    assert!(
        whole_view.contains(&("whole-stack".to_owned(), true)),
        "{whole_view:?}"
    );
    assert!(
        whole_view.contains(&(middle.clone(), false)),
        "{whole_view:?}"
    );
    // A layer the whole-stack view leaves out is still read by name.
    let layer_path = GitFixture::stack_layer_path(2);
    let diff = harness.call(
        "code_review.file_diff",
        &json!({"review": id, "path": layer_path, "source": middle}),
        SESSION,
    );
    assert!(!diff.is_error, "{}", diff.output);

    // The legacy all-layers flag shows the layers and leaves out the whole-stack diff.
    workspace.presentation = Some(bcode_code_review_models::ReviewPresentationState {
        all_stack_layers: true,
        ..Default::default()
    });
    save(&harness, workspace);
    let layers_view = active(&harness);
    assert!(
        layers_view.contains(&("whole-stack".to_owned(), false)),
        "{layers_view:?}"
    );
    assert!(layers_view.contains(&(middle, true)), "{layers_view:?}");
}

/// A comment on uncommitted content keeps it as a Git object; where Git cannot write one, the
/// comment is saved all the same.
#[test]
fn comments_on_uncommitted_lines_keep_their_content_when_it_can_be_written() {
    let fixture = GitFixture::empty();
    fixture.run(&["config", "user.name", "t"]);
    fixture.run(&["config", "user.email", "t@example.com"]);
    let path = fixture.root().join("a.rs");
    std::fs::write(&path, "fn one() {}\nfn two() {}\n").expect("write");
    fixture.run(&["add", "-A"]);
    fixture.run(&["commit", "-q", "-m", "base"]);
    let harness = Harness::with_fixture(fixture);
    let id = created(&harness, &json!({ "sources": [{ "kind": "unstaged" }] }))["id"]
        .as_str()
        .expect("review id")
        .to_owned();
    let blob_of_comment_on = |line: u32| {
        let arguments = json!({ "review": id, "path": "a.rs", "line": line, "body": "Why?" });
        let written = harness.json("code_review.add_comment", &arguments, "s");
        let threads = harness.json("code_review.list_threads", &json!({ "review": id }), "s");
        assert!(
            threads.to_string().contains(&format!("a.rs:{line}")),
            "{threads}"
        );
        let workspace = stored(&harness, harness.fixture.root(), &id);
        let (target, scope) = bcode_code_review::scope::annotation_scope(&workspace);
        let drafts = harness
            .store()
            .list_drafts(&ListDraftsRequest {
                repo_path: harness.fixture.root().display().to_string(),
                target,
                scope: Some(scope),
            })
            .expect("drafts")
            .drafts;
        let draft = drafts
            .into_iter()
            .find(|draft| written["id"] == draft.comment_id.as_str())
            .expect("saved");
        draft.anchor.blob_oid
    };
    let write = |text: &str| {
        std::fs::write(&path, text).expect("write");
        harness
            .fixture
            .git(&["hash-object", "a.rs"])
            .trim()
            .to_owned()
    };
    // On an added line, and on an unchanged one after it.
    let kept = write("fn one() {}\nlet a = 1;\nfn two() {}\n");
    assert_eq!(blob_of_comment_on(2), Some(kept.clone()));
    assert_eq!(blob_of_comment_on(3), Some(kept));

    // A file where Git would make the object's directory.
    let objects = harness.fixture.root().join(".git/objects");
    let blocked = (0..100)
        .map(|value| {
            write(&format!(
                "fn one() {{}}\nlet a = {value}00;\nfn two() {{}}\n"
            ))
        })
        .map(|oid| objects.join(&oid[..2]))
        .find(|directory| !directory.exists())
        .expect("an object directory that is not there");
    std::fs::write(&blocked, "").expect("write");
    assert_eq!(blob_of_comment_on(2), None);
}

/// A comment on a branch that is gone is not published at the lines it had there.
#[test]
fn publishing_is_held_back_by_a_source_that_does_not_resolve_any_more() {
    let harness = Harness::new();
    let git = |args: &[&str]| harness.fixture.git(args);
    let head = git(&["rev-parse", "HEAD"]).trim().to_owned();
    let _ = git(&["branch", "topic", &head]);
    let _ = git(&["branch", "topic-base", &format!("{head}~1")]);
    let review = created(
        &harness,
        &json!({ "sources": [
            { "kind": "last_commit" },
            { "kind": "range", "base": "topic-base", "head": "topic" },
        ] }),
    );
    let id = review["id"].as_str().expect("review id");
    let sources = stored(&harness, harness.fixture.root(), id).sources;
    let path = harness
        .fixture
        .git(&["diff", "--name-only", "--diff-filter=AM", "HEAD~1", "HEAD"])
        .lines()
        .next()
        .expect("a changed file")
        .to_owned();
    let _ = harness.json(
        "code_review.add_comment",
        &json!({ "review": id, "path": path, "source": sources[1].id, "body": "Why?" }),
        SESSION,
    );
    let arguments = json!({ "review": id });
    let _ = harness.ok("code_review.publish", &arguments, SESSION);
    let _ = git(&["branch", "-D", "topic"]);
    let refused = harness.call("code_review.publish", &arguments, SESSION);
    assert!(refused.is_error, "{}", refused.output);
    assert!(
        refused.output.contains("does not resolve"),
        "{}",
        refused.output
    );
}

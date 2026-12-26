//! The git plugin's workflow triggers, through `workflow-trigger/v1` and the engine.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bcode_git_plugin::GitPlugin;
use bcode_workflow::models::contract::trigger::client::PollRequest;
use bcode_workflow::models::contract::trigger::v1::WorkflowTrigger as _;
use bcode_workflow::models::contract::{
    TriggerKindsDescription, TriggerPollRequest, TriggerPollResponse, trigger,
};
use bcode_workflow::models::{TriggerBinding, Workflow};
use bcode_workflow::plugin::{ContributionOptions, PluginCall, PluginCallError, PluginServices};
use bcode_workflow::storage::{RunQuery, Storage};
use bcode_workflow::testing::{Backend, Store};
use bcode_workflow::{
    Engine, EngineConfig, TaskRegistry, TriggerKinds, TriggerSource, collect_contributions,
};
use bmux_plugin_sdk::author::Call;
use futures::executor::block_on;
use serde_json::{Value, json};

const PLUGIN_ID: &str = "bcode.git";

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn repository() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    git(dir.path(), &["init", "-q"]);
    commit(dir.path(), "root");
    dir
}

fn commit(dir: &Path, message: &str) -> String {
    git(dir, &["commit", "-q", "--allow-empty", "-m", message]);
    git(dir, &["rev-parse", "HEAD"])
}

const TRIGGER_INTERFACE_ID: &str = trigger::INTERFACE_ID_STR;

/// Call `operation` of the plugin's generated provider with its JSON parameters.
fn call(plugin: &GitPlugin, operation: &str, params: Value) -> Result<Value, PluginCallError> {
    let cx = Call::detached();
    let answer = if operation == trigger::OP_DESCRIBE.as_str() {
        block_on(plugin.describe(&cx)).map(serde_json::to_value)
    } else {
        assert_eq!(operation, trigger::OP_POLL.as_str());
        let PollRequest { request } = serde_json::from_value(params)
            .map_err(|error| PluginCallError::Transport(error.to_string()))?;
        block_on(plugin.poll(&cx, request)).map(serde_json::to_value)
    };
    answer
        .map_err(|error| PluginCallError::Service {
            code: error.service_code().unwrap_or_default().to_owned(),
            message: error.message,
        })?
        .map_err(|error| PluginCallError::Transport(error.to_string()))
}

fn poll(
    plugin: &GitPlugin,
    kind: &str,
    config: Value,
    cursor: Option<Value>,
) -> TriggerPollResponse {
    let request = TriggerPollRequest {
        kind: kind.into(),
        binding: "w#b".into(),
        config,
        cursor,
        wait_ms: 0,
        max_events: 64,
    };
    serde_json::from_value(call(plugin, "poll", json!({ "request": request })).expect("poll"))
        .expect("poll response")
}

fn manifest_provides_triggers() -> bool {
    include_str!("../bcode-plugin.toml").contains("interface_id = \"workflow-trigger/v1\"")
}

#[test]
fn the_plugin_describes_its_kinds_and_reports_commits_from_a_cursor() {
    assert!(manifest_provides_triggers());
    let plugin = GitPlugin::default();
    let described: TriggerKindsDescription =
        serde_json::from_value(call(&plugin, "describe", Value::Null).expect("describe"))
            .expect("description");
    let kinds: Vec<&str> = described
        .kinds
        .iter()
        .map(|kind| kind.kind.as_str())
        .collect();
    assert_eq!(kinds, ["git.ref", "git.commit", "fs.change"]);

    let repo = repository();
    let config = json!({ "repo": repo.path(), "branch": "main" });
    let first = poll(&plugin, "git.commit", config.clone(), None);
    assert!(first.events.is_empty(), "existing history is not replayed");
    let start = first.cursor.expect("a starting cursor");

    let a = commit(repo.path(), "a");
    let b = commit(repo.path(), "b");
    let next = poll(&plugin, "git.commit", config.clone(), Some(start.clone()));
    let ids: Vec<&str> = next
        .events
        .iter()
        .map(|event| event.event_id.as_str())
        .collect();
    assert_eq!(ids, [a.as_str(), b.as_str()]);
    assert_eq!(next.events[1].cursor_after, json!({ "commit": b }));
    assert_eq!(next.events[0].payload["subject"], "a");
    // The same cursor yields the same events; the advanced one yields none.
    assert_eq!(
        poll(&plugin, "git.commit", config.clone(), Some(start)).events,
        next.events
    );
    let done = poll(&plugin, "git.commit", config, Some(json!({ "commit": b })));
    assert_eq!(done, TriggerPollResponse::default());

    let relative = call(
        &plugin,
        "poll",
        json!({"request": {"kind": "git.commit", "binding": "w#b", "config": {"repo": "x", "branch": "main"}}}),
    );
    assert!(
        matches!(relative, Err(PluginCallError::Service { code, .. }) if code == "invalid_config")
    );
    // A checkout that is missing now may appear later: the engine keeps trying.
    let empty = tempfile::tempdir().expect("directory");
    let missing = call(
        &plugin,
        "poll",
        json!({"request": {"kind": "git.commit", "binding": "w#b", "config": {
            "repo": empty.path(), "branch": "main"
        }}}),
    );
    assert!(
        matches!(&missing, Err(PluginCallError::Service { code, .. }) if code == "trigger_failed"),
        "{missing:?}"
    );
}

#[test]
fn ref_and_file_triggers_report_each_change_once() {
    let plugin = GitPlugin::default();
    let repo = repository();
    let refs = json!({ "repo": repo.path(), "refs": ["refs/heads/*"] });
    let start = poll(&plugin, "git.ref", refs.clone(), None)
        .cursor
        .expect("cursor");
    git(repo.path(), &["branch", "topic"]);
    let moved = commit(repo.path(), "moved");
    let changes = poll(&plugin, "git.ref", refs.clone(), Some(start));
    let summary: Vec<(&str, &str)> = changes
        .events
        .iter()
        .map(|event| {
            (
                event.payload["ref"].as_str().unwrap(),
                event.payload["change"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            ("refs/heads/main", "moved"),
            ("refs/heads/topic", "created")
        ]
    );
    assert_eq!(changes.events[0].payload["after"], json!(moved));
    let last = changes.events[1].cursor_after.clone();
    assert!(poll(&plugin, "git.ref", refs, Some(last)).events.is_empty());

    let files = json!({ "repo": repo.path(), "paths": ["src/**/*.rs"] });
    let start = poll(&plugin, "fs.change", files.clone(), None)
        .cursor
        .expect("cursor");
    std::fs::create_dir_all(repo.path().join("src/deep")).unwrap();
    std::fs::write(repo.path().join("src/deep/lib.rs"), "fn main() {}").unwrap();
    std::fs::write(repo.path().join("notes.txt"), "ignored by the globs").unwrap();
    let added = poll(&plugin, "fs.change", files.clone(), Some(start));
    assert_eq!(added.events.len(), 1);
    assert_eq!(added.events[0].event_id, "change-1");
    assert_eq!(added.events[0].payload["added"], json!(["src/deep/lib.rs"]));
    let cursor = added.events[0].cursor_after.clone();
    assert!(
        poll(&plugin, "fs.change", files.clone(), Some(cursor.clone()))
            .events
            .is_empty()
    );
    std::fs::write(repo.path().join("src/deep/lib.rs"), "fn main() { }").unwrap();
    let modified = poll(&plugin, "fs.change", files, Some(cursor));
    assert_eq!(modified.events[0].event_id, "change-2");
    assert_eq!(
        modified.events[0].payload["modified"],
        json!(["src/deep/lib.rs"])
    );
}

#[test]
fn a_trigger_over_its_limit_goes_on_once_the_repository_is_back_under_it() {
    let plugin = GitPlugin::default();
    let repo = repository();
    let refused = |kind: &str, config: &Value, cursor: &Value| {
        let request = json!({
            "kind": kind, "binding": "w#b", "config": config, "cursor": cursor, "max_events": 64,
        });
        match call(&plugin, "poll", json!({ "request": request })) {
            // Not `invalid_config`, which would stop the binding for good.
            Err(PluginCallError::Service { code, message }) => {
                assert_eq!(code, "trigger_failed", "{message}");
                assert!(message.contains("narrow the globs"), "{message}");
            }
            other => panic!("{kind} over its limit: {other:?}"),
        }
    };

    let files = json!({ "repo": repo.path(), "paths": ["**/*.js"] });
    let start = poll(&plugin, "fs.change", files.clone(), None)
        .cursor
        .expect("cursor");
    let modules = repo.path().join("node_modules");
    std::fs::create_dir(&modules).unwrap();
    for index in 0..=2_000 {
        std::fs::write(modules.join(format!("{index}.js")), "").unwrap();
    }
    refused("fs.change", &files, &start);
    std::fs::write(repo.path().join(".gitignore"), "node_modules\n").unwrap();
    std::fs::write(repo.path().join("main.js"), "1;").unwrap();
    let changes = poll(&plugin, "fs.change", files, Some(start));
    assert_eq!(changes.events.len(), 1);
    assert_eq!(changes.events[0].payload["added"], json!(["main.js"]));

    let refs = json!({ "repo": repo.path(), "refs": ["refs/heads/**"] });
    let start = poll(&plugin, "git.ref", refs.clone(), None)
        .cursor
        .expect("cursor");
    let head = git(repo.path(), &["rev-parse", "HEAD"]);
    // With the branch that is there, one more than the limit.
    let many = repo.path().join(".git/refs/heads/many");
    std::fs::create_dir(&many).unwrap();
    for index in 0..1_000 {
        std::fs::write(many.join(index.to_string()), format!("{head}\n")).unwrap();
    }
    refused("git.ref", &refs, &start);
    std::fs::remove_dir_all(&many).unwrap();
    git(repo.path(), &["branch", "topic"]);
    let changes = poll(&plugin, "git.ref", refs, Some(start));
    assert_eq!(changes.events.len(), 1);
    assert_eq!(changes.events[0].payload["ref"], json!("refs/heads/topic"));
}

/// The git plugin behind a host's plugin runtime: calls block, so they run off the runtime.
#[derive(Debug)]
struct Host(Arc<GitPlugin>);

#[async_trait]
impl PluginServices for Host {
    fn providers(&self, interface_id: &str) -> Vec<String> {
        if interface_id == TRIGGER_INTERFACE_ID && manifest_provides_triggers() {
            vec![PLUGIN_ID.to_owned()]
        } else {
            Vec::new()
        }
    }

    async fn call(&self, call: PluginCall) -> Result<Value, PluginCallError> {
        let plugin = Arc::clone(&self.0);
        tokio::task::spawn_blocking(move || self::call(&plugin, &call.operation, call.payload))
            .await
            .map_err(|error| PluginCallError::Transport(error.to_string()))?
    }
}

/// Stands in for the shell plugin's `shell.exec`, which the review examples' runs need
/// registered to be admitted.
struct ShellExec;

#[async_trait]
impl bcode_workflow::TaskKind for ShellExec {
    fn name(&self) -> &'static str {
        "shell.exec"
    }

    async fn run_phase(
        &self,
        runtime: &mut bcode_workflow::TaskRuntime,
    ) -> bcode_workflow::PhaseResult {
        runtime.complete(Value::Null).await
    }
}

async fn engine(storage: Arc<dyn Storage>, plugin: &Arc<GitPlugin>) -> Engine {
    let services: Arc<dyn PluginServices> = Arc::new(Host(Arc::clone(plugin)));
    let mut registry = TaskRegistry::with_builtins();
    registry.register(Arc::new(ShellExec));
    let contributions = collect_contributions(
        &services,
        &[],
        registry,
        TriggerKinds::with_builtins(),
        ContributionOptions {
            trigger_wait: Duration::from_millis(300),
            ..ContributionOptions::default()
        },
    )
    .await;
    assert_eq!(contributions.diagnostics, Vec::new());
    Engine::builder(storage, EngineConfig::new("git-triggers"))
        .registry(contributions.registry)
        .triggers(contributions.triggers)
        .build()
}

async fn admitted(storage: &dyn Storage) -> Vec<String> {
    let mut keys: Vec<String> = storage
        .runs(&RunQuery::default())
        .await
        .expect("runs")
        .into_iter()
        .filter_map(|run| run.idempotency_key.map(|key| key.as_str().to_owned()))
        .collect();
    keys.sort();
    keys
}

async fn wait_for(storage: &dyn Storage, what: &str, check: impl Fn(&[String]) -> bool) {
    for _ in 0..500 {
        if check(&admitted(storage).await) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!(
        "timed out waiting for {what}: {:?}",
        admitted(storage).await
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_commits_are_admitted_exactly_once_across_restarts() {
    let repo = repository();
    let store = Store::new(Backend::Sqlite).await;
    let plugin = Arc::new(GitPlugin::default());
    let mut workflow = Workflow::new("on-commit", Vec::new());
    workflow.triggers.push(
        TriggerBinding::new(
            "git.commit",
            json!({ "repo": repo.path(), "branch": "main" }),
        )
        .named("main")
        .with_input("event"),
    );
    let sources = [TriggerSource::new(workflow)];
    let binding = "on-commit#main";

    let first = engine(Arc::clone(&store.storage), &plugin).await;
    assert_eq!(
        first.bind_triggers(&sources, &[]).await.expect("bind"),
        Vec::new()
    );
    first.supervise_triggers().await.expect("supervise");
    for _ in 0..500 {
        if store
            .storage
            .trigger_cursor(binding)
            .await
            .expect("cursor")
            .is_some()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let a = commit(repo.path(), "a");
    let b = commit(repo.path(), "b");
    wait_for(&*store.storage, "two runs", |runs| runs.len() == 2).await;
    first.stop_triggers().await.expect("stop");
    let mut expected = vec![
        format!("trigger/{binding}/{a}"),
        format!("trigger/{binding}/{b}"),
    ];
    expected.sort();
    assert_eq!(admitted(&*store.storage).await, expected);
    let cursor = store
        .storage
        .trigger_cursor(binding)
        .await
        .expect("cursor")
        .expect("stored");
    assert_eq!(cursor.cursor, json!({ "commit": b }));
    drop(first);

    // A restarted daemon resumes from the stored cursor: nothing is admitted twice, and the
    // next commit is admitted once.
    let reopened = store.reopen().await;
    let second = engine(Arc::clone(&reopened.storage), &plugin).await;
    second.bind_triggers(&sources, &[]).await.expect("bind");
    second.supervise_triggers().await.expect("supervise");
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(admitted(&*reopened.storage).await.len(), 2);
    let c = commit(repo.path(), "c");
    wait_for(&*reopened.storage, "the third run", |runs| runs.len() == 3).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    second.stop_triggers().await.expect("stop");
    let runs = admitted(&*reopened.storage).await;
    assert_eq!(runs.len(), 3);
    assert!(runs.contains(&format!("trigger/{binding}/{c}")));
}

/// The git example packages in `examples/workflows`, discovered with this plugin's kinds.
async fn examples(plugin: &Arc<GitPlugin>) -> bcode_workflow::models::Catalog {
    let services: Arc<dyn PluginServices> = Arc::new(Host(Arc::clone(plugin)));
    let contributions = collect_contributions(
        &services,
        &[],
        TaskRegistry::with_builtins(),
        TriggerKinds::with_builtins(),
        ContributionOptions::default(),
    )
    .await;
    bcode_workflow::catalog::discover(
        &bcode_workflow::catalog::DiscoveryRequest {
            roots: vec![bcode_workflow::models::DiscoveryRoot {
                path: Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../examples/workflows")
                    .to_string_lossy()
                    .into_owned(),
                kind: bcode_workflow::models::RootKind::Repository,
                tier: 0,
            }],
            triggers: Some(Arc::new(contributions.triggers)),
            ..bcode_workflow::catalog::DiscoveryRequest::default()
        },
        &bcode_workflow::CelEvaluator::default(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_commit_review_example_binds_and_reviews_in_the_committed_repository() {
    let plugin = Arc::new(GitPlugin::default());
    let catalog = examples(&plugin).await;
    let entry = catalog
        .runnable("code-review/commit")
        .expect("the commit review example");
    assert!(
        entry.diagnostics.is_empty(),
        "the example's git.commit binding matches the kind's schema: {:?}",
        entry.diagnostics
    );

    // Bind the example's own `main` binding to a scratch repository.
    let repo = repository();
    let mut workflow = entry.workflow().expect("a definition");
    let mut binding = workflow
        .triggers
        .iter()
        .find(|binding| binding.binding_name() == "main")
        .expect("the main binding")
        .clone();
    binding.config["repo"] = json!(repo.path());
    workflow.triggers = vec![binding];
    let store = Store::new(Backend::Memory).await;
    let engine = engine(Arc::clone(&store.storage), &plugin).await;
    assert_eq!(
        engine
            .bind_triggers(&[TriggerSource::new(workflow)], &[])
            .await
            .expect("bind"),
        Vec::new()
    );
    engine.supervise_triggers().await.expect("supervise");
    let binding = "code-review-commit#main";
    for _ in 0..500 {
        if store
            .storage
            .trigger_cursor(binding)
            .await
            .expect("cursor")
            .is_some()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let commit = commit(repo.path(), "fix the parser");
    wait_for(&*store.storage, "a review run", |runs| runs.len() == 1).await;
    engine.stop_triggers().await.expect("stop");
    let run = store
        .storage
        .runs(&RunQuery::default())
        .await
        .expect("runs")
        .pop()
        .expect("the run");
    let directory = run
        .working_directory
        .expect("the run works in the repository");
    assert_eq!(
        std::fs::canonicalize(directory).expect("canonical"),
        std::fs::canonicalize(repo.path()).expect("canonical")
    );
    let root = store
        .storage
        .task(&run.id, run.root_task)
        .await
        .expect("root")
        .expect("exists");
    assert_eq!(
        root.input["scope"]["input"],
        json!({ "commit": commit, "subject": "fix the parser" })
    );
}

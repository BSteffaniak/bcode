//! The curated definitions in `examples/workflows` are valid in every format.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use bcode_workflow::catalog::{DiscoveryRequest, discover};
use bcode_workflow::models::{
    Catalog, DiscoveryRoot, Format, Readiness, RootKind, Severity, TriggerEventOutcome,
};
use bcode_workflow::representation::{self, Document};
use bcode_workflow::{
    BoundTrigger, CelEvaluator, Engine, EngineConfig, MemoryStorage, TriggerError, TriggerHandle,
    TriggerKind, TriggerKinds, TriggerSink,
};
use serde_json::Value;

fn examples() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/workflows")
}

/// A stand-in for a trigger kind a plugin provides, such as the git plugin's `git.commit`:
/// it accepts any configuration and never starts. The plugin's own tests check the examples
/// against its real configuration schemas.
#[derive(Debug)]
struct PluginKind(&'static str);

#[async_trait]
impl TriggerKind for PluginKind {
    fn kind(&self) -> &str {
        self.0
    }

    fn config_schema(&self) -> Value {
        serde_json::json!({ "type": "object" })
    }

    fn is_passive(&self) -> bool {
        true
    }

    async fn start(
        &self,
        _binding: &BoundTrigger,
        _cursor: Option<Value>,
        _sink: TriggerSink,
    ) -> Result<TriggerHandle, TriggerError> {
        Err(TriggerError::Failed("a stand-in never starts".into()))
    }
}

/// The built-in trigger kinds plus stand-ins for the plugin kinds the examples bind.
fn trigger_kinds() -> Arc<TriggerKinds> {
    let mut kinds = TriggerKinds::with_builtins();
    for kind in ["git.commit", "git.ref", "fs.change"] {
        kinds
            .register(Arc::new(PluginKind(kind)))
            .expect("register");
    }
    Arc::new(kinds)
}

fn catalog() -> Catalog {
    discover(
        &DiscoveryRequest {
            roots: vec![DiscoveryRoot {
                path: examples(),
                kind: RootKind::Repository,
                tier: 0,
            }],
            triggers: Some(trigger_kinds()),
            ..DiscoveryRequest::default()
        },
        &CelEvaluator::default(),
    )
}

fn assert_clean(document: &Document, what: &str) {
    let findings: Vec<_> = document
        .validate_with(&CelEvaluator::default(), &trigger_kinds())
        .into_iter()
        .filter(|diagnostic| diagnostic.severity != Severity::Info)
        .collect();
    assert!(findings.is_empty(), "{what}: {findings:?}");
}

#[test]
fn every_example_is_ready() {
    let catalog = catalog();
    let mut names: Vec<&str> = catalog
        .entries
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "approval",
            "code-review/commit",
            "code-review/diff",
            "compose",
            "deploy-on-push",
            "git-sync/sync",
            "hello",
            "loop-until-done",
            "nightly-check",
            "parallel-review",
            "release/changelog",
            "release/tag",
        ]
    );
    for entry in &catalog.entries {
        assert_eq!(
            entry.readiness,
            Readiness::Ready,
            "{}: {:?}",
            entry.name,
            entry.diagnostics
        );
        assert!(
            entry.diagnostics.is_empty(),
            "{}: {:?}",
            entry.name,
            entry.diagnostics
        );
        assert!(entry.outline.is_some());
    }
    let release = catalog.package("release").expect("release package");
    assert_eq!(release.lock.members.len(), 3);
    let review = catalog.package("code-review").expect("code-review package");
    assert_eq!(review.lock.members.len(), 3);
    let sync = catalog.package("git-sync").expect("git-sync package");
    assert_eq!(sync.lock.members.len(), 2);
    assert!(catalog.diagnostics.is_empty(), "{:?}", catalog.diagnostics);
}

#[test]
fn every_example_round_trips_through_every_format() {
    let catalog = catalog();
    let mut definitions: Vec<_> = catalog
        .entries
        .iter()
        .filter_map(|entry| {
            Some((
                entry.name.clone(),
                entry.definition.clone()?,
                entry.hash.clone()?,
            ))
        })
        .collect();
    for package in &catalog.packages {
        for member in &package.members {
            definitions.push((
                member.path.clone(),
                member.definition.clone().expect("member parses"),
                member.hash.clone().expect("member hash"),
            ));
        }
    }
    for (name, workflow, hash) in definitions {
        for format in Format::ALL {
            let text = representation::to_string(&workflow, format)
                .unwrap_or_else(|error| panic!("{name} as {format}: {error}"));
            let document = representation::parse(&text, format)
                .unwrap_or_else(|errors| panic!("{name} as {format}: {errors:?}"));
            assert_eq!(document.workflow, workflow, "{name} as {format}");
            assert_eq!(document.hash(), hash, "{name} as {format}");
            assert_clean(&document, &format!("{name} as {format}"));
        }
    }
}

#[test]
fn the_format_trio_is_one_definition() {
    let documents: Vec<Document> = ["toml", "yaml", "json"]
        .iter()
        .map(|extension| {
            let path = examples()
                .join("formats")
                .join(format!("greet.workflow.{extension}"));
            let format = Format::from_workflow_path(&path).expect("format");
            let text = fs::read_to_string(&path).expect("read");
            let document = representation::parse(&text, format)
                .unwrap_or_else(|errors| panic!("{}: {errors:?}", path.display()));
            assert_clean(&document, &path.display().to_string());
            document
        })
        .collect();
    assert_eq!(documents[0].workflow, documents[1].workflow);
    assert_eq!(documents[0].workflow, documents[2].workflow);
    assert_eq!(documents[0].hash(), documents[1].hash());
    assert_eq!(documents[0].hash(), documents[2].hash());
}

/// Stands in for the shell plugin's `shell.exec`, which a run needs registered to be admitted.
struct ShellExec;

#[async_trait::async_trait]
impl bcode_workflow::TaskKind for ShellExec {
    fn name(&self) -> &'static str {
        "shell.exec"
    }

    async fn run_phase(
        &self,
        runtime: &mut bcode_workflow::TaskRuntime,
    ) -> bcode_workflow::PhaseResult {
        runtime.complete(serde_json::Value::Null).await
    }
}

#[tokio::test]
async fn example_triggers_bind_and_admit_events() {
    let mut registry = bcode_workflow::TaskRegistry::with_builtins();
    registry.register(Arc::new(ShellExec));
    let engine = Engine::builder(
        Arc::new(MemoryStorage::new()),
        EngineConfig::new("examples"),
    )
    .triggers(TriggerKinds::clone(&trigger_kinds()))
    .registry(registry)
    .build();
    let diagnostics = engine
        .bind_catalog_triggers(&catalog(), &[])
        .await
        .expect("bind");
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    let ids: Vec<String> = engine
        .trigger_bindings()
        .into_iter()
        .map(|bound| bound.id.as_str().to_owned())
        .collect();
    assert_eq!(
        ids,
        [
            "code-review/commit#main",
            "code-review/commit#manual",
            "deploy-on-push#push",
            "git-sync/sync#manual",
            "git-sync/sync#workdays",
            "nightly-check#manual",
            "nightly-check#nightly"
        ]
    );
    let emitted = engine
        .emit_trigger_event("deploy", "push-1", serde_json::json!({ "ref": "main" }))
        .await
        .expect("signal");
    assert!(matches!(
        emitted[0].outcome,
        TriggerEventOutcome::Admitted { .. }
    ));
}

/// Runs `shell.exec` the way the shell plugin does: the configured command under `bash -c`,
/// with the environment the step input sets.
struct RunShell;

#[async_trait::async_trait]
impl bcode_workflow::TaskKind for RunShell {
    fn name(&self) -> &'static str {
        "shell.exec"
    }

    async fn run_phase(
        &self,
        runtime: &mut bcode_workflow::TaskRuntime,
    ) -> bcode_workflow::PhaseResult {
        let task = runtime.input().clone();
        let command = task["config"]["command"].as_str().expect("command");
        let env = task["input"]["env"]
            .as_object()
            .cloned()
            .unwrap_or_default();
        let output = std::process::Command::new("bash")
            .arg("-c")
            .arg(command)
            .envs(
                env.iter()
                    .map(|(name, value)| (name, value.as_str().expect("text value"))),
            )
            .output()
            .expect("run bash");
        let stdout = String::from_utf8(output.stdout).expect("utf-8");
        runtime
            .complete(serde_json::json!({ "stdout": stdout }))
            .await
    }
}

#[cfg(unix)]
#[tokio::test]
async fn the_format_trio_greets_the_given_name() {
    for extension in ["toml", "yaml", "json"] {
        let path = examples()
            .join("formats")
            .join(format!("greet.workflow.{extension}"));
        let format = Format::from_workflow_path(&path).expect("format");
        let text = fs::read_to_string(&path).expect("read");
        let document = representation::parse(&text, format).expect("parse");
        for (input, greeting) in [
            (serde_json::json!({ "who": "Ada" }), "hello Ada\n"),
            (serde_json::json!({}), "hello world\n"),
        ] {
            let mut registry = bcode_workflow::TaskRegistry::with_builtins();
            registry.register(Arc::new(RunShell));
            let engine = Engine::builder(
                Arc::new(MemoryStorage::new()),
                EngineConfig::new("examples"),
            )
            .registry(registry)
            .build();
            let run = engine
                .submit(bcode_workflow::models::Submission::new(
                    document.workflow.clone(),
                    input,
                ))
                .await
                .expect("submit")
                .run
                .id;
            engine.run_until_idle().await.expect("run");
            let hello = engine
                .reader()
                .tasks(&run)
                .await
                .expect("tasks")
                .into_iter()
                .find(|task| {
                    task.step_key
                        .as_ref()
                        .is_some_and(|key| key.as_str() == "hello")
                })
                .expect("hello task");
            assert_eq!(
                hello.terminal_outcome(),
                Some(&bcode_workflow::models::TaskOutcome::Completed {
                    result: serde_json::json!({ "stdout": greeting }),
                }),
                "{}",
                path.display()
            );
        }
    }
}

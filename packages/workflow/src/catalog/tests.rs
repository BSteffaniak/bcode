use std::fs;
use std::path::Path;
use std::sync::Arc;

use bcode_workflow_models::{
    DiscoveryRoot, Format, Readiness, RootKind, Schema, Submission, SubmissionTarget, Template,
    TemplateSource, Timestamp, Workflow,
};
use serde_json::{Value, json};

use super::*;
use crate::expr::CelEvaluator;
use crate::storage::{MemoryStorage, StorageReader};
use crate::{Engine, EngineConfig};

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    fs::write(path, text).expect("write");
}

fn sleep_workflow(name: &str) -> String {
    format!("name = \"{name}\"\n\n[[steps]]\nkey = \"nap\"\nkind = \"sleep\"\nduration_ms = 0\n")
}

fn root(path: &Path, tier: u32) -> DiscoveryRoot {
    DiscoveryRoot {
        path: path.to_path_buf(),
        kind: RootKind::Repository,
        tier,
    }
}

fn readiness(catalog: &Catalog, name: &str) -> Vec<Readiness> {
    catalog.named(name).map(|entry| entry.readiness).collect()
}

#[test]
fn standard_roots_follow_precedence() {
    let roots = standard_roots(
        Some(Path::new("/ws")),
        &["/repo-a".into(), "/repo-b".into()],
        Some(Path::new("/config")),
        Some(Path::new("/state")),
    );
    let listed: Vec<(String, u32)> = roots
        .iter()
        .map(|root| (root.path.display().to_string(), root.tier))
        .collect();
    assert_eq!(
        listed,
        [
            ("/ws/.bcode/workflows".to_owned(), 0),
            ("/ws/workflows".to_owned(), 1),
            ("/repo-a".to_owned(), 2),
            ("/repo-b".to_owned(), 2),
            ("/config/workflows".to_owned(), 3),
            ("/state/workflows".to_owned(), 4),
        ]
    );
}

#[test]
fn discovers_files_by_precedence_with_diagnostics() {
    let dir = tempfile::tempdir().expect("tempdir");
    let high = dir.path().join("high");
    let low = dir.path().join("low");
    let peer = dir.path().join("peer");
    write(
        &high.join("shared.workflow.toml"),
        &sleep_workflow("shared"),
    );
    write(&low.join("shared.workflow.toml"), &sleep_workflow("shared"));
    write(
        &low.join("only-low.workflow.toml"),
        &sleep_workflow("only-low"),
    );
    write(&low.join("twice.workflow.toml"), &sleep_workflow("twice"));
    write(
        &peer.join("twice.workflow.json"),
        &json!({"name": "twice", "steps": [{"key": "nap", "kind": "sleep", "duration_ms": 0}]})
            .to_string(),
    );
    write(
        &high.join("broken.workflow.yaml"),
        "name: broken\nsteps: [\n",
    );
    write(
        &high.join("invalid.workflow.toml"),
        "name = \"invalid\"\n[[steps]]\nkey = \"a\"\nkind = \"sleep\"\nduration_ms = 0\nneeds = \"ghost\"\n",
    );
    write(
        &low.join("invalid.workflow.toml"),
        &sleep_workflow("invalid"),
    );
    write(&high.join("notes.md"), "not a workflow");
    write(
        &high.join("nested").join("deep.workflow.toml"),
        &sleep_workflow("deep"),
    );
    let catalog = discover(
        &DiscoveryRequest {
            roots: vec![
                root(&low, 2),
                root(&high, 0),
                root(&peer, 2),
                root(&dir.path().join("missing"), 1),
            ],
            ..DiscoveryRequest::default()
        },
        &CelEvaluator::default(),
    );
    assert_eq!(
        readiness(&catalog, "shared"),
        [Readiness::Ready, Readiness::Shadowed]
    );
    assert_eq!(
        catalog
            .runnable("shared")
            .and_then(|entry| entry.path.as_deref()),
        Some(high.join("shared.workflow.toml").as_path())
    );
    assert_eq!(readiness(&catalog, "only-low"), [Readiness::Ready]);
    assert_eq!(
        readiness(&catalog, "twice"),
        [Readiness::Ambiguous, Readiness::Ambiguous]
    );
    let broken = catalog.named("broken").next().expect("broken entry");
    assert_eq!(broken.readiness, Readiness::Invalid);
    assert_eq!(broken.diagnostics[0].code, "syntax_error");
    assert!(broken.diagnostics[0].location.is_some());
    assert_eq!(
        readiness(&catalog, "invalid"),
        [Readiness::Invalid, Readiness::Shadowed]
    );
    let invalid = catalog.named("invalid").next().expect("invalid entry");
    assert!(invalid.diagnostics.iter().any(|d| d.code == "unknown_need"));
    assert_eq!(catalog.named("deep").count(), 0, "scans do not recurse");
    let ready = catalog.runnable("only-low").expect("ready");
    assert!(ready.hash.is_some());
    assert_eq!(
        ready.outline.as_ref().map(|graph| graph.nodes.len()),
        Some(1)
    );
    assert!(catalog.diagnostics.is_empty(), "{:?}", catalog.diagnostics);
}

fn package_dir(root: &Path) -> std::path::PathBuf {
    let package = root.join("git");
    write(
        &package.join("workflow-package.toml"),
        "name = \"git\"\nversion = \"0.1.0\"\nmembers = [\"sync.workflow.toml\", \"fetch.workflow.toml\", \"helper.workflow.yaml\"]\n\n[exports]\nsync = \"sync.workflow.toml\"\nfetch = \"fetch.workflow.toml\"\n",
    );
    write(
        &package.join("sync.workflow.toml"),
        "name = \"git-sync\"\n\n[[steps]]\nkey = \"help\"\nkind = \"call\"\nworkflow = \"git-helper\"\n\n[[steps]]\nkey = \"fetch\"\nkind = \"call\"\nworkflow = \"git-fetch\"\nneeds = \"help\"\n",
    );
    write(
        &package.join("fetch.workflow.toml"),
        &sleep_workflow("git-fetch"),
    );
    write(
        &package.join("helper.workflow.yaml"),
        "name: git-helper\nsteps:\n  - key: nap\n    kind: sleep\n    duration_ms: 0\n",
    );
    package
}

#[test]
fn packages_export_members_with_a_lock() {
    let dir = tempfile::tempdir().expect("tempdir");
    package_dir(dir.path());
    let catalog = discover(
        &DiscoveryRequest {
            roots: vec![root(dir.path(), 0)],
            ..DiscoveryRequest::default()
        },
        &CelEvaluator::default(),
    );
    let names: Vec<&str> = catalog
        .entries
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    assert_eq!(names, ["git/fetch", "git/sync"]);
    assert!(
        catalog
            .entries
            .iter()
            .all(|entry| entry.readiness == Readiness::Ready),
        "{:?}",
        catalog.entries
    );
    let package = catalog.package("git").expect("package");
    assert_eq!(package.lock.members.len(), 3);
    let sync = catalog.runnable("git/sync").expect("sync");
    assert_eq!(
        sync.package.as_ref().map(|export| export.export.as_str()),
        Some("sync")
    );
    assert_eq!(
        sync.hash.as_ref(),
        package.lock.members.get("sync.workflow.toml")
    );
}

#[test]
fn package_problems_make_exports_unrunnable() {
    let dir = tempfile::tempdir().expect("tempdir");
    let package = package_dir(dir.path());
    let manifest = package.join("workflow-package.toml");
    let text = fs::read_to_string(&manifest).expect("manifest");
    fs::write(
        &manifest,
        format!(
            "{text}\n[lock]\n\"fetch.workflow.toml\" = \"{}\"\n",
            "0".repeat(64)
        ),
    )
    .expect("lock");
    write(
        &dir.path().join("bad").join("workflow-package.yaml"),
        "name: [\n",
    );
    write(
        &dir.path().join("two").join("workflow-package.toml"),
        "name = \"two\"\nversion = \"1\"\n",
    );
    write(&dir.path().join("two").join("workflow-package.json"), "{}");
    let catalog = discover(
        &DiscoveryRequest {
            roots: vec![root(dir.path(), 0)],
            ..DiscoveryRequest::default()
        },
        &CelEvaluator::default(),
    );
    let sync = catalog.named("git/sync").next().expect("sync");
    assert_eq!(sync.readiness, Readiness::Invalid);
    assert!(sync.diagnostics.iter().any(|d| d.code == "lock_mismatch"));
    assert_eq!(readiness(&catalog, "bad"), [Readiness::Invalid]);
    let two = catalog.named("two").next().expect("two");
    assert_eq!(two.diagnostics[0].code, "ambiguous_manifest");
}

#[test]
fn templates_rank_last_and_need_params() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(
        &dir.path().join("review.workflow.toml"),
        &sleep_workflow("review"),
    );
    let mut review: Workflow =
        crate::representation::parse(&sleep_workflow("review"), Format::Toml)
            .expect("parse")
            .workflow;
    review.params = Some(Schema(json!({"type": "object"})));
    let mut bare = review.clone();
    bare.name = "bare".into();
    bare.params = None;
    let source = TemplateSource {
        plugin: "review-plugin".into(),
    };
    let catalog = discover(
        &DiscoveryRequest {
            roots: vec![root(dir.path(), 0)],
            templates: vec![
                Template {
                    source: source.clone(),
                    workflow: review,
                },
                Template {
                    source,
                    workflow: bare,
                },
            ],
            ..DiscoveryRequest::default()
        },
        &CelEvaluator::default(),
    );
    assert_eq!(
        readiness(&catalog, "review"),
        [Readiness::Ready, Readiness::Shadowed]
    );
    let template = catalog.named("review").nth(1).expect("template");
    assert_eq!(
        template.template.as_ref().map(|t| t.plugin.as_str()),
        Some("review-plugin")
    );
    let bare = catalog.named("bare").next().expect("bare");
    assert_eq!(bare.readiness, Readiness::Invalid);
    assert!(
        bare.diagnostics
            .iter()
            .any(|d| d.code == "template_without_params")
    );
}

#[tokio::test]
async fn registering_pins_by_hash_and_runs_package_calls() {
    let dir = tempfile::tempdir().expect("tempdir");
    package_dir(dir.path());
    let catalog = discover(
        &DiscoveryRequest {
            roots: vec![root(dir.path(), 0)],
            ..DiscoveryRequest::default()
        },
        &CelEvaluator::default(),
    );
    let storage = Arc::new(MemoryStorage::new());
    let at = Timestamp(1);
    let definition = register(&*storage, &catalog, "git/sync", at)
        .await
        .expect("register");
    assert_eq!(
        Some(&definition.hash),
        catalog
            .runnable("git/sync")
            .and_then(|entry| entry.hash.as_ref())
    );
    assert_eq!(
        register(&*storage, &catalog, "git/sync", at)
            .await
            .expect("again"),
        definition
    );
    assert!(
        storage
            .latest_definition("git-helper")
            .await
            .expect("read")
            .is_some()
    );
    assert!(matches!(
        register(&*storage, &catalog, "nope", at).await,
        Err(RegisterError::NotFound(_))
    ));
    let engine = Engine::builder(storage.clone(), EngineConfig::new("test")).build();
    let run = engine
        .submit(Submission {
            target: SubmissionTarget::Reference { definition },
            ..Submission::new(Workflow::new("unused", Vec::new()), Value::Null)
        })
        .await
        .expect("submit")
        .run
        .id;
    engine.run_until_idle().await.expect("run");
    let record = storage.run(&run).await.expect("read").expect("run");
    assert_eq!(record.status, bcode_workflow_models::RunStatus::Completed);
}

#[tokio::test]
async fn sqlite_pins_once_per_identity() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(
        &dir.path().join("solo.workflow.toml"),
        &sleep_workflow("solo"),
    );
    let catalog = discover(
        &DiscoveryRequest {
            roots: vec![root(dir.path(), 0)],
            ..DiscoveryRequest::default()
        },
        &CelEvaluator::default(),
    );
    let storage = crate::storage::SqliteStorage::open(&dir.path().join("wf.db"))
        .await
        .expect("open");
    let definition = register(&storage, &catalog, "solo", Timestamp(1))
        .await
        .expect("register");
    let workflow = catalog
        .runnable("solo")
        .and_then(|entry| entry.definition.clone());
    assert!(
        !storage
            .pin_definition(
                &definition,
                workflow.as_ref().expect("definition"),
                Timestamp(2)
            )
            .await
            .expect("pin again"),
        "an identity is pinned once"
    );
    assert_eq!(
        storage.definition(&definition).await.expect("read"),
        workflow
    );
}

//! The curated definitions in `examples/workflows` are valid in every format.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bcode_workflow::catalog::{DiscoveryRequest, discover};
use bcode_workflow::models::{
    Catalog, DiscoveryRoot, Format, Readiness, RootKind, Severity, TriggerEventOutcome,
};
use bcode_workflow::representation::{self, Document};
use bcode_workflow::{CelEvaluator, Engine, EngineConfig, MemoryStorage};

fn examples() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/workflows")
}

fn catalog() -> Catalog {
    discover(
        &DiscoveryRequest {
            roots: vec![DiscoveryRoot {
                path: examples(),
                kind: RootKind::Repository,
                tier: 0,
            }],
            ..DiscoveryRequest::default()
        },
        &CelEvaluator::default(),
    )
}

fn assert_clean(document: &Document, what: &str) {
    let findings: Vec<_> = document
        .validate(&CelEvaluator::default())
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
            "compose",
            "deploy-on-push",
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

#[tokio::test]
async fn example_triggers_bind_and_admit_events() {
    let engine = Engine::builder(
        Arc::new(MemoryStorage::new()),
        EngineConfig::new("examples"),
    )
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
            "deploy-on-push#push",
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

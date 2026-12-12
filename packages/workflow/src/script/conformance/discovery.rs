//! Scenarios that load scripts and discover them.

use std::path::Path;

use bcode_workflow_models::{
    ClusterKind, DiscoveryRoot, EdgeKind, Format, NodeStatus, Readiness, RootKind,
};

use super::{Fixtures, STATIC_TOML, Scenario, test_limits};
use crate::CelEvaluator;
use crate::catalog::{DiscoveryRequest, discover};
use crate::representation;
use crate::script::{ScriptRuntimes, ScriptSource};

/// [`Scenario::Outline`]: the runtime reports the declared outline, and discovery projects it
/// as a cluster under the script's node.
///
/// # Panics
///
/// * When the outline is missing or projected wrongly.
pub fn outline(fixtures: &dyn Fixtures) {
    let Some(source) = fixtures.source(Scenario::Outline) else {
        return;
    };
    let runtime = fixtures.runtime();
    let file_name = format!("outlined.workflow.{}", fixtures.extension());
    let module = runtime
        .load(
            &ScriptSource::new(file_name.clone(), source.clone()),
            &test_limits(),
        )
        .expect("load");
    let declared = runtime.outline(&module).expect("an outline");
    let keys: Vec<(&str, &str)> = declared
        .steps
        .iter()
        .map(|step| (step.key.as_str(), step.kind.as_str()))
        .collect();
    assert_eq!(keys, [("lint", "agent"), ("approve", "wait")]);
    assert_eq!(declared.steps[1].needs, ["lint"]);

    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join(&file_name), &source).expect("write");
    let catalog = discover_in(dir.path(), fixtures);
    let entry = catalog.runnable("outlined").unwrap_or_else(|| {
        panic!("a runnable entry: {catalog:#?}");
    });
    assert_eq!(entry.language.as_deref(), Some(runtime.language()));
    let graph = entry.outline.as_ref().expect("an outline graph");
    let nodes: Vec<&str> = graph
        .nodes
        .iter()
        .map(|node| node.step_key.as_str())
        .collect();
    assert_eq!(nodes, ["main", "main/lint", "main/approve"]);
    assert!(
        graph
            .nodes
            .iter()
            .all(|node| node.status == NodeStatus::Planned)
    );
    assert_eq!(graph.clusters.len(), 1);
    assert_eq!(graph.clusters[0].kind, ClusterKind::Script);
    assert!(graph.edges.iter().any(|edge| edge.kind == EdgeKind::Needs
        && edge.from.as_str() == "main/lint"
        && edge.to.as_str() == "main/approve"));
}

fn discover_in(dir: &Path, fixtures: &dyn Fixtures) -> bcode_workflow_models::Catalog {
    let mut scripts = ScriptRuntimes::new();
    scripts.register(fixtures.runtime());
    let request = DiscoveryRequest {
        roots: vec![DiscoveryRoot {
            path: dir.to_path_buf(),
            kind: RootKind::Workspace,
            tier: 0,
        }],
        scripts,
        script_limits: test_limits(),
        ..DiscoveryRequest::default()
    };
    discover(&request, &CelEvaluator::default())
}

/// [`Scenario::StaticDefinition`]: an exported definition reads exactly like its TOML, has the
/// same content hash, and round-trips through the canonical model.
///
/// # Panics
///
/// * When the exported definition differs from [`STATIC_TOML`]'s.
pub fn static_definition(fixtures: &dyn Fixtures) {
    let Some(source) = fixtures.source(Scenario::StaticDefinition) else {
        return;
    };
    let toml = representation::parse(STATIC_TOML, Format::Toml).expect("toml");
    let dir = tempfile::tempdir().expect("tempdir");
    let file_name = format!("conformance-static.workflow.{}", fixtures.extension());
    std::fs::write(dir.path().join(&file_name), &source).expect("write");
    let catalog = discover_in(dir.path(), fixtures);
    let entry = catalog
        .named("conformance-static")
        .next()
        .unwrap_or_else(|| panic!("an entry: {catalog:#?}"));
    assert_eq!(
        entry.readiness,
        Readiness::Ready,
        "{:#?}",
        entry.diagnostics
    );
    let exported = entry.definition.clone().expect("a definition");
    assert_eq!(exported, toml.workflow);
    assert_eq!(entry.hash.as_deref(), Some(toml.hash().as_str()));
    for format in Format::ALL {
        let text = representation::to_string(&exported, format).expect("write");
        let back = representation::parse(&text, format).expect("read back");
        assert_eq!(back.workflow, exported, "{format}");
    }
}

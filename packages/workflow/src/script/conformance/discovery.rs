//! Scenarios that load scripts and discover them.

use std::path::Path;
use std::time::{Duration, Instant};

use bcode_workflow_models::{
    ClusterKind, DiscoveryRoot, EdgeKind, Format, NodeStatus, Readiness, RootKind,
};

use super::{Fixtures, STATIC_TOML, Scenario, test_limits};
use crate::CelEvaluator;
use crate::catalog::{DiscoveryRequest, ScanLimits, discover};
use crate::representation;
use crate::script::{ScriptLimits, ScriptRuntimes, ScriptSource};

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
            path: dir.to_string_lossy().into_owned(),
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
    let exported = entry.workflow().expect("a definition");
    assert_eq!(exported, toml.workflow);
    assert_eq!(entry.hash.as_deref(), Some(toml.hash().as_str()));
    for format in Format::ALL {
        let text = representation::to_string(&exported, format).expect("write");
        let back = representation::parse(&text, format).expect("read back");
        assert_eq!(back.workflow, exported, "{format}");
    }
}

/// Discovery stays bounded whatever module scope does.
///
/// [`Scenario::ModuleTimeLimit`], [`Scenario::ModuleMemoryLimit`] and
/// [`Scenario::ModuleLargeExport`] are loaded under discovery's own tight limits and a total
/// time budget. Each such file is cataloged as invalid with a diagnostic naming the bound, and
/// discovery finishes.
///
/// # Panics
///
/// * When discovery runs past its bounds or misreports a breached one.
pub fn discovery_is_bounded(fixtures: &dyn Fixtures) {
    let (Some(spin), Some(hoard), Some(large)) = (
        fixtures.source(Scenario::ModuleTimeLimit),
        fixtures.source(Scenario::ModuleMemoryLimit),
        fixtures.source(Scenario::ModuleLargeExport),
    ) else {
        return;
    };

    // Per-file limits: memory and export size, with time to spare.
    let catalog = discover_files(
        fixtures,
        &[("hoard", &hoard), ("large", &large)],
        ScanLimits::default(),
        ScriptLimits::discovery(),
    );
    assert_eq!(invalid_codes(&catalog, "hoard"), ["script_memory_limit"]);
    assert_eq!(invalid_codes(&catalog, "large"), ["export_too_large"]);

    // Time, per file and in total: every spin uses at least its deadline, so at most three
    // fit the budget and the fourth is never loaded.
    let budget = Duration::from_millis(250);
    let started = Instant::now();
    let catalog = discover_files(
        fixtures,
        &[
            ("spin-1", &spin),
            ("spin-2", &spin),
            ("spin-3", &spin),
            ("spin-4", &spin),
        ],
        ScanLimits {
            max_script_time: budget,
            ..ScanLimits::default()
        },
        ScriptLimits {
            max_execution: Duration::from_millis(100),
            ..ScriptLimits::discovery()
        },
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed < budget + Duration::from_secs(2),
        "discovery took {elapsed:?}"
    );
    assert_eq!(invalid_codes(&catalog, "spin-1"), ["script_time_limit"]);
    for name in ["spin-2", "spin-3"] {
        let codes = invalid_codes(&catalog, name);
        assert!(
            codes == ["script_time_limit"] || codes == ["discovery_budget_exhausted"],
            "{name}: {codes:?}"
        );
    }
    assert_eq!(
        invalid_codes(&catalog, "spin-4"),
        ["discovery_budget_exhausted"]
    );
}

fn discover_files(
    fixtures: &dyn Fixtures,
    files: &[(&str, &String)],
    limits: ScanLimits,
    script_limits: ScriptLimits,
) -> bcode_workflow_models::Catalog {
    let dir = tempfile::tempdir().expect("tempdir");
    for (name, source) in files {
        let path = dir
            .path()
            .join(format!("{name}.workflow.{}", fixtures.extension()));
        std::fs::write(path, source).expect("write");
    }
    let mut scripts = ScriptRuntimes::new();
    scripts.register(fixtures.runtime());
    let request = DiscoveryRequest {
        roots: vec![DiscoveryRoot {
            path: dir.path().to_string_lossy().into_owned(),
            kind: RootKind::Workspace,
            tier: 0,
        }],
        limits,
        scripts,
        script_limits,
        ..DiscoveryRequest::default()
    };
    discover(&request, &CelEvaluator::default())
}

/// The diagnostic codes of the invalid entry `name`.
fn invalid_codes(catalog: &bcode_workflow_models::Catalog, name: &str) -> Vec<String> {
    let entry = catalog
        .named(name)
        .next()
        .unwrap_or_else(|| panic!("an entry for {name}: {catalog:#?}"));
    assert_eq!(entry.readiness, Readiness::Invalid, "{name}");
    entry
        .diagnostics
        .iter()
        .map(|diagnostic| diagnostic.code.clone())
        .collect()
}

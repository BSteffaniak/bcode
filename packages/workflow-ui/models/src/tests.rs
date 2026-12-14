use std::path::PathBuf;

use serde_json::json;

use crate::workflow::{
    Catalog, CatalogEntry, DiscoveryRoot, Format, PackageExport, Readiness, RootKind, RunId,
    SignalKey, Step, StepKey, StepKind, TaskId, TemplateSource, WaitStep, Workflow,
};
use crate::{AbortTarget, CatalogSnapshot, FeedState, SignalTarget, TaskTarget, approval_value};

fn workflow() -> Workflow {
    Workflow::new(
        "deploy",
        vec![Step::new(
            "approve".into(),
            StepKind::Wait(WaitStep {
                signal: "approval".into(),
                signal_key: None,
                schema: None,
                prompt: None,
                on_timeout: crate::workflow::TimeoutBehavior::Fail,
            }),
        )],
    )
}

fn entry(tier: u32) -> CatalogEntry {
    let definition = workflow();
    CatalogEntry {
        name: definition.name.clone(),
        path: Some(PathBuf::from("deploy.workflow.toml")),
        format: Some(Format::Toml),
        language: None,
        tier,
        package: None,
        template: None,
        hash: None,
        readiness: Readiness::Ready,
        diagnostics: Vec::new(),
        outline: Some(crate::workflow::outline(&definition)),
        definition: Some(definition),
    }
}

#[test]
fn sources_are_named_by_template_package_or_root_tier() {
    let roots = vec![
        DiscoveryRoot {
            path: PathBuf::from("/w/.bcode/workflows"),
            kind: RootKind::WorkspaceBcode,
            tier: 0,
        },
        DiscoveryRoot {
            path: PathBuf::from("/c/workflows"),
            kind: RootKind::Config,
            tier: 3,
        },
    ];
    let mut packaged = entry(3);
    packaged.package = Some(PackageExport {
        package: "release".into(),
        version: "1".into(),
        export: "deploy".into(),
        member: "deploy.workflow.toml".into(),
    });
    let mut templated = entry(9);
    templated.template = Some(TemplateSource {
        plugin: "git".into(),
    });
    let snapshot = CatalogSnapshot::new(Catalog {
        entries: vec![entry(0), entry(3), entry(7), packaged, templated],
        ..Catalog::default()
    })
    .with_roots(roots);
    let sources: Vec<String> = snapshot
        .entries()
        .iter()
        .map(|entry| snapshot.source_of(entry))
        .collect();
    assert_eq!(
        sources,
        [
            "workspace_bcode",
            "config",
            "tier:7",
            "package:release",
            "template:git"
        ]
    );
}

#[test]
fn snapshots_serialize_as_the_core_catalog_plus_roots() {
    let snapshot = CatalogSnapshot::new(Catalog {
        entries: vec![entry(0)],
        ..Catalog::default()
    });
    let value = serde_json::to_value(&snapshot).unwrap();
    assert_eq!(value["entries"][0]["readiness"], "ready");
    assert!(value.get("roots").is_none());
    assert_eq!(
        serde_json::from_value::<CatalogSnapshot>(value).unwrap(),
        snapshot
    );
}

#[test]
fn targets_and_feed_states_round_trip_through_json() {
    let target = SignalTarget {
        run: RunId::new("r1"),
        task: TaskTarget::Step(StepKey::new("approve")),
        key: SignalKey::new("approval", "approve"),
    };
    let text = serde_json::to_string(&target).unwrap();
    assert_eq!(serde_json::from_str::<SignalTarget>(&text).unwrap(), target);

    let abort = AbortTarget::Task {
        run: RunId::new("r1"),
        task: TaskId(4),
    };
    let value = serde_json::to_value(&abort).unwrap();
    assert_eq!(value, json!({"type": "task", "run": "r1", "task": 4}));

    let state = FeedState::Disconnected {
        reason: "daemon stopped".into(),
    };
    let value = serde_json::to_value(&state).unwrap();
    assert_eq!(
        value,
        json!({"state": "disconnected", "reason": "daemon stopped"})
    );
    assert_eq!(state.reason(), Some("daemon stopped"));
}

#[test]
fn approval_values_are_objects() {
    assert_eq!(approval_value(true), json!({"approved": true}));
    assert_eq!(approval_value(false), json!({"approved": false}));
}

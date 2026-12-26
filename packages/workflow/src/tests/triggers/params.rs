//! Parameters mappings: one template bound by several triggers, each mapping its events to
//! different parameters, checked against the template's schemas when bound.

use std::sync::Arc;

use bcode_workflow_models::{
    ConfiguredBinding, Schema, TriggerBinding, TriggerEventOutcome, Workflow,
};
use serde_json::{Value, json};

use super::support::{Source, run_input, runs, sources, trigger_engine};
use crate::clock::ManualClock;
use crate::expr::CelEvaluator;
use crate::tests::support::{Backend, START, Store};
use crate::validate::validate_workflow;

/// A template: its parameters name the environment and optionally `canary`, and nothing else.
fn deploy_template() -> Workflow {
    let mut workflow = Workflow::new("deploy", Vec::new());
    workflow.params = Some(Schema(json!({
        "type": "object",
        "required": ["env"],
        "additionalProperties": false,
        "properties": {
            "env": {"type": "string"},
            "canary": {"type": "boolean"}
        }
    })));
    workflow
}

fn configured(name: &str, binding: TriggerBinding) -> ConfiguredBinding {
    ConfiguredBinding {
        workflow: "deploy".into(),
        binding: TriggerBinding {
            name: Some(name.into()),
            ..binding
        },
    }
}

fn signal(name: &str) -> TriggerBinding {
    TriggerBinding::new("signal", json!({ "name": name }))
}

async fn params_of(store: &Store, run: &bcode_workflow_models::RunId) -> Value {
    let record = store
        .storage
        .run(run)
        .await
        .expect("run")
        .expect("run exists");
    store
        .storage
        .task(run, record.root_task)
        .await
        .expect("root")
        .expect("root exists")
        .input["scope"]["params"]
        .clone()
}

/// Bindings of the template: two that map parameters differently, and four that cannot work.
fn deploy_bindings() -> Vec<ConfiguredBinding> {
    vec![
        configured(
            "staging",
            signal("push").with_params("{'env': 'staging', 'canary': event.canary}"),
        ),
        configured(
            "release",
            signal("release")
                .with_params("{'env': 'prod'}")
                .with_input("{'tag': event.tag}"),
        ),
        configured("unmapped", signal("unmapped")),
        configured(
            "wrong-keys",
            signal("wrong").with_params("{'region': event.region}"),
        ),
        configured("wrong-type", signal("wrong").with_params("{'env': 1}")),
        configured(
            "out-of-scope",
            signal("wrong").with_params("{'env': input.env}"),
        ),
    ]
}

async fn one_template_binds_with_different_mappings(backend: Backend) {
    let store = Store::new(backend).await;
    let engine = trigger_engine(
        Arc::clone(&store.storage),
        "a",
        &ManualClock::new(START),
        &Arc::new(Source::default()),
    );
    let bindings = deploy_bindings();
    let diagnostics = engine
        .bind_triggers(&sources(&[deploy_template()]), &bindings)
        .await
        .expect("bind");
    let mut findings: Vec<(String, String)> = diagnostics
        .into_iter()
        .map(|diagnostic| {
            let binding = diagnostic
                .message
                .split(':')
                .next()
                .unwrap_or_default()
                .trim_start_matches("binding ")
                .to_owned();
            (binding, diagnostic.code)
        })
        .collect();
    findings.sort();
    assert_eq!(
        findings,
        [
            ("deploy#out-of-scope", "unknown_variable"),
            ("deploy#unmapped", "trigger_params_required"),
            ("deploy#wrong-keys", "trigger_mapping_mismatch"),
            ("deploy#wrong-keys", "trigger_mapping_mismatch"),
            ("deploy#wrong-type", "trigger_mapping_mismatch"),
        ]
        .map(|(binding, code)| (binding.to_owned(), code.to_owned()))
    );

    engine.supervise_triggers().await.expect("supervise");
    let staging = engine
        .emit_trigger_event("push", "p1", json!({ "canary": true }))
        .await
        .expect("emit");
    let release = engine
        .emit_trigger_event("release", "r1", json!({ "tag": "v1" }))
        .await
        .expect("emit");
    let staging_run = staging[0].outcome.run_id().expect("a run").clone();
    let release_run = release[0].outcome.run_id().expect("a run").clone();
    assert_eq!(
        params_of(&store, &staging_run).await,
        json!({ "env": "staging", "canary": true })
    );
    assert_eq!(
        params_of(&store, &release_run).await,
        json!({ "env": "prod" })
    );
    let admitted = runs(&*store.storage).await;
    let release_record = admitted
        .iter()
        .find(|run| run.id == release_run)
        .expect("release run");
    assert_eq!(
        run_input(&*store.storage, release_record).await,
        json!({ "tag": "v1" })
    );

    // Parameters that only an event can get wrong are checked when it arrives: the event is
    // consumed without a run, and the reason says why.
    let rejected = engine
        .emit_trigger_event("push", "p2", json!({ "canary": "yes" }))
        .await
        .expect("emit");
    assert!(
        matches!(
            &rejected[0].outcome,
            TriggerEventOutcome::Rejected { reason } if reason.contains("parameters")
        ),
        "{:?}",
        rejected[0].outcome
    );
    assert_eq!(runs(&*store.storage).await.len(), 2);
    engine.stop_triggers().await.expect("stop");
}

#[test]
fn declared_bindings_are_checked_against_the_definitions_schemas() {
    let mut workflow = deploy_template();
    workflow.input = Some(Schema(json!({
        "type": "object",
        "required": ["tag"],
        "properties": {"tag": {"type": "string"}}
    })));
    workflow.triggers = vec![
        signal("ok")
            .named("ok")
            .with_input("{'tag': event.tag}")
            .with_params("{'env': event.env}"),
        signal("no-tag")
            .named("no-tag")
            .with_input("{'ref': event.ref}")
            .with_params("{'env': 'prod'}"),
        signal("no-params").named("no-params"),
    ];
    let diagnostics = validate_workflow(&workflow, &CelEvaluator::default());
    let mut found: Vec<(&str, &str)> = diagnostics
        .iter()
        .filter(|diagnostic| {
            diagnostic
                .field
                .as_deref()
                .is_some_and(|field| field.starts_with("triggers"))
        })
        .map(|diagnostic| {
            (
                diagnostic.code.as_str(),
                diagnostic.field.as_deref().unwrap_or(""),
            )
        })
        .collect();
    found.sort_unstable();
    assert_eq!(
        found,
        [
            ("trigger_mapping_mismatch", "triggers[1].input"),
            ("trigger_params_required", "triggers[2].params"),
        ]
    );
}

async fn a_binding_maps_events_to_the_runs_working_directory(backend: Backend) {
    let store = Store::new(backend).await;
    let engine = trigger_engine(
        Arc::clone(&store.storage),
        "a",
        &ManualClock::new(START),
        &Arc::new(Source::default()),
    );
    let mut workflow = Workflow::new("review", Vec::new());
    workflow.triggers = vec![
        signal("commit")
            .named("commit")
            .with_working_directory("event.repo"),
    ];
    let diagnostics = engine
        .bind_triggers(&sources(&[workflow]), &[])
        .await
        .expect("bind");
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    engine.supervise_triggers().await.expect("supervise");
    let admitted = engine
        .emit_trigger_event("commit", "c1", json!({ "repo": "/src/app" }))
        .await
        .expect("emit");
    let run = admitted[0].outcome.run_id().expect("a run").clone();
    let record = store.storage.run(&run).await.expect("run").expect("exists");
    assert_eq!(
        record.working_directory,
        Some(std::path::PathBuf::from("/src/app"))
    );
    let relative = engine
        .emit_trigger_event("commit", "c2", json!({ "repo": "src/app" }))
        .await
        .expect("emit");
    assert!(
        matches!(
            &relative[0].outcome,
            TriggerEventOutcome::Rejected { reason } if reason.contains("absolute path")
        ),
        "{:?}",
        relative[0].outcome
    );
    engine.stop_triggers().await.expect("stop");
}

both_backends!(
    one_template_binds_with_different_mappings,
    a_binding_maps_events_to_the_runs_working_directory,
);

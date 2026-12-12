//! Binding validation diagnostics, kind registration and binding resolution.

use std::sync::Arc;

use bcode_workflow_models::{
    ConfiguredBinding, Diagnostic, Severity, TriggerBinding, TriggerHealth, Workflow,
};
use serde_json::{Value, json};

use super::support::{Source, WatcherKind, health_of, kinds, sources, trigger_engine};
use crate::clock::ManualClock;
use crate::error::EngineError;
use crate::expr::CelEvaluator;
use crate::tests::support::{Backend, START, Store};
use crate::trigger::{
    BoundTrigger, TriggerError, TriggerHandle, TriggerKind, TriggerKinds, TriggerSink,
};
use crate::validate::{validate_workflow, validate_workflow_with};

/// The findings about trigger bindings.
fn findings(diagnostics: &[Diagnostic]) -> Vec<(Severity, &str, &str)> {
    let mut found: Vec<_> = diagnostics
        .iter()
        .filter(|diagnostic| {
            diagnostic
                .field
                .as_deref()
                .is_some_and(|field| field.starts_with("triggers"))
        })
        .map(|diagnostic| {
            (
                diagnostic.severity,
                diagnostic.code.as_str(),
                diagnostic.field.as_deref().unwrap_or(""),
            )
        })
        .collect();
    found.sort_unstable();
    found
}

fn with_triggers(triggers: Vec<TriggerBinding>) -> Workflow {
    let mut workflow = Workflow::new("triggered", Vec::new());
    workflow.triggers = triggers;
    workflow
}

#[test]
fn binding_problems_are_reported_with_codes_and_fields() {
    let workflow = with_triggers(vec![
        TriggerBinding::new("cron", json!({ "schedule": "not a cron" })).named("bad-schedule"),
        TriggerBinding::new("cron", json!({})).named("no-schedule"),
        TriggerBinding::new(
            "cron",
            json!({ "schedule": "0 * * * *", "timezone": "Mars/Olympus" }),
        )
        .named("bad-zone"),
        TriggerBinding::new("git", json!({ "ref": "main" })).named("repo"),
        TriggerBinding::new("signal", Value::Null)
            .named("scoped")
            .with_input("input.x"),
        TriggerBinding::new("signal", Value::Null)
            .named("broken")
            .with_input("event.("),
        TriggerBinding::new("manual", Value::Null),
        TriggerBinding::new("manual", json!({ "extra": true })),
        TriggerBinding::new("signal", Value::Null).named("bad name"),
        TriggerBinding::new("", Value::Null).named("kindless"),
    ]);
    let diagnostics = validate_workflow(&workflow, &CelEvaluator::default());
    assert_eq!(
        findings(&diagnostics),
        [
            (Severity::Error, "duplicate_trigger", "triggers[7].name"),
            (Severity::Error, "invalid_expression", "triggers[5].input"),
            (Severity::Error, "invalid_trigger", "triggers[9].kind"),
            (
                Severity::Error,
                "invalid_trigger_config",
                "triggers[0].config"
            ),
            (
                Severity::Error,
                "invalid_trigger_config",
                "triggers[1].config"
            ),
            (
                Severity::Error,
                "invalid_trigger_config",
                "triggers[2].config"
            ),
            (
                Severity::Error,
                "invalid_trigger_config",
                "triggers[7].config"
            ),
            (Severity::Error, "invalid_trigger_name", "triggers[8].name"),
            (Severity::Error, "unknown_variable", "triggers[4].input"),
            (
                Severity::Warning,
                "unknown_trigger_kind",
                "triggers[3].kind"
            ),
        ]
    );
}

#[test]
fn valid_bindings_have_no_findings_and_plugin_kinds_validate_their_config() {
    let workflow = with_triggers(vec![
        TriggerBinding::new("manual", Value::Null),
        TriggerBinding::new(
            "cron",
            json!({
                "schedule": "0 9 * * MON-FRI",
                "timezone": "America/New_York",
                "missed": "all",
                "max_catch_up": 3
            }),
        )
        .with_input("{'at': event.scheduled_at, 'binding': trigger.binding}"),
        TriggerBinding::new("signal", json!({ "webhook": true })).named("hook"),
        TriggerBinding::new("watch", json!({ "batch": 0 })).named("repo"),
    ]);
    let evaluator = CelEvaluator::default();
    let builtin = validate_workflow(&workflow, &evaluator);
    assert_eq!(
        findings(&builtin),
        [(
            Severity::Warning,
            "unknown_trigger_kind",
            "triggers[3].kind"
        )]
    );
    let registry = kinds(&Arc::new(Source::default()), "a");
    assert_eq!(
        findings(&validate_workflow_with(&workflow, &evaluator, &registry)),
        [(
            Severity::Error,
            "invalid_trigger_config",
            "triggers[3].config"
        )]
    );
}

#[derive(Debug)]
struct Future;

#[async_trait::async_trait]
impl TriggerKind for Future {
    fn kind(&self) -> &'static str {
        "future"
    }

    fn contract_version(&self) -> u32 {
        2
    }

    fn config_schema(&self) -> Value {
        json!({})
    }

    async fn start(
        &self,
        _binding: &BoundTrigger,
        _cursor: Option<Value>,
        _sink: TriggerSink,
    ) -> Result<TriggerHandle, TriggerError> {
        Ok(TriggerHandle::idle())
    }
}

#[test]
fn kinds_register_once_under_the_current_contract() {
    let mut registry = TriggerKinds::with_builtins();
    assert_eq!(
        registry.names().collect::<Vec<_>>(),
        ["cron", "manual", "signal"]
    );
    let watcher = Arc::new(WatcherKind {
        source: Arc::new(Source::default()),
        owner: "a".into(),
    });
    registry.register(watcher.clone()).expect("register");
    assert!(matches!(
        registry.register(watcher),
        Err(TriggerError::Registration { .. })
    ));
    assert!(matches!(
        registry.register(Arc::new(Future)),
        Err(TriggerError::Registration { .. })
    ));
}

async fn bindings_resolve_from_definitions_and_configuration(backend: Backend) {
    let store = Store::new(backend).await;
    let engine = trigger_engine(
        Arc::clone(&store.storage),
        "a",
        &ManualClock::new(START),
        &Arc::new(Source::default()),
    );
    let mut nightly = Workflow::new("nightly", Vec::new());
    nightly
        .triggers
        .push(TriggerBinding::new("cron", json!({ "schedule": "0 3 * * *" })).named("nightly"));
    let mut broken = Workflow::new("broken", Vec::new());
    broken.triggers.push(TriggerBinding::new("cron", json!({})));
    let configured = [
        ConfiguredBinding {
            workflow: "nightly".into(),
            binding: TriggerBinding::new("signal", json!({ "name": "rerun-nightly" }))
                .named("rerun"),
        },
        ConfiguredBinding {
            workflow: "nightly".into(),
            binding: TriggerBinding::new("signal", Value::Null).named("nightly"),
        },
        ConfiguredBinding {
            workflow: "absent".into(),
            binding: TriggerBinding::new("manual", Value::Null),
        },
        ConfiguredBinding {
            workflow: "nightly".into(),
            binding: TriggerBinding::new("fs", Value::Null).named("files"),
        },
    ];
    let diagnostics = engine
        .bind_triggers(&sources(&[nightly, broken]), &configured)
        .await
        .expect("bind");
    let mut codes: Vec<&str> = diagnostics
        .iter()
        .map(|diagnostic| diagnostic.code.as_str())
        .collect();
    codes.sort_unstable();
    assert_eq!(
        codes,
        [
            "duplicate_trigger",
            "invalid_trigger_config",
            "unknown_trigger_kind",
            "unknown_trigger_workflow"
        ]
    );
    let ids: Vec<String> = engine
        .trigger_bindings()
        .into_iter()
        .map(|bound| bound.id.as_str().to_owned())
        .collect();
    assert_eq!(
        ids,
        [
            "broken#cron",
            "nightly#files",
            "nightly#nightly",
            "nightly#rerun"
        ]
    );
    engine.supervise_triggers().await.expect("pass");
    assert!(matches!(
        health_of(&engine, "broken#cron").await,
        TriggerHealth::Failed { .. }
    ));
    assert!(matches!(
        health_of(&engine, "nightly#files").await,
        TriggerHealth::Failed { error } if error.contains("fs")
    ));
    assert_eq!(
        health_of(&engine, "nightly#rerun").await,
        TriggerHealth::Running
    );
    let emitted = engine
        .emit_trigger_event("rerun-nightly", "manual-1", Value::Null)
        .await
        .expect("emit");
    assert!(emitted[0].outcome.run_id().is_some());

    // A definition with invalid bindings is not admitted.
    let mut invalid = Workflow::new("invalid", Vec::new());
    invalid
        .triggers
        .push(TriggerBinding::new("cron", json!({})));
    assert!(matches!(
        engine
            .submit(crate::tests::support::submission(invalid, Value::Null))
            .await,
        Err(EngineError::Validation(_))
    ));
    engine.stop_triggers().await.expect("stop");
}

both_backends!(bindings_resolve_from_definitions_and_configuration);

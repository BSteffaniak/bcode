//! Signals and webhooks: idempotent emission, fan-out by name, rejected inputs and webhook
//! terms.

use std::sync::Arc;

use bcode_workflow_models::{
    Schema, TriggerBinding, TriggerEventOutcome, TriggerHealth, WebhookDelivery, Workflow,
};
use serde_json::{Value, json};

use super::support::{Source, cursor_of, health_of, runs, sources, status_of, trigger_engine};
use crate::Engine;
use crate::clock::ManualClock;
use crate::tests::support::{Backend, START, Store};
use crate::trigger::TriggerError;

fn deploy() -> Workflow {
    let mut workflow = Workflow::new("deploy-flow", Vec::new());
    workflow.input = Some(Schema(json!({
        "type": "object",
        "required": ["ref"],
        "properties": {"ref": {"type": "string"}}
    })));
    workflow.triggers = vec![
        TriggerBinding::new("signal", Value::Null)
            .named("deploy")
            .with_input("{'ref': event.ref}"),
        TriggerBinding::new("manual", Value::Null),
    ];
    workflow
}

fn audit() -> Workflow {
    let mut workflow = Workflow::new("audit", Vec::new());
    workflow
        .triggers
        .push(TriggerBinding::new("signal", json!({ "name": "deploy" })));
    workflow
}

fn hook() -> Workflow {
    let mut workflow = Workflow::new("hook", Vec::new());
    workflow.triggers.push(
        TriggerBinding::new("signal", json!({ "webhook": true }))
            .named("github")
            .with_input("{'body': event.body, 'event': trigger.event_id}"),
    );
    workflow
}

async fn engine(store: &Store) -> Engine {
    let engine = trigger_engine(
        Arc::clone(&store.storage),
        "a",
        &ManualClock::new(START),
        &Arc::new(Source::default()),
    );
    let diagnostics = engine
        .bind_triggers(&sources(&[deploy(), audit(), hook()]), &[])
        .await
        .expect("bind");
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    engine
}

fn outcomes(emitted: &[crate::EmittedEvent]) -> Vec<(String, TriggerEventOutcome)> {
    let mut outcomes: Vec<_> = emitted
        .iter()
        .map(|event| (event.binding.as_str().to_owned(), event.outcome.clone()))
        .collect();
    outcomes.sort_by(|left, right| left.0.cmp(&right.0));
    outcomes
}

fn run_of(outcome: &TriggerEventOutcome) -> bcode_workflow_models::RunId {
    outcome.run_id().expect("a run").clone()
}

async fn signals_are_idempotent_and_fan_out_by_name(backend: Backend) {
    let store = Store::new(backend).await;
    let engine = engine(&store).await;
    engine.supervise_triggers().await.expect("supervise");
    assert_eq!(
        health_of(&engine, "deploy-flow#deploy").await,
        TriggerHealth::Running
    );

    let first = outcomes(
        &engine
            .emit_trigger_event("deploy", "e1", json!({ "ref": "main" }))
            .await
            .expect("emit"),
    );
    assert_eq!(first.len(), 2, "both bindings named deploy receive it");
    assert!(
        first
            .iter()
            .all(|(_, outcome)| matches!(outcome, TriggerEventOutcome::Admitted { .. }))
    );
    let again = outcomes(
        &engine
            .emit_trigger_event("deploy", "e1", json!({ "ref": "main" }))
            .await
            .expect("emit again"),
    );
    for ((binding, before), (_, after)) in first.iter().zip(&again) {
        assert!(
            matches!(after, TriggerEventOutcome::Existing { .. }),
            "{binding}: {after:?}"
        );
        assert_eq!(run_of(before), run_of(after));
    }
    let by_id = engine
        .emit_trigger_event("deploy-flow#deploy", "e1", json!({ "ref": "main" }))
        .await
        .expect("emit by binding");
    assert_eq!(by_id.len(), 1);
    assert_eq!(run_of(&by_id[0].outcome), run_of(&first[1].1));
    assert_eq!(runs(&*store.storage).await.len(), 2);

    let rejected = outcomes(
        &engine
            .emit_trigger_event("deploy", "e2", json!({ "wrong": 1 }))
            .await
            .expect("emit e2"),
    );
    assert!(matches!(
        rejected[0].1,
        TriggerEventOutcome::Admitted { .. }
    ));
    assert!(
        matches!(&rejected[1].1, TriggerEventOutcome::Rejected { reason } if reason.contains("input mapping")),
        "{rejected:?}"
    );
    assert_eq!(
        cursor_of(&*store.storage, "deploy-flow#deploy").await,
        Some(json!({ "last_event": "e2" })),
        "a rejected event is still consumed"
    );
    let status = status_of(&engine, "deploy-flow#deploy").await;
    assert_eq!(
        status.last_event.map(|event| event.event_id),
        Some("e2".to_owned())
    );

    assert!(matches!(
        engine
            .emit_trigger_event("missing", "e3", Value::Null)
            .await,
        Err(TriggerError::UnknownSignal(_))
    ));
    assert!(matches!(
        engine
            .emit_trigger_event("deploy-flow#manual", "e3", Value::Null)
            .await,
        Err(TriggerError::NotExternal(_))
    ));
}

fn delivery(id: Option<&str>, verified: bool) -> WebhookDelivery {
    WebhookDelivery {
        delivery_id: id.map(str::to_owned),
        content_type: Some("application/json".into()),
        headers: [("x-github-event".to_owned(), "push".to_owned())].into(),
        body: json!({ "ref": "refs/heads/main" }),
        token_verified: verified,
    }
}

async fn webhooks_follow_their_binding_terms(backend: Backend) {
    let store = Store::new(backend).await;
    let engine = engine(&store).await;
    let unverified = engine
        .emit_webhook("github", delivery(Some("d1"), false))
        .await
        .expect("deliver");
    assert!(matches!(
        unverified[0].outcome,
        TriggerEventOutcome::Rejected { .. }
    ));
    assert_eq!(cursor_of(&*store.storage, "hook#github").await, None);

    let admitted = engine
        .emit_webhook("github", delivery(Some("d1"), true))
        .await
        .expect("deliver");
    let run = run_of(&admitted[0].outcome);
    let redelivered = engine
        .emit_webhook("github", delivery(Some("d1"), true))
        .await
        .expect("redeliver");
    assert_eq!(run_of(&redelivered[0].outcome), run);
    let record = store.storage.run(&run).await.expect("run").expect("exists");
    let input = super::support::run_input(&*store.storage, &record).await;
    assert_eq!(
        input,
        json!({ "body": { "ref": "refs/heads/main" }, "event": "d1" })
    );

    let anonymous = engine
        .emit_webhook("github", delivery(None, true))
        .await
        .expect("deliver without an id");
    let again = engine
        .emit_webhook("github", delivery(None, true))
        .await
        .expect("deliver without an id again");
    assert!(matches!(
        again[0].outcome,
        TriggerEventOutcome::Existing { .. }
    ));
    assert_eq!(run_of(&anonymous[0].outcome), run_of(&again[0].outcome));

    assert!(matches!(
        engine
            .emit_webhook("deploy", delivery(Some("d2"), true))
            .await,
        Err(TriggerError::NotExternal(_))
    ));
}

both_backends!(
    signals_are_idempotent_and_fan_out_by_name,
    webhooks_follow_their_binding_terms,
);

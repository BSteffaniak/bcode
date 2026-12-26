//! The supervisor: restarts with backoff, binding changes, and one owner per binding across
//! engines sharing a store.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use bcode_workflow_models::{Schema, TriggerEventOutcome, TriggerHealth, Workflow};
use serde_json::json;

use super::support::{
    Source, cursor_of, eventually, health_of, keys, sources, status_of, trigger_engine,
    trigger_engine_on, trigger_engine_with, watched,
};
use crate::Engine;
use crate::clock::ManualClock;
use crate::registry::TaskRegistry;
use crate::tests::support::{Backend, START, Store, TTL, config, plugin};
use crate::trigger::TriggerBackoff;

const BINDING: &str = "watched#repo";

fn backoff_engine(store: &Store, clock: &ManualClock, source: &Arc<Source>) -> Engine {
    let mut config = config("a");
    config.trigger_backoff = TriggerBackoff {
        initial_ms: 1_000,
        max_ms: 4_000,
    };
    trigger_engine_with(Arc::clone(&store.storage), config, clock, source)
}

async fn wait_for_cursor(store: &Store, seq: u64) {
    let storage = Arc::clone(&store.storage);
    eventually(&format!("the cursor to reach {seq}"), || {
        let storage = Arc::clone(&storage);
        async move { cursor_of(&*storage, BINDING).await == Some(json!({ "seq": seq })) }
    })
    .await;
}

fn backoff(health: &TriggerHealth) -> (u32, u64) {
    match health {
        TriggerHealth::Backoff {
            attempt, retry_at, ..
        } => (*attempt, retry_at.0),
        other => panic!("expected backoff, found {other:?}"),
    }
}

async fn failed_triggers_restart_with_backoff(backend: Backend) {
    let store = Store::new(backend).await;
    let clock = ManualClock::new(START);
    let source = Arc::new(Source::default());
    source.fail_starts.store(2, Ordering::SeqCst);
    let engine = backoff_engine(&store, &clock, &source);
    engine
        .bind_triggers(&sources(&[watched(json!({}))]), &[])
        .await
        .expect("bind");

    let pass = engine.supervise_triggers().await.expect("pass");
    assert_eq!((pass.started, pass.failed), (0, 1));
    assert_eq!(pass.next_wake, Some(START.plus_millis(1_000)));
    assert_eq!(
        backoff(&health_of(&engine, BINDING).await),
        (1, START.0 + 1_000)
    );
    engine.supervise_triggers().await.expect("early pass");
    assert_eq!(source.starts("a"), 1, "no restart before the backoff ends");

    clock.advance(1_000);
    engine.supervise_triggers().await.expect("pass");
    assert_eq!(
        backoff(&health_of(&engine, BINDING).await),
        (2, START.0 + 3_000)
    );
    clock.advance(2_000);
    let pass = engine.supervise_triggers().await.expect("pass");
    assert_eq!(pass.started, 1);
    assert_eq!(health_of(&engine, BINDING).await, TriggerHealth::Running);
    assert_eq!(status_of(&engine, BINDING).await.restarts, 2);

    // A trigger that fails after admitting an event was healthy: its backoff starts over.
    source.fail_runs.store(1, Ordering::SeqCst);
    source.push_many(3);
    wait_for_cursor(&store, 2).await;
    let probe = engine.clone();
    eventually("the failed handle to be noticed", || {
        let engine = probe.clone();
        async move { engine.supervise_triggers().await.expect("pass").failed == 1 }
    })
    .await;
    let now = crate::Clock::now(&clock);
    assert_eq!(
        backoff(&health_of(&engine, BINDING).await),
        (1, now.plus_millis(1_000).millis())
    );
    clock.advance(1_000);
    engine.supervise_triggers().await.expect("restart");
    wait_for_cursor(&store, 3).await;
    assert_eq!(
        keys(&*store.storage).await,
        [
            "trigger/watched#repo/changes-2",
            "trigger/watched#repo/changes-3"
        ],
        "the restarted watcher resumes from its cursor"
    );

    // Unbinding stops the handle and releases the lease.
    engine.bind_triggers(&[], &[]).await.expect("unbind");
    let pass = engine.supervise_triggers().await.expect("pass");
    assert_eq!(pass.stopped, 1);
    let lease = store
        .storage
        .trigger_lease(BINDING)
        .await
        .expect("lease")
        .expect("stored");
    assert!(lease.released);
    assert_eq!(engine.trigger_status().await.expect("status"), Vec::new());
}

async fn changed_configuration_restarts_the_handle(backend: Backend) {
    let store = Store::new(backend).await;
    let clock = ManualClock::new(START);
    let source = Arc::new(Source::default());
    let engine = trigger_engine(Arc::clone(&store.storage), "a", &clock, &source);
    engine
        .bind_triggers(&sources(&[watched(json!({}))]), &[])
        .await
        .expect("bind");
    engine.supervise_triggers().await.expect("pass");
    assert_eq!(source.starts("a"), 1);

    let mut renamed: Workflow = watched(json!({}));
    renamed.description = Some("same binding, new definition".into());
    engine
        .bind_triggers(&sources(&[renamed]), &[])
        .await
        .expect("rebind");
    let pass = engine.supervise_triggers().await.expect("pass");
    assert_eq!(
        (pass.started, pass.stopped),
        (0, 0),
        "only the target changed"
    );

    engine
        .bind_triggers(&sources(&[watched(json!({ "batch": 5 }))]), &[])
        .await
        .expect("reconfigure");
    let pass = engine.supervise_triggers().await.expect("pass");
    assert_eq!((pass.started, pass.stopped), (1, 1));
    assert_eq!(source.starts("a"), 2);
    engine.stop_triggers().await.expect("stop");
}

/// Supervise until a pass reports a failed trigger.
async fn until_failed(engine: &Engine) {
    eventually("the ended handle to be noticed", || {
        let engine = engine.clone();
        async move { engine.supervise_triggers().await.expect("pass").failed == 1 }
    })
    .await;
}

async fn a_panicked_trigger_is_shown_and_restarted(backend: Backend) {
    let store = Store::new(backend).await;
    let clock = ManualClock::new(START);
    let source = Arc::new(Source::default());
    source.panic_runs.store(1, Ordering::SeqCst);
    source.push_many(3);
    let engine = backoff_engine(&store, &clock, &source);
    engine
        .bind_triggers(&sources(&[watched(json!({}))]), &[])
        .await
        .expect("bind");
    until_failed(&engine).await;
    let health = health_of(&engine, BINDING).await;
    assert_eq!(backoff(&health), (1, START.0 + 1_000));
    assert!(
        matches!(&health, TriggerHealth::Backoff { error, .. } if error.contains("the watcher tripped")),
        "{health:?}"
    );
    clock.advance(1_000);
    engine.supervise_triggers().await.expect("restart");
    assert_eq!(health_of(&engine, BINDING).await, TriggerHealth::Running);
    wait_for_cursor(&store, 3).await;
    engine.stop_triggers().await.expect("stop");
}

async fn a_wrong_configuration_waits_for_its_change(backend: Backend) {
    let store = Store::new(backend).await;
    let clock = ManualClock::new(START);
    let source = Arc::new(Source::default());
    source.misconfigured_runs.store(1, Ordering::SeqCst);
    source.push_many(2);
    let engine = backoff_engine(&store, &clock, &source);
    engine
        .bind_triggers(&sources(&[watched(json!({}))]), &[])
        .await
        .expect("bind");
    until_failed(&engine).await;
    let failed = TriggerHealth::Failed {
        error: "no such stream".into(),
    };
    for _ in 0..3 {
        clock.advance(TTL);
        let pass = engine.supervise_triggers().await.expect("pass");
        assert_eq!((pass.started, pass.next_wake), (0, None));
        assert_eq!(health_of(&engine, BINDING).await, failed);
    }
    assert_eq!(source.starts("a"), 1, "the same configuration is not tried");
    let lease = store
        .storage
        .trigger_lease(BINDING)
        .await
        .expect("lease")
        .expect("stored");
    assert!(lease.released, "nothing runs under the lease");

    engine
        .bind_triggers(&sources(&[watched(json!({ "batch": 5 }))]), &[])
        .await
        .expect("reconfigure");
    engine.supervise_triggers().await.expect("pass");
    assert_eq!(source.starts("a"), 2);
    assert_eq!(health_of(&engine, BINDING).await, TriggerHealth::Running);
    engine.stop_triggers().await.expect("stop");
}

async fn events_wait_for_a_missing_step_kind(backend: Backend) {
    let store = Store::new(backend).await;
    let clock = ManualClock::new(START);
    let source = Arc::new(Source::default());
    let mut workflow = watched(json!({}));
    workflow.steps = vec![plugin("build", "echo", json!({}))];
    source.push_many(2);

    // The plugin that provides `test.echo` is off.
    let off = trigger_engine_on(
        Arc::clone(&store.storage),
        config("off"),
        &clock,
        &source,
        TaskRegistry::with_builtins(),
    );
    off.bind_triggers(&sources(&[workflow.clone()]), &[])
        .await
        .expect("bind");
    until_failed(&off).await;
    let health = health_of(&off, BINDING).await;
    assert!(
        matches!(&health, TriggerHealth::Backoff { error, .. }
            if error.contains("changes-2") && error.contains("step kind test.echo")
                && !error.contains("input")),
        "{health:?}"
    );
    assert_eq!(cursor_of(&*store.storage, BINDING).await, None);
    assert_eq!(keys(&*store.storage).await, Vec::<String>::new());
    off.stop_triggers().await.expect("stop");

    // On again: the event starts its run.
    let on = trigger_engine(Arc::clone(&store.storage), "on", &clock, &source);
    on.bind_triggers(&sources(&[workflow]), &[])
        .await
        .expect("bind");
    on.supervise_triggers().await.expect("pass");
    wait_for_cursor(&store, 2).await;
    assert_eq!(
        keys(&*store.storage).await,
        ["trigger/watched#repo/changes-2"]
    );
    on.stop_triggers().await.expect("stop");
}

async fn an_event_that_never_fits_is_dropped_and_shown(backend: Backend) {
    let store = Store::new(backend).await;
    let clock = ManualClock::new(START);
    let source = Arc::new(Source::default());
    let mut workflow = watched(json!({ "batch": 1 }));
    workflow.input = Some(Schema(json!({
        "type": "object",
        "properties": {"changes": {"type": "array", "items": {"type": "integer"}}}
    })));
    source.push(json!("not a number"));
    let engine = trigger_engine(Arc::clone(&store.storage), "a", &clock, &source);
    engine
        .bind_triggers(&sources(&[workflow]), &[])
        .await
        .expect("bind");
    engine.supervise_triggers().await.expect("pass");
    wait_for_cursor(&store, 1).await;
    let probe = engine.clone();
    eventually("the dropped event to be shown", || {
        let engine = probe.clone();
        async move {
            let status = status_of(&engine, BINDING).await;
            matches!(
                status.last_event.map(|event| event.outcome),
                Some(TriggerEventOutcome::Rejected { reason }) if reason.contains("the run input")
            )
        }
    })
    .await;
    assert_eq!(health_of(&engine, BINDING).await, TriggerHealth::Running);
    source.push(json!(1));
    wait_for_cursor(&store, 2).await;
    assert_eq!(
        keys(&*store.storage).await,
        ["trigger/watched#repo/changes-2"]
    );
    engine.stop_triggers().await.expect("stop");
}

both_backends!(
    a_panicked_trigger_is_shown_and_restarted,
    a_wrong_configuration_waits_for_its_change,
    events_wait_for_a_missing_step_kind,
    an_event_that_never_fits_is_dropped_and_shown,
    failed_triggers_restart_with_backoff,
    changed_configuration_restarts_the_handle,
);

#[tokio::test]
async fn one_engine_runs_a_binding_and_another_takes_over_on_expiry() {
    let store = Store::new(Backend::Sqlite).await;
    let other = store.reopen().await;
    let clock = ManualClock::new(START);
    let source = Arc::new(Source::default());
    let a = trigger_engine(Arc::clone(&store.storage), "a", &clock, &source);
    let b = trigger_engine(Arc::clone(&other.storage), "b", &clock, &source);
    for engine in [&a, &b] {
        engine
            .bind_triggers(&sources(&[watched(json!({}))]), &[])
            .await
            .expect("bind");
        engine.supervise_triggers().await.expect("pass");
    }
    assert_eq!(health_of(&a, BINDING).await, TriggerHealth::Running);
    assert_eq!(
        health_of(&b, BINDING).await,
        TriggerHealth::Standby {
            holder: Some("a".into())
        }
    );
    source.push_many(2);
    wait_for_cursor(&store, 2).await;

    // The owner dies without releasing its lease.
    drop(a);
    source.push(json!(2));
    let pass = b.supervise_triggers().await.expect("pass");
    assert_eq!(pass.started, 0, "the lease has not expired");
    assert_eq!(pass.next_wake, Some(START.plus_millis(TTL)));

    clock.advance(TTL);
    let pass = b.supervise_triggers().await.expect("takeover");
    assert_eq!(pass.started, 1);
    assert_eq!(health_of(&b, BINDING).await, TriggerHealth::Running);
    wait_for_cursor(&other, 3).await;
    assert_eq!((source.starts("a"), source.starts("b")), (1, 1));
    assert_eq!(
        keys(&*other.storage).await,
        [
            "trigger/watched#repo/changes-2",
            "trigger/watched#repo/changes-3"
        ]
    );
    let lease = other
        .storage
        .trigger_lease(BINDING)
        .await
        .expect("lease")
        .expect("stored");
    assert_eq!((lease.owner.as_str(), lease.epoch), ("b", 2));
    b.stop_triggers().await.expect("stop");
}

#[test]
fn backoff_doubles_up_to_its_cap() {
    let backoff = TriggerBackoff {
        initial_ms: 1_000,
        max_ms: 4_000,
    };
    let delays: Vec<u64> = (1..=5).map(|attempt| backoff.delay(attempt)).collect();
    assert_eq!(delays, [1_000, 2_000, 4_000, 4_000, 4_000]);
    assert_eq!(backoff.delay(u32::MAX), 4_000);
}

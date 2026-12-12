//! Exactly-once admission across crashes: kill the engine at every write while a watcher
//! admits a change stream, recover with another engine, and check every change reached
//! exactly one run.

use std::sync::Arc;

use serde_json::{Value, json};

use super::support::{
    Source, cursor_of, eventually, run_input, runs, sources, trigger_engine, trigger_engine_with,
    watched,
};
use crate::clock::ManualClock;
use crate::tests::support::{Backend, CrashMode, CrashStorage, START, Store, TTL, config};

const CHANGES: usize = 5;
const MAX_CRASH_POINTS: i64 = 40;
const BINDING: &str = "watched#repo";

/// Every change in the inputs of every run, with repetitions.
async fn admitted_changes(store: &Store) -> Vec<u64> {
    let mut changes = Vec::new();
    for run in runs(&*store.storage).await {
        let input = run_input(&*store.storage, &run).await;
        changes.extend(
            input["changes"]
                .as_array()
                .expect("changes")
                .iter()
                .filter_map(Value::as_u64),
        );
    }
    changes.sort_unstable();
    changes
}

fn done(cursor: Option<&Value>) -> bool {
    cursor == Some(&json!({ "seq": CHANGES }))
}

/// Crash at write `budget`, recover, and check. Returns `false` once the budget outlasts the
/// whole scenario.
async fn crash_at(backend: Backend, mode: CrashMode, budget: i64, replay: bool) -> bool {
    let store = Store::new(backend).await;
    let clock = ManualClock::new(START);
    let source = Arc::new(Source::default());
    source.push_many(CHANGES);
    let crashing = Arc::new(CrashStorage::new(Arc::clone(&store.storage), budget, mode));
    {
        let doomed = trigger_engine_with(crashing.clone(), config("doomed"), &clock, &source);
        if doomed
            .bind_triggers(&sources(&[watched(json!({}))]), &[])
            .await
            .is_ok()
        {
            let _ = doomed.supervise_triggers().await;
        }
        let storage = Arc::clone(&store.storage);
        let watching = Arc::clone(&crashing);
        eventually("the crash or the whole stream", || {
            let storage = Arc::clone(&storage);
            let watching = Arc::clone(&watching);
            async move { watching.crashed() || done(cursor_of(&*storage, BINDING).await.as_ref()) }
        })
        .await;
    }
    if !crashing.crashed() {
        return false;
    }

    let reopened = store.reopen().await;
    clock.advance(TTL + 1);
    let survivor = trigger_engine(Arc::clone(&reopened.storage), "survivor", &clock, &source);
    survivor
        .bind_triggers(&sources(&[watched(json!({ "replay": replay }))]), &[])
        .await
        .expect("bind");
    survivor.supervise_triggers().await.expect("supervise");
    let storage = Arc::clone(&reopened.storage);
    eventually("recovery to admit the stream", || {
        let storage = Arc::clone(&storage);
        async move { done(cursor_of(&*storage, BINDING).await.as_ref()) }
    })
    .await;
    let expected: Vec<u64> = (0..CHANGES as u64).collect();
    assert_eq!(
        admitted_changes(&reopened).await,
        expected,
        "budget {budget} {mode:?} replay {replay}: every change reaches exactly one run"
    );
    survivor.stop_triggers().await.expect("stop");
    true
}

async fn every_event_is_admitted_exactly_once_across_crashes(backend: Backend) {
    for mode in [CrashMode::BeforeStore, CrashMode::AfterStore] {
        for replay in [false, true] {
            let mut crashes = 0;
            for budget in 1..=MAX_CRASH_POINTS {
                if !crash_at(backend, mode, budget, replay).await {
                    break;
                }
                crashes += 1;
            }
            assert!(
                crashes >= 4,
                "{mode:?} replay {replay}: only {crashes} crash points covered"
            );
            assert!(
                crashes < MAX_CRASH_POINTS,
                "{mode:?}: the scenario never finished"
            );
        }
    }
}

both_backends!(every_event_is_admitted_exactly_once_across_crashes);

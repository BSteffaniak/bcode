//! The `cron` kind under a manual clock: normal ticks, missed ticks under each policy, and
//! reopening the store.

use std::sync::Arc;

use bcode_workflow_models::{Timestamp, TriggerBinding, Workflow};
use serde_json::{Value, json};

use super::support::{Source, cursor_of, eventually, keys, runs, sources, trigger_engine};
use crate::Engine;
use crate::clock::ManualClock;
use crate::tests::support::{Backend, Store};
use crate::trigger::cron::{CronSchedule, Fire};

/// 2026-01-01T00:00:00Z.
const MIDNIGHT: u64 = 1_767_225_600_000;
const MINUTE: u64 = 60_000;
const BINDING: &str = "nightly#cron";

fn at(minutes: u64, seconds: u64) -> Timestamp {
    Timestamp(MIDNIGHT + minutes * MINUTE + seconds * 1_000)
}

fn nightly(config: Value) -> Workflow {
    let mut workflow = Workflow::new("nightly", Vec::new());
    workflow.triggers.push(TriggerBinding::new("cron", config));
    workflow
}

fn every_five(extra: &Value) -> Value {
    let mut config = json!({ "schedule": "*/5 * * * *" });
    if let (Some(config), Some(extra)) = (config.as_object_mut(), extra.as_object()) {
        config.extend(extra.clone());
    }
    config
}

fn key(minute: u64) -> String {
    format!("trigger/{BINDING}/2026-01-01T00:{minute:02}:00Z")
}

async fn start(store: &Store, clock: &ManualClock, owner: &str, config: Value) -> Engine {
    let engine = trigger_engine(
        Arc::clone(&store.storage),
        owner,
        clock,
        &Arc::new(Source::default()),
    );
    engine
        .bind_triggers(&sources(&[nightly(config)]), &[])
        .await
        .expect("bind");
    engine.supervise_triggers().await.expect("supervise");
    engine
}

async fn wait_for_tick(store: &Store, tick: Timestamp) {
    let storage = Arc::clone(&store.storage);
    eventually(&format!("the cursor to reach {tick:?}"), || {
        let storage = Arc::clone(&storage);
        async move {
            cursor_of(&*storage, BINDING).await == Some(json!({ "last_tick_ms": tick.0 }))
        }
    })
    .await;
}

async fn wait_for_runs(store: &Store, count: usize) {
    let storage = Arc::clone(&store.storage);
    eventually(&format!("{count} runs"), || {
        let storage = Arc::clone(&storage);
        async move { runs(&*storage).await.len() == count }
    })
    .await;
}

async fn ticks_fire_on_schedule_and_resume_after_reopen(backend: Backend) {
    let store = Store::new(backend).await;
    let clock = ManualClock::new(at(0, 30));
    let first = start(&store, &clock, "first", every_five(&json!({}))).await;
    wait_for_tick(&store, at(0, 30)).await;
    assert!(runs(&*store.storage).await.is_empty(), "no tick is due yet");

    clock.set(at(5, 0));
    wait_for_runs(&store, 1).await;
    wait_for_tick(&store, at(5, 0)).await;
    clock.set(at(10, 1));
    wait_for_runs(&store, 2).await;
    assert_eq!(keys(&*store.storage).await, [key(5), key(10)]);
    let run = runs(&*store.storage)
        .await
        .into_iter()
        .find(|run| {
            run.idempotency_key
                .as_ref()
                .map(bcode_workflow_models::IdempotencyKey::as_str)
                == Some(&key(5))
        })
        .expect("the 00:05 run");
    let input = super::support::run_input(&*store.storage, &run).await;
    assert_eq!(input["scheduled_at"], json!("2026-01-01T00:05:00Z"));
    assert_eq!(input["missed"], json!(false));
    first.stop_triggers().await.expect("stop");
    drop(first);

    clock.set(at(15, 1));
    let reopened = store.reopen().await;
    let second = start(&reopened, &clock, "second", every_five(&json!({}))).await;
    wait_for_runs(&reopened, 3).await;
    assert_eq!(
        keys(&*reopened.storage).await,
        [key(5), key(10), key(15)],
        "the reopened schedule resumes from its cursor"
    );
    second.stop_triggers().await.expect("stop");
}

/// Start at 00:00:30, stop, and reopen at 00:32:30: ticks 00:05 to 00:30 were missed, and
/// even 00:30 is past the one-minute grace.
async fn missed(backend: Backend, policy: Value) -> Store {
    let store = Store::new(backend).await;
    let clock = ManualClock::new(at(0, 30));
    let first = start(&store, &clock, "first", every_five(&policy)).await;
    wait_for_tick(&store, at(0, 30)).await;
    first.stop_triggers().await.expect("stop");
    drop(first);
    clock.set(at(32, 30));
    let reopened = store.reopen().await;
    let second = start(&reopened, &clock, "second", every_five(&policy)).await;
    wait_for_tick(&reopened, at(30, 0)).await;
    second.stop_triggers().await.expect("stop");
    reopened
}

async fn missed_ticks_follow_skip(backend: Backend) {
    let store = missed(backend, json!({ "missed": "skip" })).await;
    assert_eq!(keys(&*store.storage).await, Vec::<String>::new());
}

async fn missed_ticks_follow_latest(backend: Backend) {
    let store = missed(backend, json!({ "missed": "latest" })).await;
    assert_eq!(keys(&*store.storage).await, [key(30)]);
    let run = runs(&*store.storage).await.remove(0);
    let input = super::support::run_input(&*store.storage, &run).await;
    assert_eq!(input["missed"], json!(true));
}

async fn missed_ticks_follow_all_up_to_the_bound(backend: Backend) {
    let store = missed(backend, json!({ "missed": "all", "max_catch_up": 3 })).await;
    assert_eq!(keys(&*store.storage).await, [key(20), key(25), key(30)]);
}

both_backends!(
    ticks_fire_on_schedule_and_resume_after_reopen,
    missed_ticks_follow_skip,
    missed_ticks_follow_latest,
    missed_ticks_follow_all_up_to_the_bound,
);

fn schedule(config: &Value) -> CronSchedule {
    CronSchedule::parse(config).expect("schedule")
}

fn fires(plan: &crate::trigger::cron::Plan) -> Vec<(Timestamp, bool)> {
    plan.fires
        .iter()
        .map(|Fire { tick, missed }| (*tick, *missed))
        .collect()
}

#[test]
fn plans_fire_on_time_ticks_and_apply_the_missed_policy() {
    let latest = schedule(&every_five(&json!({})));
    assert_eq!(latest.plan(at(0, 30), at(4, 59)).fires, Vec::new());
    assert_eq!(
        fires(&latest.plan(at(0, 30), at(5, 10))),
        [(at(5, 0), false)]
    );
    assert_eq!(
        fires(&latest.plan(at(0, 30), at(20, 30))),
        [(at(20, 0), false)],
        "older ticks are dropped under latest when the newest is on time"
    );

    let all = schedule(&every_five(&json!({ "missed": "all", "max_catch_up": 2 })));
    let plan = all.plan(at(0, 30), at(20, 30));
    assert_eq!(
        fires(&plan),
        [(at(10, 0), true), (at(15, 0), true), (at(20, 0), false)]
    );
    assert_eq!(plan.newest, Some(at(20, 0)));

    let skip = schedule(&every_five(&json!({ "missed": "skip", "grace_ms": 0 })));
    let plan = skip.plan(at(0, 30), at(20, 1));
    assert_eq!(plan.fires, Vec::new());
    assert_eq!(plan.newest, Some(at(20, 0)));
}

#[test]
fn schedules_read_seconds_and_timezones() {
    let seconds = schedule(&json!({ "schedule": "*/30 * * * * *" }));
    assert_eq!(seconds.next_after(at(0, 10)), Some(at(0, 30)));
    // 09:00 in Berlin is 08:00 UTC in winter.
    let berlin = schedule(&json!({ "schedule": "0 9 * * *", "timezone": "Europe/Berlin" }));
    assert_eq!(berlin.next_after(at(0, 0)), Some(at(8 * 60, 0)));
    assert!(CronSchedule::parse(&json!({ "schedule": "61 * * * *" })).is_err());
    assert!(
        CronSchedule::parse(&json!({ "schedule": "* * * * *", "timezone": "Mars/Olympus" }))
            .is_err()
    );
}

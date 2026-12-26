//! Trigger fixtures: a simulated change-stream watcher kind and helpers.
//!
//! The watcher stands in for plugin-contributed `fs`/`git` triggers: it runs until stopped,
//! coalesces pending changes into one event per batch, and keeps a change sequence number as
//! its cursor.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use bcode_workflow_models::{RunRecord, TriggerBinding, TriggerHealth, TriggerStatus, Workflow};
use serde_json::{Value, json};
use tokio::sync::watch;

use super::super::kinds::{World, test_registry};
use super::super::support::config;
use crate::clock::ManualClock;
use crate::registry::TaskRegistry;
use crate::storage::{RunQuery, Storage, StorageReader};
use crate::trigger::{
    BoundTrigger, TriggerError, TriggerEvent, TriggerHandle, TriggerKind, TriggerKinds,
    TriggerSink, TriggerSource,
};
use crate::{Engine, EngineConfig};

/// A stream of changes the watcher kind observes.
#[derive(Debug)]
pub struct Source {
    changes: Mutex<Vec<Value>>,
    count: watch::Sender<usize>,
    /// Starts per engine owner.
    starts: Mutex<BTreeMap<String, u32>>,
    /// Starts that fail before the handle runs.
    pub fail_starts: AtomicU32,
    /// Runs that fail right after emitting an event.
    pub fail_runs: AtomicU32,
    /// Runs that panic right after emitting an event.
    pub panic_runs: AtomicU32,
    /// Runs that find their configuration wrong right after emitting an event.
    pub misconfigured_runs: AtomicU32,
}

impl Default for Source {
    fn default() -> Self {
        Self {
            changes: Mutex::new(Vec::new()),
            count: watch::channel(0).0,
            starts: Mutex::new(BTreeMap::new()),
            fail_starts: AtomicU32::new(0),
            fail_runs: AtomicU32::new(0),
            panic_runs: AtomicU32::new(0),
            misconfigured_runs: AtomicU32::new(0),
        }
    }
}

impl Source {
    pub fn push(&self, change: Value) {
        let mut changes = self.changes.lock().expect("changes");
        changes.push(change);
        self.count.send_replace(changes.len());
    }

    pub fn push_many(&self, count: usize) {
        for index in 0..count {
            self.push(json!(index));
        }
    }

    pub fn starts(&self, owner: &str) -> u32 {
        self.starts
            .lock()
            .expect("starts")
            .get(owner)
            .copied()
            .unwrap_or(0)
    }

    fn pending(&self, from: usize, batch: usize) -> Vec<Value> {
        let changes = self.changes.lock().expect("changes");
        changes.iter().skip(from).take(batch).cloned().collect()
    }
}

/// The `watch` kind: coalesces up to `batch` changes per event. With `replay` set it ignores
/// its cursor, as a watcher that lost its position would.
#[derive(Debug)]
pub struct WatcherKind {
    pub source: Arc<Source>,
    pub owner: String,
}

/// Use up one of the planned failures in `left`, if any is left.
fn take(left: &AtomicU32) -> bool {
    left.try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
        left.checked_sub(1)
    })
    .is_ok()
}

fn sequence(cursor: Option<&Value>) -> usize {
    cursor
        .and_then(|cursor| cursor.get("seq"))
        .and_then(Value::as_u64)
        .and_then(|seq| usize::try_from(seq).ok())
        .unwrap_or(0)
}

#[async_trait]
impl TriggerKind for WatcherKind {
    fn kind(&self) -> &'static str {
        "watch"
    }

    fn config_schema(&self) -> Value {
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "batch": {"type": "integer", "minimum": 1},
                "replay": {"type": "boolean"}
            }
        })
    }

    async fn start(
        &self,
        binding: &BoundTrigger,
        cursor: Option<Value>,
        sink: TriggerSink,
    ) -> Result<TriggerHandle, TriggerError> {
        *self
            .source
            .starts
            .lock()
            .expect("starts")
            .entry(self.owner.clone())
            .or_default() += 1;
        if take(&self.source.fail_starts) {
            return Err(TriggerError::Failed(
                "the change stream is unavailable".into(),
            ));
        }
        let config = &binding.binding.config;
        let batch = config
            .get("batch")
            .and_then(Value::as_u64)
            .and_then(|batch| usize::try_from(batch).ok())
            .unwrap_or(2);
        let replay = config.get("replay").and_then(Value::as_bool) == Some(true);
        let mut seq = if replay { 0 } else { sequence(cursor.as_ref()) };
        let source = Arc::clone(&self.source);
        Ok(TriggerHandle::spawn(move |mut stop| async move {
            let mut count = source.count.subscribe();
            loop {
                let pending = source.pending(seq, batch);
                if pending.is_empty() {
                    tokio::select! {
                        () = stop.stopped() => return Ok(()),
                        _ = count.wait_for(|count| *count > seq) => continue,
                    }
                }
                let next = seq + pending.len();
                sink.emit(TriggerEvent::new(
                    format!("changes-{next}"),
                    json!({ "seq": next }),
                    json!({ "from": seq, "to": next, "changes": pending }),
                ))
                .await?;
                seq = next;
                if take(&source.fail_runs) {
                    return Err(TriggerError::Failed("the change stream broke".into()));
                }
                assert!(!take(&source.panic_runs), "the watcher tripped");
                if take(&source.misconfigured_runs) {
                    return Err(TriggerError::Config("no such stream".into()));
                }
            }
        }))
    }
}

/// The built-in kinds plus a watcher on `source` labelled `owner`.
pub fn kinds(source: &Arc<Source>, owner: &str) -> TriggerKinds {
    let mut kinds = TriggerKinds::with_builtins();
    kinds
        .register(Arc::new(WatcherKind {
            source: Arc::clone(source),
            owner: owner.into(),
        }))
        .expect("register watcher");
    kinds
}

/// An engine named `owner` over `storage` with a watcher on `source`.
pub fn trigger_engine(
    storage: Arc<dyn Storage>,
    owner: &str,
    clock: &ManualClock,
    source: &Arc<Source>,
) -> Engine {
    trigger_engine_with(storage, config(owner), clock, source)
}

pub fn trigger_engine_with(
    storage: Arc<dyn Storage>,
    config: EngineConfig,
    clock: &ManualClock,
    source: &Arc<Source>,
) -> Engine {
    trigger_engine_on(
        storage,
        config,
        clock,
        source,
        test_registry(&World::default()),
    )
}

/// As [`trigger_engine_with`], running the task kinds of `registry`.
pub fn trigger_engine_on(
    storage: Arc<dyn Storage>,
    config: EngineConfig,
    clock: &ManualClock,
    source: &Arc<Source>,
    registry: TaskRegistry,
) -> Engine {
    let owner = config.owner.as_str().to_owned();
    Engine::builder(storage, config)
        .clock(Arc::new(clock.clone()))
        .registry(registry)
        .triggers(kinds(source, &owner))
        .build()
}

/// A workflow `watched` with one watcher binding named `repo`.
pub fn watched(config: Value) -> Workflow {
    let mut workflow = Workflow::new("watched", Vec::new());
    workflow.triggers.push(
        TriggerBinding::new("watch", config)
            .named("repo")
            .with_input("{'changes': event.changes}"),
    );
    workflow
}

pub fn sources(workflows: &[Workflow]) -> Vec<TriggerSource> {
    workflows.iter().cloned().map(TriggerSource::new).collect()
}

/// Wait, in real time, for `check` to hold.
pub async fn eventually<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    for _ in 0..2_000 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    panic!("timed out waiting for {what}");
}

/// Every run in the store.
pub async fn runs(reader: &dyn StorageReader) -> Vec<RunRecord> {
    reader.runs(&RunQuery::default()).await.expect("runs")
}

/// The input a run was admitted with.
pub async fn run_input(reader: &dyn StorageReader, run: &RunRecord) -> Value {
    reader
        .task(&run.id, run.root_task)
        .await
        .expect("root")
        .expect("root exists")
        .input["scope"]["input"]
        .clone()
}

/// The idempotency keys of every run, sorted.
pub async fn keys(reader: &dyn StorageReader) -> Vec<String> {
    let mut keys: Vec<String> = runs(reader)
        .await
        .into_iter()
        .filter_map(|run| run.idempotency_key.map(|key| key.as_str().to_owned()))
        .collect();
    keys.sort();
    keys
}

pub async fn cursor_of(reader: &dyn StorageReader, binding: &str) -> Option<Value> {
    reader
        .trigger_cursor(binding)
        .await
        .expect("cursor")
        .map(|cursor| cursor.cursor)
}

pub async fn status_of(engine: &Engine, binding: &str) -> TriggerStatus {
    engine
        .trigger_status()
        .await
        .expect("status")
        .into_iter()
        .find(|status| status.binding.as_str() == binding)
        .unwrap_or_else(|| panic!("no status for {binding}"))
}

pub async fn health_of(engine: &Engine, binding: &str) -> TriggerHealth {
    status_of(engine, binding).await.health
}

//! Bounded, payload-free diagnostics for the aggregate production-path fixture.
//!
//! Operations are awaited by progress, never by wall-clock deadlines: a loaded machine
//! may take any time to finish one, so an operation fails only when the harness has
//! made no observable progress for [`STALL_WINDOW`], which is what a blocked
//! (deadlocked or starved-by-design) operation looks like.
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tracing_subscriber::{Layer, layer::Context};

type Stages = Arc<Mutex<VecDeque<(&'static str, u128)>>>;

/// How long the harness may go without any observable progress before an awaited
/// operation counts as blocked.
const STALL_WINDOW: Duration = Duration::from_secs(120);
/// How often an awaited operation samples the harness's progress.
const SAMPLE_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Clone)]
pub(super) struct Progress {
    started: Instant,
    stages: Stages,
    /// Harness trace events observed so far, every one of them progress.
    events: Arc<AtomicU64>,
    /// Awaited operations finished so far.
    completed: Arc<AtomicU64>,
}

impl Progress {
    pub(super) fn new() -> Self {
        Self {
            started: Instant::now(),
            stages: Arc::new(Mutex::new(VecDeque::new())),
            events: Arc::new(AtomicU64::new(0)),
            completed: Arc::new(AtomicU64::new(0)),
        }
    }

    fn reading(&self) -> (u64, u64) {
        (
            self.events.load(Ordering::Relaxed),
            self.completed.load(Ordering::Relaxed),
        )
    }

    /// Await `future` for as long as the harness keeps making progress.
    ///
    /// # Panics
    ///
    /// When neither a harness trace event nor another awaited operation's completion
    /// has been observed for [`STALL_WINDOW`] while `future` is still pending.
    pub(super) async fn live<T>(
        &self,
        operation: &str,
        future: impl std::future::Future<Output = T>,
    ) -> T {
        let mut future = std::pin::pin!(future);
        let mut reading = self.reading();
        let mut changed = Instant::now();
        loop {
            tokio::select! {
                value = &mut future => {
                    self.completed.fetch_add(1, Ordering::Relaxed);
                    return value;
                }
                () = tokio::time::sleep(SAMPLE_INTERVAL) => {
                    let current = self.reading();
                    if current != reading {
                        reading = current;
                        changed = Instant::now();
                    } else if changed.elapsed() >= STALL_WINDOW {
                        self.dump();
                        panic!(
                            "fixture operation {operation} blocked: no harness progress for {STALL_WINDOW:?}"
                        );
                    }
                }
            }
        }
    }

    pub(super) async fn branch<T>(
        &self,
        branch: &'static str,
        index: usize,
        future: impl std::future::Future<Output = T>,
    ) -> T {
        let mut observation = Branch {
            name: branch,
            index,
            started: Instant::now(),
            epoch: self.started,
            complete: false,
        };
        eprintln!(
            "fixture branch={branch} index={index} state=start elapsed_ms={}",
            self.started.elapsed().as_millis()
        );
        let value = future.await;
        observation.complete = true;
        value
    }

    pub(super) async fn request<T>(
        &self,
        branch: &'static str,
        index: usize,
        future: impl std::future::Future<Output = T>,
    ) -> T {
        self.live(
            &format!("branch={branch} index={index}"),
            self.branch(branch, index, future),
        )
        .await
    }

    pub(super) fn dump(&self) {
        for (stage, elapsed) in self.stages.lock().unwrap().iter() {
            eprintln!("fixture stage={stage} elapsed_ms={elapsed}");
        }
    }
}

struct Branch {
    name: &'static str,
    index: usize,
    started: Instant,
    epoch: Instant,
    complete: bool,
}

impl Drop for Branch {
    fn drop(&mut self) {
        let state = if self.complete { "complete" } else { "pending" };
        eprintln!(
            "fixture branch={} index={} state={state} elapsed_ms={} duration_ms={}",
            self.name,
            self.index,
            self.epoch.elapsed().as_millis(),
            self.started.elapsed().as_millis(),
        );
    }
}

#[derive(Default)]
struct Stage(Option<&'static str>);
impl tracing::field::Visit for Stage {
    fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() != "stage" {
            return;
        }
        self.0 = match value {
            "invoke_start" => Some("invoke_start"),
            "invoke_authority_done" => Some("invoke_authority_done"),
            "invoke_retained_start" => Some("invoke_retained_start"),
            "invoke_retained_done" => Some("invoke_retained_done"),
            "invoke_context_start" => Some("invoke_context_start"),
            "invoke_context_done" => Some("invoke_context_done"),
            "invoke_runtime_start" => Some("invoke_runtime_start"),
            "invoke_runtime_done" => Some("invoke_runtime_done"),
            "pinned_authority_start" => Some("pinned_authority_start"),
            "pinned_authority_done" => Some("pinned_authority_done"),
            "pinned_claim_start" => Some("pinned_claim_start"),
            "pinned_claim_done" => Some("pinned_claim_done"),
            "pinned_final_authority_start" => Some("pinned_final_authority_start"),
            "pinned_start_start" => Some("pinned_start_start"),
            "pinned_start_done" => Some("pinned_start_done"),
            "pinned_dispatch_start" => Some("pinned_dispatch_start"),
            "pinned_dispatch_done" => Some("pinned_dispatch_done"),
            "pinned_result_start" => Some("pinned_result_start"),
            "pinned_result_done" => Some("pinned_result_done"),
            "handle_start" => Some("handle_start"),
            "handle_done" => Some("handle_done"),
            "gate_lock_start" => Some("gate_lock_start"),
            "gate_lock_done" => Some("gate_lock_done"),
            _ => None,
        };
    }
}

impl<S: tracing::Subscriber> Layer<S> for Progress {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        if !matches!(
            event.metadata().target(),
            "bcode_server::harness" | "bcode_session::harness"
        ) {
            return;
        }
        self.events.fetch_add(1, Ordering::Relaxed);
        let mut stage = Stage::default();
        event.record(&mut stage);
        if let Some(stage) = stage.0 {
            let mut stages = self.stages.lock().unwrap();
            if stages.len() == 256 {
                let _ = stages.pop_front();
            }
            stages.push_back((stage, self.started.elapsed().as_millis()));
        }
    }
}

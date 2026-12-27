//! Bounded, persistent blocking workers for one selected native execution.
//!
//! Jobs own their execution handles. Awaiting a result never joins a worker or
//! polls author code on an async-runtime thread. Dropping a result observer does
//! not cancel the job, discard its captures, or authorize unloading native code.

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Mutex, mpsc},
    thread::JoinHandle,
    time::Duration,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot, watch};

type Job = Box<dyn FnOnce() + Send + 'static>;
type ShutdownOutcome = Option<Result<(), String>>;

/// How long a job without a worker waits before the host tries again to start one.
const WORKER_RETRY: Duration = Duration::from_millis(100);

/// Why the host has no result of a job.
#[derive(Debug)]
pub(super) enum WorkFailure {
    /// The host did not run the job, which says nothing about the plugin.
    Refused(String),
    /// The job ran and gave no result.
    Failed(String),
}

struct State {
    sender: Option<mpsc::SyncSender<Job>>,
    workers: Vec<JoinHandle<()>>,
    shutdown: Option<watch::Receiver<ShutdownOutcome>>,
    reaper: Option<JoinHandle<()>>,
}

pub(super) struct NativeWorkers {
    slots: Arc<Semaphore>,
    capacity: usize,
    receiver: Arc<Mutex<mpsc::Receiver<Job>>>,
    state: Mutex<State>,
    /// How many of the next attempts to start a worker fail.
    #[cfg(test)]
    pub failing_starts: std::sync::atomic::AtomicUsize,
}

impl NativeWorkers {
    /// Capacity is selected by the owning execution, not a process-global pool.
    pub fn new(capacity: std::num::NonZeroUsize) -> Self {
        let (sender, receiver) = mpsc::sync_channel(capacity.get());
        Self {
            slots: Arc::new(Semaphore::new(capacity.get())),
            capacity: capacity.get(),
            receiver: Arc::new(Mutex::new(receiver)),
            state: Mutex::new(State {
                sender: Some(sender),
                workers: Vec::new(),
                shutdown: None,
                reaper: None,
            }),
            #[cfg(test)]
            failing_starts: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// At most `capacity` jobs, queued plus executing, retain captures at once.
    /// Workers grow with actual overlapping demand and are reused between polls.
    /// A job waits for its slot in order of arrival.
    pub async fn submit<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, WorkFailure> {
        let slot = self.admit().await?;
        self.run(slot, work).await
    }

    /// Wait for a slot in order of arrival. Dropping the wait gives up its place.
    pub async fn admit(&self) -> Result<OwnedSemaphorePermit, WorkFailure> {
        Arc::clone(&self.slots)
            .acquire_owned()
            .await
            .map_err(|_| WorkFailure::Refused("native workers closed".to_string()))
    }

    /// Run a job in a slot of these workers.
    ///
    /// If the host cannot start a worker for it, the job stays queued for the first
    /// worker that is free, and the host keeps trying to start one.
    pub async fn run<T: Send + 'static>(
        &self,
        permit: OwnedSemaphorePermit,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, WorkFailure> {
        let (result, observation) = oneshot::channel();
        let job: Job = Box::new(move || {
            let outcome = catch_unwind(AssertUnwindSafe(work)).map_err(|_| {
                "native blocking job panicked; execution retained for cleanup".to_string()
            });
            // The job and its captures are gone. Return its capacity before the
            // result is visible, or an observer's next job could be refused.
            drop(permit);
            // Publication is nonblocking even if the observer has left. The
            // execution itself retains canonical operation outcomes for ack.
            let _ = result.send(outcome);
        });
        let mut started = self.enqueue(job).map_err(WorkFailure::Refused)?;
        if let Err(reason) = &started {
            tracing::warn!(target: "bcode_plugin::settlement", %reason, "a native job waits, as no worker could be started for it");
        }
        tokio::pin!(observation);
        let result = loop {
            if started.is_ok() {
                break observation.await;
            }
            tokio::select! {
                result = &mut observation => break result,
                () = tokio::time::sleep(WORKER_RETRY) => started = self.start_worker(&mut self.state()),
            }
        };
        result
            .unwrap_or_else(|_| {
                Err("native worker result unavailable; execution outcome unknown".to_string())
            })
            .map_err(WorkFailure::Failed)
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Queue a job. The inner result tells whether there are workers for all jobs.
    fn enqueue(&self, job: Job) -> Result<std::io::Result<()>, String> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| "native worker state poisoned".to_string())?;
        let sender = state
            .sender
            .as_ref()
            .ok_or_else(|| "native workers closed".to_string())?;
        sender.try_send(job).map_err(|failure| match failure {
            mpsc::TrySendError::Full(_) => {
                "native worker queue saturated before job execution".to_string()
            }
            mpsc::TrySendError::Disconnected(_) => "native worker queue disconnected".to_string(),
        })?;
        let started = self.start_worker(&mut state);
        drop(state);
        Ok(started)
    }

    /// Start a worker if there are fewer than jobs. After shutdown there is nothing to start.
    fn start_worker(&self, state: &mut State) -> std::io::Result<()> {
        let outstanding = self.capacity.saturating_sub(self.slots.available_permits());
        if state.sender.is_none() || state.workers.len() >= outstanding {
            return Ok(());
        }
        #[cfg(test)]
        if self
            .failing_starts
            .try_update(
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
                |left| left.checked_sub(1),
            )
            .is_ok()
        {
            return Err(std::io::ErrorKind::WouldBlock.into());
        }
        let receiver = self.receiver.clone();
        let worker = std::thread::Builder::new()
            .name("bcode-native-poll".to_string())
            .spawn(move || worker_loop(&receiver))?;
        state.workers.push(worker);
        Ok(())
    }

    /// Close admission, then await worker joins on a separate retained reaper.
    /// A cancelled observer can call this again; no job or cleanup is replayed.
    pub async fn shutdown(&self) -> Result<(), String> {
        self.slots.close();
        let mut observed = {
            let mut state = self
                .state
                .lock()
                .map_err(|_| "native worker state poisoned".to_string())?;
            if state.shutdown.is_none() {
                let sender = state.sender.take();
                drop(sender);
                let (finished, observation) = watch::channel(None);
                let workers = std::mem::take(&mut state.workers);
                let receiver = self.receiver.clone();
                // The reaper owns every worker handle until all joins settle.
                // It never runs plugin work and never occupies the serving runtime.
                state.reaper = Some(std::thread::spawn(move || {
                    let mut outcome = Ok(());
                    for worker in workers {
                        if worker.join().is_err() {
                            outcome =
                                Err("native worker terminated unexpectedly; cleanup required"
                                    .to_string());
                        }
                    }
                    // Without any worker a job may be left. Dropping it ends the wait of its observer.
                    drain(&receiver);
                    finished.send_replace(Some(outcome));
                }));
                state.shutdown = Some(observation);
            }
            state
                .shutdown
                .as_ref()
                .expect("shutdown observer installed")
                .clone()
        };
        loop {
            let outcome = observed.borrow_and_update().clone();
            if let Some(outcome) = outcome {
                return outcome;
            }
            observed
                .changed()
                .await
                .map_err(|_| "native worker shutdown outcome unavailable".to_string())?;
        }
    }
}

/// Drop the jobs that no worker took.
fn drain(receiver: &Mutex<mpsc::Receiver<Job>>) {
    let receiver = receiver
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    while receiver.try_recv().is_ok() {}
}

fn worker_loop(receiver: &Mutex<mpsc::Receiver<Job>>) {
    loop {
        // Only queue receipt is serialized. Arbitrary native work runs unlocked.
        let job_result = receiver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .recv();
        match job_result {
            Ok(job) => job(),
            Err(_) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::{
        num::NonZeroUsize,
        sync::atomic::{AtomicUsize, Ordering},
    };

    #[tokio::test(flavor = "current_thread")]
    async fn pending_native_callback_does_not_block_single_thread_serving_runtime() {
        let workers = NativeWorkers::new(NonZeroUsize::new(2).expect("capacity"));
        let handle = tokio::runtime::Handle::current();
        let (release, released) = oneshot::channel();
        let job = workers.submit(move || {
            assert!(tokio::runtime::Handle::try_current().is_err());
            handle.block_on(async {
                released.await.expect("async serving task");
                42_u64
            })
        });
        let serving = async {
            tokio::task::yield_now().await;
            release.send(()).expect("release");
        };
        let (result, ()) = tokio::join!(job, serving);
        assert_eq!(result.expect("job"), 42);
        workers.shutdown().await.expect("all workers joined");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn worker_is_reused_and_jobs_wait_for_a_slot_without_blocking_future_poll() {
        let workers = NativeWorkers::new(NonZeroUsize::new(1).expect("capacity"));
        let first = workers
            .submit(|| std::thread::current().id())
            .await
            .expect("first");
        let second = workers
            .submit(|| std::thread::current().id())
            .await
            .expect("second");
        assert_eq!(first, second);
        let (release, released) = mpsc::channel();
        let (entered, entry) = oneshot::channel();
        let first = workers.submit(move || {
            let _ = entered.send(());
            released.recv().expect("release");
        });
        tokio::pin!(first);
        assert!(
            std::future::poll_fn(|context| std::task::Poll::Ready(first.as_mut().poll(context)))
                .await
                .is_pending()
        );
        entry.await.expect("worker running");
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let second = workers.submit(move || observed.fetch_add(1, Ordering::SeqCst));
        tokio::pin!(second);
        assert!(
            std::future::poll_fn(|context| std::task::Poll::Ready(second.as_mut().poll(context)))
                .await
                .is_pending()
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "a waiting job performed no effects"
        );
        release.send(()).expect("release");
        first.await.expect("first settled");
        assert_eq!(second.await.expect("second settled"), 0);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        workers.shutdown().await.expect("shutdown");
        assert!(matches!(
            workers.submit(|| ()).await,
            Err(WorkFailure::Refused(_))
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn slots_are_given_in_order_of_arrival() {
        let workers = NativeWorkers::new(NonZeroUsize::MIN);
        let held = workers.admit().await.expect("free slot");
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        let mut waiting: Vec<_> = (0..3).map(|_| Box::pin(workers.admit())).collect();
        for wait in &mut waiting {
            assert!(wait.as_mut().poll(&mut context).is_pending());
        }
        // One that gives up leaves its place to the next.
        drop(waiting.remove(1));
        let [first, last] = &mut waiting[..] else {
            unreachable!()
        };
        drop(held);
        assert!(last.as_mut().poll(&mut context).is_pending());
        let std::task::Poll::Ready(Ok(slot)) = first.as_mut().poll(&mut context) else {
            panic!("the first arrival has the slot");
        };
        assert!(last.as_mut().poll(&mut context).is_pending());
        drop(slot);
        assert!(last.as_mut().poll(&mut context).is_ready());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_job_waits_while_no_worker_can_be_started() {
        let workers = NativeWorkers::new(NonZeroUsize::new(2).expect("capacity"));
        workers.failing_starts.store(2, Ordering::SeqCst);
        let first = workers.submit(|| std::thread::current().id());
        let first = first.await.expect("a later attempt starts a worker");
        assert_eq!(workers.failing_starts.load(Ordering::SeqCst), 0);

        // The worker that exists serves a job that gets none of its own.
        let held = workers.admit().await.expect("free slot");
        workers.failing_starts.store(usize::MAX, Ordering::SeqCst);
        let second = workers.submit(|| std::thread::current().id()).await;
        assert_eq!(second.expect("the first worker is free"), first);
        drop(held);
        workers.shutdown().await.expect("shutdown");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn shutdown_ends_the_wait_of_a_job_without_a_worker() {
        let workers = NativeWorkers::new(NonZeroUsize::MIN);
        workers.failing_starts.store(usize::MAX, Ordering::SeqCst);
        let mut job = Box::pin(workers.submit(|| panic!("there is no worker")));
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(job.as_mut().poll(&mut context).is_pending());
        workers.shutdown().await.expect("shutdown");
        assert!(matches!(job.await, Err(WorkFailure::Failed(_))));
    }

    /// Records the free capacity at the moment a result wakes its observer.
    struct CapacityAtWake {
        slots: Arc<Semaphore>,
        observed: mpsc::Sender<usize>,
    }

    impl std::task::Wake for CapacityAtWake {
        fn wake(self: Arc<Self>) {
            let _ = self.observed.send(self.slots.available_permits());
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn capacity_returns_before_the_result_is_visible() {
        let workers = NativeWorkers::new(NonZeroUsize::MIN);
        let (release, released) = mpsc::channel();
        let (observed, capacity) = mpsc::channel();
        let waker = std::task::Waker::from(Arc::new(CapacityAtWake {
            slots: Arc::clone(&workers.slots),
            observed,
        }));
        let mut job = Box::pin(workers.submit(move || released.recv().expect("release")));
        assert!(
            job.as_mut()
                .poll(&mut std::task::Context::from_waker(&waker))
                .is_pending()
        );
        release.send(()).expect("release");
        assert_eq!(capacity.recv().expect("observer woken"), 1);
        job.await.expect("job settled");
        workers.shutdown().await.expect("shutdown");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn observer_drop_keeps_job_owned_until_explicit_shutdown_settles() {
        let workers = NativeWorkers::new(NonZeroUsize::new(1).expect("capacity"));
        let (release, released) = mpsc::channel();
        let (entered, entry) = oneshot::channel();
        let settled = Arc::new(AtomicUsize::new(0));
        let observed = settled.clone();
        let mut job = Box::pin(workers.submit(move || {
            let _ = entered.send(());
            released.recv().expect("release");
            observed.store(1, Ordering::SeqCst);
        }));
        assert!(
            std::future::poll_fn(|context| std::task::Poll::Ready(job.as_mut().poll(context)))
                .await
                .is_pending()
        );
        entry.await.expect("worker running");
        drop(job);
        assert_eq!(settled.load(Ordering::SeqCst), 0);
        let shutdown = workers.shutdown();
        tokio::pin!(shutdown);
        assert!(
            std::future::poll_fn(|context| std::task::Poll::Ready(shutdown.as_mut().poll(context)))
                .await
                .is_pending()
        );
        release.send(()).expect("release");
        shutdown.await.expect("joined");
        assert_eq!(settled.load(Ordering::SeqCst), 1);
    }
}

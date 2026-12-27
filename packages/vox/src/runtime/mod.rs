//! Bounded single-operation dictation runtime.
//!
//! Service integration: `spawn(config)` returns a cloneable, `Send + Sync` `Handle`.
//! `Handle::action` accepts control without waiting for capture or inference;
//! `Handle::status` reads a redacted snapshot. `Handle::take_final_text` consumes
//! the one retained text. There is deliberately no transcript history.
//!
//! Two workers share the work. The capture worker alone creates, finishes, and drops
//! capture handles (which need not be `Send`). The engine worker loads the adapters and
//! recognizes, processes and delivers. Recording therefore neither waits for a model that
//! still loads nor for a cancelled recognition that has not returned yet; the recording
//! waits for the engine instead.
//!
//! Control is shared state, not an unbounded command queue: one operation is active, and at
//! most one finished recording waits for the engine. Cancel publishes `Idle` and frees the
//! active operation at once. A backend ignoring cancellation cannot cause parallel inference
//! or an accumulation of abandoned worker threads. Cancellation never stops loading.
//! Cancellation cannot undo bytes already delivered by an external sink. The
//! delivery transition is the commit boundary: cancellation observed before it
//! prevents sink entry; cancellation after it is cooperative via the sink token.
//! No state mutex is held across sink calls, so shutdown cannot block on delivery.
//!
//! A text of which the sink refused to deliver anything is kept in memory: for
//! `Action::Retry`, which delivers it once more, or `Handle::take_final_text`. It is dropped
//! then, by the next start or cancel, and after `RETRY_LIMIT` in any case. A text that the
//! sink can never deliver is not kept.
//!
//! A failed load leaves both workers running. The next start loads again.

use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::contracts::{
    Action, AudioSource, Cancellation, DeliveryMode, Error, Recognizer, Recording, Result,
    SpeechGate, Status, TextProcessor, TextSink,
};

const MAX_TEXT_BYTES: usize = 1024 * 1024;
const MAX_SAMPLE_RATE: u32 = 192_000;
/// How long a text of which nothing was delivered is kept, including time in suspend.
const RETRY_LIMIT: Duration = Duration::from_mins(5);
/// Waiting itself does not notice a suspend, so look at least this often whether the time is over.
const RETRY_LIMIT_CHECK: Duration = Duration::from_secs(10);

// Host results are retained by the runtime, not sent through an external sink.
// Fail closed if a future refactor accidentally routes host text here.
struct HostOnlySink;

impl TextSink for HostOnlySink {
    fn deliver(&mut self, _: &str, _: &Cancellation) -> Result<()> {
        Err(Error::Unsupported(
            "host output must be consumed through take_final_text".into(),
        ))
    }
}

/// Assemble only explicitly configured adapters; never fall back to cloud or clipboard.
///
/// # Errors
/// Returns invalid configuration or an unavailable configured adapter.
///
/// # Panics
/// With the cloud backend, can panic when called from within an async runtime.
pub fn build(config: &Config) -> Result<Runtime> {
    let (microphone, engine) = open(config.clone())?;
    Ok(Runtime {
        microphone,
        engine: engine()?,
        real_pipeline: true,
    })
}

/// Reserve cooperative per-user capture ownership and load the adapters on a worker.
///
/// Like [`spawn_with`], but a new attempt after a failed one uses the same configuration,
/// failures are only visible in the status, and nothing tells that a configured hint has no
/// effect.
///
/// # Errors
/// Returns the errors of [`spawn_with`].
pub fn spawn(config: Config) -> Result<Handle> {
    spawn_with(move || Ok(config.clone()), |_| {})
}

/// Reserve cooperative per-user capture ownership and load the adapters on a worker.
///
/// No microphone is opened until a start action is accepted. A start during loading records
/// at once; its recording is recognized after loading.
///
/// If loading fails, the status becomes `Failed` with the reason, and an operation in progress
/// ends. The next start loads again, with the configuration that `configuration` then returns.
/// Until then the capture ownership is free, so another process can dictate; while it does,
/// loading again fails as busy.
///
/// `report` receives what the user should learn: each failure when it happens, and once that
/// a configured hint has no effect. It runs on a worker and must not block. The messages
/// contain no audio, transcripts or credentials.
///
/// # Errors
/// Returns an error of `configuration`, invalid configuration, singleton contention (`Busy`),
/// an unavailable secure runtime directory, or failure to create the dedicated threads.
pub fn spawn_with<C, R>(mut configuration: C, report: R) -> Result<Handle>
where
    C: FnMut() -> Result<Config> + Send + 'static,
    R: Fn(&str) + Send + Sync + 'static,
{
    let first = configuration()?;
    first.validate()?;
    // Acquire before loading models or creating any real adapters. The workers
    // retain ownership through loading and non-cooperative shutdown.
    let ownership = Ownership::acquire()?;
    let mut first = Some(first);
    spawn_workers(
        move || open(first.take().map_or_else(&mut configuration, Ok)?),
        report,
        Some(ownership),
    )
}

mod singleton;
mod uptime;

/// The rest of a load: slow, and run while the microphone may already record.
type LoadEngine = Box<dyn FnOnce() -> Result<Engine>>;

/// Make the configured adapters: at once those that are quick to make or to refuse, and the
/// models with the returned function.
fn open(config: Config) -> Result<(Microphone, LoadEngine)> {
    config.validate()?;
    let microphone = Microphone {
        audio: crate::audio::source(&config)?,
        seconds: config.max_recording_seconds,
    };
    let processor = crate::text::processor(&config)?;
    let sink = if config.delivery == DeliveryMode::Host {
        Box::new(HostOnlySink)
    } else {
        crate::delivery::sink(&config)?
    };
    let load = move || {
        Ok(Engine {
            gate: crate::speech::gate(&config)?,
            recognizer: crate::recognition::recognizer(&config)?,
            processor,
            sink,
            config,
        })
    };
    Ok((microphone, Box::new(load)))
}

type Reserve = Box<dyn FnMut() -> Result<singleton::Reservation> + Send>;

/// Per-user capture ownership, held except after a failed load.
struct Ownership {
    held: singleton::Reservation,
    /// Reserve it again for the next load.
    reserve: Reserve,
}

impl Ownership {
    fn acquire() -> Result<Self> {
        Ok(Self {
            held: singleton::reserve()?,
            reserve: Box::new(singleton::reserve),
        })
    }
}

fn spawn_workers<L, R>(load: L, report: R, ownership: Option<Ownership>) -> Result<Handle>
where
    L: FnMut() -> Result<(Microphone, LoadEngine)> + Send + 'static,
    R: Fn(&str) + Send + Sync + 'static,
{
    let (reservation, reserve) =
        ownership.map_or((None, None), |own| (Some(own.held), Some(own.reserve)));
    let shared = Arc::new(Shared {
        state: Mutex::new(State {
            reservation,
            ..State::default()
        }),
        changed: Condvar::new(),
        report: Box::new(report),
    });
    // Shuts down the first worker if the second cannot start.
    let handle = Handle {
        controller: Arc::new(Controller {
            shared: Arc::clone(&shared),
        }),
    };
    let capture_shared = Arc::clone(&shared);
    thread::Builder::new()
        .name("vox-capture".into())
        .spawn(move || run_capture(&capture_shared))?;
    thread::Builder::new()
        .name("vox-engine".into())
        .spawn(move || run_engine(&shared, load, reserve))?;
    Ok(handle)
}

/// Call adapters. `None` if they panic.
///
/// Process-wide panic hooks stay unchanged: adapters must never panic with sensitive payloads.
/// Caught payloads are not copied to public status.
fn guarded<T>(call: impl FnOnce() -> T) -> Option<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(call)).ok()
}

fn run_capture(shared: &Shared) {
    while let Some(mut claim) = shared.claim() {
        let recorded = guarded(|| record(shared, &mut claim)).unwrap_or_else(|| Err(panicked()));
        let operation = claim.operation;
        shared.return_microphone(claim);
        match recorded {
            Ok(Some(recording)) => shared.submit(operation, recording),
            Ok(None) => shared.complete(operation, Ok(None)),
            Err(error) => shared.complete(operation, Err(error)),
        }
    }
}

fn run_engine<L>(shared: &Shared, mut load: L, mut reserve: Option<Reserve>)
where
    L: FnMut() -> Result<(Microphone, LoadEngine)>,
{
    let mut engine = None;
    let mut said = None;
    while let Some(work) = shared.work() {
        match work {
            Work::Load => {
                // Release a broken engine first: two models may not fit into memory.
                guarded(|| engine = None);
                let loaded = guarded(|| {
                    shared.reserve(reserve.as_mut())?;
                    let (microphone, rest) = load()?;
                    shared.offer_microphone(microphone);
                    let mut loaded = rest()?;
                    let notice = crate::recognition::drop_unsupported_hints(
                        loaded.recognizer.as_ref(),
                        &mut loaded.config,
                    );
                    Ok((loaded, notice))
                });
                match loaded.unwrap_or_else(|| Err(panicked())) {
                    Ok((loaded, notice)) => {
                        engine = Some(loaded);
                        shared.loaded();
                        if let Some(notice) = notice
                            && said.as_ref() != Some(&notice)
                        {
                            (shared.report)(&notice);
                            said = Some(notice);
                        }
                    }
                    Err(error) => shared.load_failed(&error),
                }
            }
            Work::Finish(job) => {
                let operation = job.operation;
                let outcome = guarded(|| {
                    engine
                        .as_mut()
                        .map_or_else(|| Err(panicked()), |engine| engine.finish(shared, job))
                });
                let broken = outcome.is_none();
                shared.complete(operation, outcome.unwrap_or_else(|| Err(panicked())));
                if broken {
                    guarded(|| engine = None);
                    shared.engine_broke();
                }
            }
        }
    }
    guarded(|| engine = None);
    shared.engine_ended();
}

/// Owned adapters, moved together onto dedicated workers by `into_handle`.
pub struct Runtime {
    microphone: Microphone,
    engine: Engine,
    real_pipeline: bool,
}

/// Used by the capture worker alone.
struct Microphone {
    audio: Box<dyn AudioSource>,
    seconds: u32,
}

/// Used by the engine worker alone.
struct Engine {
    config: Config,
    recognizer: Box<dyn Recognizer>,
    gate: Box<dyn SpeechGate>,
    processor: Box<dyn TextProcessor>,
    sink: Box<dyn TextSink>,
}

impl Runtime {
    /// Assemble injected adapters without opening capture or executing inference.
    ///
    /// Validation occurs in `into_handle`, including for injected configurations.
    /// Injected adapters are intentionally not subject to the per-user singleton;
    /// real plugin/standalone callers should use `spawn` or `build`.
    #[must_use]
    pub fn new(
        config: Config,
        audio: Box<dyn AudioSource>,
        recognizer: Box<dyn Recognizer>,
        gate: Box<dyn SpeechGate>,
        processor: Box<dyn TextProcessor>,
        sink: Box<dyn TextSink>,
    ) -> Self {
        Self {
            microphone: Microphone {
                audio,
                seconds: config.max_recording_seconds,
            },
            engine: Engine {
                config,
                recognizer,
                gate,
                processor,
                sink,
            },
            real_pipeline: false,
        }
    }

    /// Start the dedicated workers, initially idle. Dropping the last handle
    /// requests cancellation and shutdown without waiting on a blocking backend.
    ///
    /// If recognition or delivery panics, the next start makes the adapters again from their
    /// configuration. Injected adapters cannot be made again, so that start fails.
    ///
    /// # Errors
    /// Returns invalid configuration, real-pipeline singleton contention, or
    /// thread creation failure. Unlike `spawn`, eager `build` plus `into_handle`
    /// performs adapter initialization on the caller; frontends should use `spawn`.
    pub fn into_handle(self) -> Result<Handle> {
        let config = self.engine.config.clone();
        config.validate()?;
        let real = self.real_pipeline;
        let ownership = if real {
            Some(Ownership::acquire()?)
        } else {
            None
        };
        let mut made = Some(self);
        spawn_workers(
            move || match made.take() {
                Some(runtime) => {
                    let engine = runtime.engine;
                    Ok((
                        runtime.microphone,
                        Box::new(move || Ok(engine)) as LoadEngine,
                    ))
                }
                None if real => open(config.clone()),
                None => Err(Error::Unsupported(
                    "injected adapters cannot be made again".into(),
                )),
            },
            |_| {},
            ownership,
        )
    }
}

/// Record until stop or the duration limit. `None` if nothing was recorded.
fn record(shared: &Shared, claim: &mut Claim) -> Result<Option<Recording>> {
    let seconds = claim.microphone.seconds;
    claim.cancel.check()?;
    let capture = claim
        .microphone
        .audio
        .start(seconds)
        .map_err(|_| failure_error("audio capture could not start"))?;
    // The timeout includes audio startup, not just the wait after it.
    let deadline = claim.started + Duration::from_secs(u64::from(seconds));
    {
        let mut state = shared.lock();
        loop {
            claim.cancel.check()?;
            let active = state.active.as_ref().ok_or(Error::Cancelled)?;
            if active.operation != claim.operation {
                return Err(Error::Cancelled);
            }
            if active.stop || Instant::now() >= deadline {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            state = shared
                .changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }
    // Cancellation above drops capture on this same worker without finishing it.
    let recording = capture
        .finish()
        .map_err(|_| failure_error("audio capture could not finish"))?;
    claim.cancel.check()?;
    validate_recording(&recording, seconds)?;
    Ok(Some(recording).filter(|recording| !recording.samples.is_empty()))
}

impl Engine {
    /// Bring a job to its end: recognize it if it is a recording, and deliver the text.
    fn finish(&mut self, shared: &Shared, job: Job) -> Result<Option<String>> {
        let Job {
            operation,
            cancel,
            content,
        } = job;
        let text = match content {
            Content::Recording(recording) => self.recognize(&recording, &cancel)?,
            Content::Text(text) => {
                self.sink.before_retry(&cancel);
                Some(text)
            }
        };
        let Some(text) = text else {
            return Ok(None);
        };
        shared.start_delivery(operation)?;
        cancel.check()?;
        if self.config.delivery == DeliveryMode::Host {
            return Ok(Some(text));
        }
        // Exactly one attempt; error may mean partial delivery. Never retry unasked.
        self.sink
            .deliver(&text, &cancel)
            .map_err(|error| match error {
                // The contract of `TextSink`: a message without any of the text.
                Error::Unsupported(reason) => {
                    shared.keep_text(operation, text);
                    self.refused(&reason)
                }
                // This text can never be delivered, so there is no use in keeping it.
                Error::Invalid(reason) => self.refused(&reason),
                Error::Partial(reason) => Error::Backend(format!(
                    "only a part of the text was delivered; not retried: {reason}"
                )),
                _ => failure_error("text delivery failed; output may be partial; not retried"),
            })?;
        cancel.check()?;
        Ok(None)
    }

    /// The final text of a recording. `None` without speech or words.
    fn recognize(
        &mut self,
        recording: &Recording,
        cancel: &Cancellation,
    ) -> Result<Option<String>> {
        cancel.check()?;
        let speech = self
            .gate
            .has_speech(recording)
            .map_err(|_| failure_error("speech detection failed"))?;
        cancel.check()?;
        if !speech {
            return Ok(None);
        }
        let transcript = self
            .recognizer
            .recognize(recording, &self.config.recognition, cancel)
            .map_err(|_| failure_error("transcription failed"))?;
        cancel.check()?;
        validate_text(&transcript.text)?;
        let text = self
            .processor
            .process(&transcript.text)
            .map_err(|_| failure_error("text processing failed"))?;
        cancel.check()?;
        validate_text(&text)?;
        if text.trim().is_empty() {
            return Ok(None);
        }
        Ok(Some(text))
    }

    fn refused(&self, reason: &str) -> Error {
        let outcome = if self.config.delivery == DeliveryMode::Typing {
            "nothing was typed"
        } else {
            "nothing was delivered"
        };
        Error::Backend(format!("{outcome}: {reason}"))
    }
}

fn validate_recording(recording: &Recording, seconds: u32) -> Result<()> {
    let limit = u64::from(recording.sample_rate) * u64::from(seconds);
    if recording.sample_rate == 0
        || recording.sample_rate > MAX_SAMPLE_RATE
        || u64::try_from(recording.samples.len()).unwrap_or(u64::MAX) > limit
        || recording
            .samples
            .iter()
            .any(|sample| !sample.is_finite() || sample.abs() > 1.0)
    {
        return Err(failure_error("capture returned invalid or oversized audio"));
    }
    Ok(())
}

fn validate_text(text: &str) -> Result<()> {
    if text.len() > MAX_TEXT_BYTES {
        return Err(failure_error("final text exceeds runtime size limit"));
    }
    Ok(())
}

fn panicked() -> Error {
    failure_error("dictation worker stopped unexpectedly")
}

fn failure_error(message: &str) -> Error {
    Error::Backend(message.into())
}

/// A final text for the host. Intentionally does not implement `Debug` or `Display`.
pub struct FinalText {
    /// Operation that produced this final result.
    pub operation: u64,
    /// Final processed text; the host must not log it implicitly.
    pub text: String,
}

/// Cloneable, thread-safe controller; methods never call backend code.
#[derive(Clone)]
pub struct Handle {
    controller: Arc<Controller>,
}

impl Handle {
    /// Accept an action and return its immediate state, not eventual completion.
    ///
    /// Stop/toggle request finalization asynchronously. Cancellation immediately
    /// masks all later results, including failures, from the cancelled generation, and the
    /// next start is accepted at once. A start after a failed load loads again.
    /// A new start or a cancel discards any unconsumed host result and any kept text.
    ///
    /// Retry delivers a text once more of which the sink refused to deliver anything, as a new
    /// operation. The text is then no longer kept, unless nothing is delivered again.
    ///
    /// # Errors
    /// Returns `Busy` for a start (including a toggle that resolves to start) or a retry while
    /// another operation is neither finished nor cancelled, `NothingToRetry` for a retry
    /// without a kept text, or a safe error after shutdown or when IDs exhaust.
    pub fn action(&self, action: Action) -> Result<Status> {
        let shared = &self.controller.shared;
        let mut state = shared.lock();
        if state.shutdown {
            return Err(failure_error("dictation has shut down"));
        }
        let action = if action == Action::Toggle {
            if matches!(state.status, Status::Recording { .. }) {
                Action::Stop
            } else {
                Action::Start
            }
        } else {
            action
        };
        match action {
            Action::Start => {
                if state.active.is_some() {
                    return Err(Error::Busy);
                }
                let operation = state.next_operation()?;
                if state.adapters == Adapters::Failed {
                    state.adapters = Adapters::Wanted;
                    state.load += 1;
                    state.microphone = None;
                }
                state.final_text = None;
                state.kept = None;
                state.active = Some(Active {
                    operation,
                    cancel: Cancellation::new(),
                    stop: false,
                    claimed: false,
                    started: Instant::now(),
                });
                state.status = Status::Recording { operation };
            }
            Action::Stop => {
                if let Some(active) = state.active.as_mut() {
                    // Repeated stop is idempotent, including during inference.
                    active.stop = true;
                }
            }
            Action::Cancel => {
                // Loading goes on: the next start needs the adapters as well.
                state.discard_active();
                state.final_text = None;
                state.kept = None;
                state.status = Status::Idle;
            }
            Action::Retry => {
                if state.active.is_some() {
                    return Err(Error::Busy);
                }
                state.drop_expired();
                if state.kept.is_none() {
                    return Err(Error::NothingToRetry);
                }
                let operation = state.next_operation()?;
                let cancel = Cancellation::new();
                state.active = Some(Active {
                    operation,
                    cancel: cancel.clone(),
                    stop: true,
                    // There is nothing to record.
                    claimed: true,
                    started: Instant::now(),
                });
                state.job = state.kept.take().map(|kept| Job {
                    operation,
                    cancel,
                    content: Content::Text(kept.text.text),
                });
                state.status = Status::Delivering { operation };
            }
            Action::Toggle => unreachable!("toggle is normalized above"),
        }
        let status = state.visible_status();
        drop(state);
        shared.changed.notify_all();
        Ok(status)
    }

    /// Return an immediate redacted state snapshot without waiting on inference.
    #[must_use]
    pub fn status(&self) -> Status {
        self.controller.shared.lock().visible_status()
    }

    /// Consume the sole retained text: the result of host delivery, or in other delivery modes
    /// a text that the sink refused to deliver now, though it might later. The status is then `Failed` with
    /// the reason, and once taken, the text cannot be retried. Never log it or insert it
    /// unasked.
    ///
    /// `None` means no text is retained; silent or blank recordings produce none.
    #[expect(
        clippy::must_use_candidate,
        reason = "Option is already must-use; this method consumes retained output rather than observing it"
    )]
    pub fn take_final_text(&self) -> Option<FinalText> {
        let mut state = self.controller.shared.lock();
        state.drop_expired();
        let kept = state.kept.take().map(|kept| kept.text);
        state.final_text.take().or(kept)
    }

    /// Request shutdown and cancel pending work for every clone. This never joins
    /// the workers; a non-cooperative backend may outlive this call. Any unconsumed
    /// host result is discarded.
    pub fn shutdown(&self) {
        self.controller.shared.shutdown();
    }
}

struct Controller {
    shared: Arc<Shared>,
}

impl Drop for Controller {
    fn drop(&mut self) {
        self.shared.shutdown();
    }
}

struct Active {
    operation: u64,
    cancel: Cancellation,
    stop: bool,
    claimed: bool,
    started: Instant,
}

/// An operation that the capture worker records.
struct Claim {
    operation: u64,
    cancel: Cancellation,
    started: Instant,
    microphone: Microphone,
    /// The load that made the microphone.
    load: u64,
}

/// Work for the engine.
struct Job {
    operation: u64,
    cancel: Cancellation,
    content: Content,
}

enum Content {
    /// A finished recording.
    Recording(Recording),
    /// A kept text to deliver once more.
    Text(String),
}

/// A text of which nothing was delivered.
struct Kept {
    text: FinalText,
    /// On the clock of [`uptime::now`].
    until: Duration,
}

enum Work {
    Load,
    Finish(Job),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Adapters {
    /// The engine worker has to load them.
    #[default]
    Wanted,
    Loading,
    Ready,
    /// The next start wants them again.
    Failed,
}

#[derive(Default)]
struct State {
    status: Status,
    generation: u64,
    active: Option<Active>,
    final_text: Option<FinalText>,
    /// Only while the status is `Failed` because of it.
    kept: Option<Kept>,
    adapters: Adapters,
    /// Number of the current load.
    load: u64,
    /// Absent before the load made it, and while the capture worker uses it.
    microphone: Option<Microphone>,
    job: Option<Job>,
    shutdown: bool,
    /// Whether the capture worker uses the microphone.
    capturing: bool,
    /// Absent after a failed load, and for injected adapters.
    reservation: Option<singleton::Reservation>,
}

impl State {
    fn next_operation(&mut self) -> Result<u64> {
        self.generation = self
            .generation
            .checked_add(1)
            .ok_or_else(|| failure_error("operation identifier exhausted"))?;
        Ok(self.generation)
    }

    fn drop_expired(&mut self) {
        if self
            .kept
            .as_ref()
            .is_some_and(|kept| uptime::now() >= kept.until)
        {
            self.kept = None;
        }
    }

    /// The status for others: a failure also tells how to retry while that is possible.
    fn visible_status(&mut self) -> Status {
        self.drop_expired();
        match &self.status {
            Status::Failed { message } if self.kept.is_some() => Status::Failed {
                message: format!(
                    "{message}; to retry within {} minutes, run `vox retry` from a shortcut while \
                     the target field is focused, or `sleep 3; vox retry` and focus it meanwhile",
                    RETRY_LIMIT.as_secs() / 60
                ),
            },
            status => status.clone(),
        }
    }

    /// Cancel the active operation, if any, and forget it: nothing of it is published later.
    fn discard_active(&mut self) {
        if let Some(active) = self.active.take() {
            active.cancel.cancel();
        }
        self.job = None;
    }

    /// Let another process dictate if there are no adapters, neither loading nor recording.
    fn release_ownership(&mut self) {
        if self.adapters == Adapters::Failed && !self.capturing {
            self.reservation = None;
        }
    }

    fn is_active(&self, operation: u64) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| active.operation == operation)
    }
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    /// Called without the state lock.
    report: Box<dyn Fn(&str) + Send + Sync>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Wait until `take` finds something. `None` after shutdown. Meanwhile drops a kept text
    /// when its time is over, whether or not anybody asks for it.
    fn wait_for<T>(&self, mut take: impl FnMut(&mut State) -> Option<T>) -> Option<T> {
        let mut state = self.lock();
        loop {
            if state.shutdown {
                return None;
            }
            if let Some(found) = take(&mut state) {
                return Some(found);
            }
            state.drop_expired();
            state = if let Some(kept) = &state.kept {
                let remaining = kept.until.saturating_sub(uptime::now());
                self.changed
                    .wait_timeout(state, remaining.min(RETRY_LIMIT_CHECK))
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .0
            } else {
                self.changed
                    .wait(state)
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            };
        }
    }

    fn shutdown(&self) {
        let mut state = self.lock();
        state.shutdown = true;
        state.discard_active();
        state.final_text = None;
        state.kept = None;
        state.status = Status::Idle;
        drop(state);
        self.changed.notify_all();
    }

    fn claim(&self) -> Option<Claim> {
        self.wait_for(|state| {
            let active = state.active.as_mut().filter(|active| !active.claimed)?;
            let microphone = state.microphone.take()?;
            active.claimed = true;
            state.capturing = true;
            Some(Claim {
                operation: active.operation,
                cancel: active.cancel.clone(),
                started: active.started,
                microphone,
                load: state.load,
            })
        })
    }

    fn return_microphone(&self, claim: Claim) {
        let mut state = self.lock();
        // A newer load brings its own, possibly for another device.
        if state.load == claim.load && state.microphone.is_none() {
            state.microphone = Some(claim.microphone);
        }
        state.capturing = false;
        state.release_ownership();
    }

    /// Have the capture ownership for a load. It may still be held, as when only the engine
    /// broke or the recording that a failed load ended has not returned.
    fn reserve(&self, reserve: Option<&mut Reserve>) -> Result<()> {
        let Some(reserve) = reserve else {
            return Ok(());
        };
        // Nobody releases or takes it while the engine loads.
        if self.lock().reservation.is_none() {
            let reservation = reserve()?;
            self.lock().reservation = Some(reservation);
        }
        Ok(())
    }

    fn offer_microphone(&self, microphone: Microphone) {
        self.lock().microphone = Some(microphone);
        self.changed.notify_all();
    }

    fn work(&self) -> Option<Work> {
        self.wait_for(|state| match state.adapters {
            Adapters::Wanted => {
                state.adapters = Adapters::Loading;
                Some(Work::Load)
            }
            Adapters::Ready => state.job.take().map(Work::Finish),
            Adapters::Loading | Adapters::Failed => None,
        })
    }

    fn loaded(&self) {
        self.lock().adapters = Adapters::Ready;
        self.changed.notify_all();
    }

    fn load_failed(&self, error: &Error) {
        let message = format!("dictation could not start: {error}");
        let mut state = self.lock();
        state.adapters = Adapters::Failed;
        state.microphone = None;
        state.release_ownership();
        if state.shutdown {
            return;
        }
        state.discard_active();
        state.status = Status::Failed {
            message: message.clone(),
        };
        drop(state);
        self.changed.notify_all();
        (self.report)(&message);
    }

    /// Load again: at once if a newer operation already records, else for the next start.
    fn engine_broke(&self) {
        let mut state = self.lock();
        state.adapters = if state.active.is_some() {
            Adapters::Wanted
        } else {
            Adapters::Failed
        };
        state.release_ownership();
        drop(state);
        self.changed.notify_all();
    }

    /// After shutdown, once no adapter of the engine runs any more.
    fn engine_ended(&self) {
        let mut state = self.lock();
        state.adapters = Adapters::Failed;
        state.release_ownership();
    }

    /// Hand a recording to the engine, unless its operation was cancelled.
    fn submit(&self, operation: u64, recording: Recording) {
        let mut state = self.lock();
        let Some(active) = state
            .active
            .as_ref()
            .filter(|active| active.operation == operation)
        else {
            return;
        };
        let cancel = active.cancel.clone();
        state.job = Some(Job {
            operation,
            cancel,
            content: Content::Recording(recording),
        });
        state.status = Status::Transcribing { operation };
        drop(state);
        self.changed.notify_all();
    }

    fn start_delivery(&self, operation: u64) -> Result<()> {
        let mut state = self.lock();
        if !state.is_active(operation) {
            return Err(Error::Cancelled);
        }
        state.status = Status::Delivering { operation };
        drop(state);
        self.changed.notify_all();
        Ok(())
    }

    /// Keep a text that the sink refused, in memory only.
    fn keep_text(&self, operation: u64, text: String) {
        let mut state = self.lock();
        if state.is_active(operation) {
            state.kept = Some(Kept {
                text: FinalText { operation, text },
                until: uptime::now() + RETRY_LIMIT,
            });
        }
    }

    /// Publish the outcome, unless the operation was cancelled: never stale text or errors.
    fn complete(&self, operation: u64, outcome: Result<Option<String>>) {
        let mut state = self.lock();
        if !state.is_active(operation) {
            return;
        }
        state.active = None;
        let failed = match outcome {
            Ok(text) => {
                state.final_text = text.map(|text| FinalText { operation, text });
                state.status = Status::Idle;
                false
            }
            // Only messages by the runtime reach this point: every adapter error is replaced
            // at the call boundary above, where some keep the reason of a refused delivery.
            Err(error) => {
                let message = if let Error::Backend(message) = error {
                    message
                } else {
                    "dictation failed; check configured audio, model, and delivery capabilities"
                        .into()
                };
                state.status = Status::Failed { message };
                true
            }
        };
        let status = state.visible_status();
        drop(state);
        self.changed.notify_all();
        if failed && let Status::Failed { message } = status {
            (self.report)(&message);
        }
    }
}

#[cfg(test)]
pub(crate) mod fakes;
#[cfg(test)]
mod tests;

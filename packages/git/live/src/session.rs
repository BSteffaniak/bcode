//! Live state run for clients: a [`Hub`] thread serving any number of subscribers of one
//! repository, and the single-client sessions built on it.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use bcode_git::Repository;

use crate::counts::CountsMode;
use crate::engine::{
    Applied, Engine, EngineConfig, Interest, LiveUpdate, Pending, Request, WatchChange,
};
use crate::scan::ScannerKind;
use crate::source::{ChangeSource, SourceEvent, SourceKind, open};
use crate::subscriber::Subscriber;

/// Quiet time after the last event before work starts, so a burst becomes one batch.
const QUIET: Duration = Duration::from_millis(15);
/// Longest a change waits while events keep arriving.
const LATEST: Duration = Duration::from_millis(100);

/// First wait before watches that could not start are tried again; it doubles each time.
const RETRY_FIRST: Duration = Duration::from_secs(1);
/// Longest wait between such tries.
const RETRY_LONGEST: Duration = Duration::from_secs(60);

/// Receives a subscriber's updates, from the hub's thread.
pub type UpdateSink = Arc<dyn Fn(LiveUpdate) + Send + Sync>;

/// Live state for one client, however it is served.
pub trait LiveSession: Send {
    /// Ask for work beyond reacting to changes.
    fn request(&self, request: Request);

    /// Whether every change is watched now (otherwise only requests are sure to bring
    /// updates). Watches can be lost and come back; an update with the new
    /// [`LiveUpdate::watching`] tells of each change.
    fn watching(&self) -> bool;
}

enum Input {
    Source(SourceEvent),
    Request(Request),
    Subscribe(u64, Repository, EngineConfig, UpdateSink),
    Counts(u64, CountsMode),
    Unsubscribe(u64),
    Stop,
}

/// One repository's live state on its own thread, shared by any number of subscribers.
///
/// Change events and requests are batched (after [`QUIET`] without events, at most
/// [`LATEST`] after the first), so work never overlaps and bursts coalesce; each subscriber
/// then gets what changed for it. Dropping the hub stops it.
pub struct Hub {
    inputs: mpsc::Sender<Input>,
    watching: Arc<AtomicBool>,
    next: AtomicU64,
}

impl Hub {
    /// Start live state for the repository `repo` belongs to, watching with `source` (no
    /// watching when `None` or when the watcher cannot start; see [`Self::watching`]).
    /// Failures to watch reach subscribers as [`LiveUpdate::errors`].
    ///
    /// Once there are subscribers, their configurations replace `scanner`: git's filesystem
    /// monitor is used while any of them (departed ones still retained included) asks for
    /// it, plain scans otherwise.
    #[must_use]
    pub fn start(repo: &Repository, scanner: ScannerKind, source: Option<SourceKind>) -> Self {
        Self::start_retaining(repo, scanner, source, Duration::ZERO)
    }

    /// [`Self::start`], keeping what a departed subscriber's worktree needs (its state,
    /// watches and the other worktrees it measured) up to date for `retain` after it leaves,
    /// so a subscriber coming back is served at once, without scanning.
    #[must_use]
    pub fn start_retaining(
        repo: &Repository,
        scanner: ScannerKind,
        source: Option<SourceKind>,
        retain: Duration,
    ) -> Self {
        let (inputs, receiver) = mpsc::channel();
        let events = inputs.clone();
        let mut errors = Vec::new();
        let source = source.and_then(|kind| {
            open(
                kind,
                Arc::new(move |event| {
                    let _ = events.send(Input::Source(event));
                }),
            )
            .map_err(|error| errors.push(error.to_string()))
            .ok()
        });
        let watching = Arc::new(AtomicBool::new(source.is_some()));
        let engine = Engine::new(repo, scanner);
        let shared = watching.clone();
        let spawned = std::thread::Builder::new()
            .name("bcode-git-live".into())
            .spawn(move || Loop::new(engine, source, shared, errors, retain).run(&receiver));
        drop(spawned);
        Self {
            inputs,
            watching,
            next: AtomicU64::new(1),
        }
    }

    /// Whether every change is watched now (see [`LiveSession::watching`]).
    #[must_use]
    pub fn watching(&self) -> bool {
        self.watching.load(Ordering::Acquire)
    }

    /// Serve a client whose own worktree is `repo`, wanting `config`, reporting to `sink`.
    /// It first gets everything known, then changes. Returns its id.
    ///
    /// While not every change is watched (see [`Self::watching`]), what is known may be what
    /// was found for an earlier client; [`Request::Full`] brings it up to date.
    pub fn subscribe(&self, repo: &Repository, config: EngineConfig, sink: UpdateSink) -> u64 {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let _ = self
            .inputs
            .send(Input::Subscribe(id, repo.clone(), config, sink));
        id
    }

    /// Stop serving client `id`.
    pub fn unsubscribe(&self, id: u64) {
        let _ = self.inputs.send(Input::Unsubscribe(id));
    }

    /// Carry out `request` for client `id`; [`Request::Counts`] concerns that client alone.
    pub fn request(&self, id: u64, request: Request) {
        let _ = self.inputs.send(match request {
            Request::Counts(counts) => Input::Counts(id, counts),
            other => Input::Request(other),
        });
    }
}

impl Drop for Hub {
    fn drop(&mut self) {
        let _ = self.inputs.send(Input::Stop);
    }
}

struct Client {
    repo: Repository,
    subscriber: Subscriber,
    sink: UpdateSink,
    /// [`LiveUpdate::watching`] as last told; `None` before it was told anything.
    told_watching: Option<bool>,
}

/// Some watches are missing, and when they are tried again.
struct Retry {
    at: Instant,
    /// Wait after the next failure.
    wait: Duration,
    /// Clients were told why.
    told: bool,
}

struct Loop {
    engine: Engine,
    source: Option<Box<dyn ChangeSource>>,
    /// Whether every change is watched, for [`Hub::watching`].
    watching: Arc<AtomicBool>,
    /// Set while the source cannot watch everything.
    retry: Option<Retry>,
    clients: BTreeMap<u64, Client>,
    errors: Vec<String>,
    /// How long departed subscribers' interests are kept.
    retain: Duration,
    /// Interests of departed subscribers, by worktree root, until they expire.
    retained: BTreeMap<std::path::PathBuf, (Interest, Instant)>,
}

#[derive(Default)]
struct Round {
    pending: Pending,
    /// Locations whose watch was lost.
    lost: Vec<std::path::PathBuf>,
    interests: bool,
}

impl Loop {
    fn new(
        engine: Engine,
        source: Option<Box<dyn ChangeSource>>,
        watching: Arc<AtomicBool>,
        errors: Vec<String>,
        retain: Duration,
    ) -> Self {
        Self {
            engine,
            source,
            watching,
            retry: None,
            clients: BTreeMap::new(),
            errors,
            retain,
            retained: BTreeMap::new(),
        }
    }

    fn run(mut self, inputs: &mpsc::Receiver<Input>) {
        loop {
            let expiry = self
                .retained
                .values()
                .map(|(_, until)| *until)
                .chain(self.retry.as_ref().map(|retry| retry.at))
                .chain(self.engine.retry_at())
                .min();
            let first = match expiry {
                Some(until) => {
                    match inputs.recv_timeout(until.saturating_duration_since(Instant::now())) {
                        Ok(input) => Some(input),
                        Err(RecvTimeoutError::Timeout) => None,
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
                None => match inputs.recv() {
                    Ok(input) => Some(input),
                    Err(_) => return,
                },
            };
            let mut round = Round::default();
            let woken = first.is_some();
            if let Some(first) = first
                && !self.take(&mut round, first)
            {
                return;
            }
            let now = Instant::now();
            let before = self.retained.len();
            self.retained.retain(|_, (_, until)| *until > now);
            round.interests |= self.retained.len() != before;
            let restored = self.retry_watches(now, &mut round.pending);
            let due = self.engine.retry_at().is_some_and(|at| at <= now);
            if !woken && !round.interests && !restored && !due {
                continue;
            }
            let started = Instant::now();
            loop {
                let wait = QUIET.min(LATEST.saturating_sub(started.elapsed()));
                match inputs.recv_timeout(wait) {
                    Ok(input) => {
                        if !self.take(&mut round, input) {
                            return;
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => break,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
                if started.elapsed() >= LATEST {
                    break;
                }
            }
            self.work(round);
        }
    }

    /// Remember that something is not watched, for clients to know and to try again; `told`
    /// when clients are told why.
    fn lost_watch(&mut self, told: bool) {
        self.watching.store(false, Ordering::Release);
        let retry = self.retry.get_or_insert_with(|| Retry {
            at: Instant::now() + RETRY_FIRST,
            wait: RETRY_FIRST * 2,
            told,
        });
        retry.told |= told;
    }

    /// Try missing watches again when that is due. Once none is missing, everything is
    /// checked again, since changes went unseen meanwhile. Whether there is anything to do or
    /// to tell.
    fn retry_watches(&mut self, now: Instant, pending: &mut Pending) -> bool {
        let (Some(retry), Some(source)) = (&mut self.retry, &mut self.source) else {
            return false;
        };
        if retry.at > now {
            return false;
        }
        if let Err(error) = source.restore() {
            retry.at = Instant::now() + retry.wait;
            retry.wait = (retry.wait * 2).min(RETRY_LONGEST);
            let told = std::mem::replace(&mut retry.told, true);
            if !told {
                self.errors.push(error.to_string());
            }
            return !told;
        }
        self.retry = None;
        self.watching.store(true, Ordering::Release);
        self.engine.rescan(None, pending);
        true
    }

    /// Add one input to `round`; `false` to stop.
    fn take(&mut self, round: &mut Round, input: Input) -> bool {
        match input {
            Input::Stop => return false,
            Input::Request(request) => round.pending.request(request),
            Input::Source(SourceEvent::Changed(paths)) => {
                for path in paths {
                    self.engine.route(&path, &mut round.pending);
                }
            }
            Input::Source(SourceEvent::Rescan(path)) => {
                self.engine.rescan(path.as_deref(), &mut round.pending);
            }
            Input::Source(SourceEvent::Degraded(message)) => {
                self.errors.push(message);
                self.lost_watch(true);
            }
            Input::Source(SourceEvent::Lost(path)) => {
                Engine::lost(&mut round.pending);
                round.lost.push(path);
            }
            Input::Source(SourceEvent::Health(health)) => self.engine.note_health(health),
            Input::Subscribe(id, repo, config, sink) => {
                let root = Engine::root_of(&repo);
                self.retained.remove(&root);
                let subscriber = Subscriber::new(root, config);
                self.clients.insert(
                    id,
                    Client {
                        repo,
                        subscriber,
                        sink,
                        told_watching: None,
                    },
                );
                round.interests = true;
            }
            Input::Counts(id, counts) => {
                if let Some(client) = self.clients.get_mut(&id) {
                    let mut config = client.subscriber.config();
                    config.counts = counts;
                    client.subscriber.set_config(config);
                    round.interests = true;
                }
            }
            Input::Unsubscribe(id) => {
                if let Some(client) = self.clients.remove(&id) {
                    if !self.retain.is_zero() {
                        self.retained.insert(
                            Engine::root_of(&client.repo),
                            (
                                Interest {
                                    repo: client.repo,
                                    config: client.subscriber.config(),
                                },
                                Instant::now() + self.retain,
                            ),
                        );
                    }
                    round.interests = true;
                }
            }
        }
        true
    }

    fn work(&mut self, mut round: Round) {
        if round.interests {
            // Whoever is new does not wait for what failed before.
            self.engine.retry_now();
            let mut interests: Vec<Interest> = self
                .clients
                .values()
                .map(|client| Interest {
                    repo: client.repo.clone(),
                    config: client.subscriber.config(),
                })
                .collect();
            // Departed subscribers' worktrees stay kept, unless a subscriber shows them.
            let shown: std::collections::BTreeSet<_> = interests
                .iter()
                .map(|interest| Engine::root_of(&interest.repo))
                .collect();
            interests.extend(
                self.retained
                    .iter()
                    .filter(|(root, _)| !shown.contains(*root))
                    .map(|(_, (interest, _))| interest.clone()),
            );
            let fsmonitor = interests
                .iter()
                .any(|interest| interest.config.scanner == ScannerKind::Fsmonitor);
            self.engine.set_interests(interests);
            self.engine.set_scanner(if fsmonitor {
                ScannerKind::Fsmonitor
            } else {
                ScannerKind::Plain
            });
        }
        // Watch newly kept worktrees before scanning them, so no change slips between.
        self.engine.prepare(&mut round.pending);
        self.register();
        // A worktree that was removed is not wanted any more.
        if round.lost.iter().any(|path| self.engine.watches(path)) {
            self.lost_watch(false);
        }
        let mut applied = self.engine.apply(round.pending);
        self.register();
        self.report(&mut applied);
        self.track();
        // Clients have their own worktrees; the others' totals follow.
        if self.engine.owes_scans() {
            self.engine.prepare_owed();
            self.register();
            let mut applied = self.engine.scan_owed();
            self.report(&mut applied);
            self.track();
        }
    }

    /// Tell each client what changed for it in the round that produced `applied`, and what
    /// failed since the last report.
    fn report(&mut self, applied: &mut Applied) {
        applied
            .errors
            .extend(self.errors.drain(..).map(|message| (None, message)));
        let watching = self.watching.load(Ordering::Acquire);
        if let Some(source) = &self.source {
            self.engine.note_watching(source.counters());
        }
        for client in self.clients.values_mut() {
            let mut update = client.subscriber.report(&self.engine, applied);
            update.watching = watching;
            if client.told_watching != Some(watching) || !update.is_empty() {
                client.told_watching = Some(watching);
                (client.sink)(update);
            }
        }
    }

    /// Have the source follow what git does where that is ignored. Reading that takes a while
    /// in a large repository, so clients are told what is known first.
    fn track(&mut self) {
        let Some(source) = self.source.as_mut().filter(|source| source.prunes()) else {
            return;
        };
        let (tracked, errors) = self.engine.take_tracked();
        for (root, tracked) in tracked {
            source.track(&root, &tracked);
        }
        if !errors.is_empty() {
            self.report(&mut Applied {
                errors: errors.into_iter().map(|message| (None, message)).collect(),
                ..Applied::default()
            });
        }
    }

    /// Start or stop the watches the engine asks for.
    fn register(&mut self) {
        let changes = self.engine.take_watch_changes();
        let Some(source) = self.source.as_mut() else {
            return;
        };
        let mut lost = false;
        for change in changes {
            let result = match change {
                WatchChange::Watch(target) => source.watch(&target),
                WatchChange::Unwatch(path) => source.unwatch(&path),
            };
            if let Err(error) = result {
                self.errors.push(error.to_string());
                lost = true;
            }
        }
        if lost {
            self.lost_watch(true);
        }
    }
}

/// Live state for a single client, served in this process by its own [`Hub`].
pub struct LocalSession {
    hub: Hub,
    id: u64,
}

impl LocalSession {
    /// Serve the worktree of `repo` as `config` asks, watching with `source` (no watching
    /// when `None`), reporting to `sink`. Everything is scanned once first. When the watcher
    /// cannot start, the session runs without it, says so through
    /// [`LiveSession::watching`], and reports why in its first update.
    #[must_use]
    pub fn start(
        repo: &Repository,
        config: EngineConfig,
        source: Option<SourceKind>,
        sink: UpdateSink,
    ) -> Self {
        let hub = Hub::start(repo, config.scanner, source);
        let id = hub.subscribe(repo, config, sink);
        Self { hub, id }
    }
}

impl LiveSession for LocalSession {
    fn request(&self, request: Request) {
        self.hub.request(self.id, request);
    }

    fn watching(&self) -> bool {
        self.hub.watching()
    }
}

/// Live state for a single client run synchronously on the caller's thread, without
/// watching: each request returns its update. For tests and headless use.
pub struct InlineSession {
    engine: Engine,
    repo: Repository,
    subscriber: Subscriber,
}

impl InlineSession {
    /// Serve the worktree of `repo` as `config` asks.
    #[must_use]
    pub fn new(repo: &Repository, config: EngineConfig) -> Self {
        let mut engine = Engine::new(repo, config.scanner);
        engine.set_interests(vec![Interest {
            repo: repo.clone(),
            config,
        }]);
        Self {
            engine,
            repo: repo.clone(),
            subscriber: Subscriber::new(Engine::root_of(repo), config),
        }
    }

    /// Carry out `request` now and say what changed.
    pub fn request(&mut self, request: Request) -> LiveUpdate {
        let mut pending = Pending::default();
        match request {
            Request::Counts(counts) => {
                let mut config = self.subscriber.config();
                config.counts = counts;
                self.subscriber.set_config(config);
                self.engine.set_interests(vec![Interest {
                    repo: self.repo.clone(),
                    config,
                }]);
            }
            other => pending.request(other),
        }
        self.engine.retry_now();
        let mut applied = self.engine.apply(pending);
        if self.engine.owes_scans() {
            applied.errors.extend(self.engine.scan_owed().errors);
        }
        self.subscriber.report(&self.engine, &applied)
    }
}

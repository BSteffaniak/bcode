//! `machine-runs/v1`: the commands on machines that this computer began, for whoever asks Bcode's server.
//!
//! One task sees to each command until that is over. While somebody follows it, the task has its output;
//! otherwise it only waits for the end, which the machine tells. What is known of a command is in a file, so
//! that the next server goes on with it.
use super::{
    Begins, End, Failed, Hears, Input, Part, Run, Stream, There,
    folders::{Changes, Lacks, is_within},
    pause,
};
use crate::{
    cli::{now, printable_lines},
    find::{Looked, Purpose, look_up},
    placement::going::For,
    providers::Providers,
    record::{self, Locked},
    rest::{self, LOOK, Used},
    setup::quote,
};
use bcode_client::{BcodeClient, DaemonAvailability};
use bcode_machine_models::{
    Machine,
    runs::{
        self as api, FollowRequest, Followed, InputRequest, InputTaken, RunId, RunList, RunMachine,
        RunNews, RunPart, RunPosition, RunRequest, RunState, RunStop, RunsRequest,
    },
};
use bcode_plugin_sdk::notifications::NotificationFeed;
use bmux_plugin_sdk::author::{self, Call};
use futures_util::{
    FutureExt as _,
    future::{BoxFuture, join},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{mpsc, watch},
    time::Instant,
};

/// The longest that somebody may wait for news in one call.
const LONGEST_WAIT: Duration = Duration::from_secs(10);
/// How many commands may be followed or named in one call.
const MOST_NAMED: usize = 64;
/// How many are listed.
const MOST_LISTED: usize = 500;
/// How much output or input one call may have.
const MOST_BYTES: usize = 512 << 10;
/// How much output is kept here of each stream until it is read.
const KEPT_BYTES: usize = 4 << 20;
/// A command that did not begin is given up when nobody followed it for so long.
const ATTENDED: Duration = Duration::from_mins(1);
/// Whoever followed a command comes back for more within this.
const FOLLOWED: Duration = Duration::from_secs(30);
/// How long what was printed is kept here after the end.
const RESTS: Duration = Duration::from_mins(5);
/// How long the input of a command may be quiet.
const QUIET: Duration = Duration::from_mins(1);
/// How long the answer of a machine that is only looked at may take.
const LOOK_LIMIT: Duration = Duration::from_secs(30);
/// Longest pause until a machine that a command waits for is tried again.
const LONGEST_TRY: Duration = Duration::from_mins(1);
/// After this, an end that was asked for is asked for once more.
const ENDS_AGAIN: Duration = Duration::from_secs(20);
/// Seconds that a command which is over stays known.
const REMEMBERED: u64 = 7 * 24 * 60 * 60;
/// How many folders are sent or brought at once.
const TRANSFERS: usize = 4;
/// So long after the start of the server, commands of an earlier one go on.
const SETTLED: Duration = Duration::from_secs(3);

/// The commands of this computer, for the plugin.
#[derive(Default)]
pub struct Runs {
    feed: NotificationFeed,
    engine: OnceLock<(Arc<Engine>, tokio::runtime::Handle)>,
}

impl Runs {
    /// Tells of every command that began or ended.
    pub const fn feed(&self) -> &NotificationFeed {
        &self.feed
    }

    /// Go on with what an earlier server began, if there is anything.
    pub fn wake(&self) {
        if !has_unfinished(&directory()) {
            return;
        }
        if let Ok((engine, tasks)) = self.engine() {
            let engine = Arc::clone(engine);
            tasks.spawn(async move {
                // Other plugins are not there yet either.
                tokio::time::sleep(SETTLED).await;
                engine.resume().await;
            });
        }
    }

    fn engine(&self) -> author::Result<&(Arc<Engine>, tokio::runtime::Handle)> {
        if let Some(engine) = self.engine.get() {
            return Ok(engine);
        }
        // The commands go on when the call that began one is over.
        let tasks = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("bcode-machine-runs")
            .enable_all()
            .build()
            .map_err(|error| failed("runs_failed", error.to_string()))?;
        let handle = tasks.handle().clone();
        let mut own = Some(tasks);
        let engine = self.engine.get_or_init(|| {
            // It lasts as long as this process.
            std::mem::forget(own.take());
            let engine = Engine::new(Box::new(Here::new()), directory(), self.feed.clone());
            (engine, handle)
        });
        if let Some(own) = own {
            own.shutdown_background();
        } else {
            let resumes = Arc::clone(&engine.0);
            engine.1.spawn(async move { resumes.resume().await });
        }
        Ok(engine)
    }

    /// Have something done where the tasks of commands are.
    pub(super) async fn on<T: Send + 'static>(
        &self,
        does: impl FnOnce(Arc<Engine>) -> BoxFuture<'static, author::Result<T>>,
    ) -> author::Result<T> {
        let (engine, tasks) = self.engine()?;
        let done = tasks.spawn(does(Arc::clone(engine))).await;
        done.map_err(|error| failed("runs_failed", error.to_string()))?
    }
}

impl api::v1::MachineRuns for crate::MachinesPlugin {
    async fn start(&self, _cx: &Call, request: RunRequest) -> author::Result<RunNews> {
        let runs = self.runs();
        runs.on(|engine| async move { engine.start(request).await }.boxed())
            .await
    }

    async fn follow(&self, _cx: &Call, request: FollowRequest) -> author::Result<Followed> {
        let runs = self.runs();
        runs.on(|engine| async move { engine.follow(request).await }.boxed())
            .await
    }

    async fn give_input(&self, _cx: &Call, request: InputRequest) -> author::Result<InputTaken> {
        let runs = self.runs();
        runs.on(|engine| async move { engine.give_input(request).await }.boxed())
            .await
    }

    async fn cancel(&self, _cx: &Call, request: RunId) -> author::Result<api::Run> {
        let runs = self.runs();
        runs.on(|engine| async move { engine.cancel(&request.id) }.boxed())
            .await
    }

    async fn forget(&self, _cx: &Call, request: RunId) -> author::Result<()> {
        let runs = self.runs();
        runs.on(|engine| async move { engine.forget(&request.id) }.boxed())
            .await
    }

    async fn list_runs(&self, _cx: &Call, request: RunsRequest) -> author::Result<RunList> {
        let runs = self.runs();
        runs.on(|engine| async move { engine.list(&request) }.boxed())
            .await
    }
}

pub(super) fn failed(code: &'static str, why: impl Into<String>) -> author::Error {
    author::Error::service(code, why)
}

fn unknown(id: &str) -> author::Error {
    failed("run_unknown", format!("no command {id} is known here"))
}

fn directory() -> PathBuf {
    record::directory().join("runs")
}

/// Gives the providers of machines, as they are now.
pub(super) trait Reaches: Send + Sync {
    fn providers(&self) -> BoxFuture<'_, Result<Providers<'_>, String>>;
}

/// This computer's Bcode, whose server is this process.
struct Here(BcodeClient);

impl Here {
    fn new() -> Self {
        let client = BcodeClient::default_endpoint_without_runtime_context();
        let patience = client.request_timeout().max(crate::cli::PROVIDER_LIMIT);
        let client = client.with_request_timeout(patience);
        // One that ends must not start another one.
        Self(client.with_daemon_availability(DaemonAvailability::RequireRunning))
    }
}

impl Reaches for Here {
    fn providers(&self) -> BoxFuture<'_, Result<Providers<'_>, String>> {
        Box::pin(crate::providers::enabled(&self.0))
    }
}

pub(super) struct Engine {
    pub(super) reaches: Box<dyn Reaches>,
    /// By working copy, the command that has it.
    pub(super) copies: Mutex<BTreeMap<String, String>>,
    directory: PathBuf,
    feed: NotificationFeed,
    runs: Mutex<BTreeMap<String, Arc<Held>>>,
    /// Changes with every command.
    pub(super) news: watch::Sender<u64>,
    pub(super) transfers: tokio::sync::Semaphore,
    /// Held while this process sees to the commands of earlier ones.
    lock: tokio::sync::OnceCell<Option<Locked>>,
}

/// What is written of a command.
#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Kept {
    /// Without what its environment has besides.
    pub(super) request: RunRequest,
    pub(super) run: api::Run,
    /// The machine may have begun it.
    #[serde(default)]
    may_run: bool,
    /// Its environment had more, which nobody has any more.
    #[serde(default)]
    had_environment: bool,
    /// Not all of its input was given.
    #[serde(default)]
    lacks_input: bool,
    /// What its folder is called on the machine.
    #[serde(default)]
    pub(super) place: Option<String>,
    #[serde(default)]
    pub(super) changes: Option<Changes>,
}

/// What this process has of a command.
pub(super) struct Now {
    pub(super) kept: Kept,
    environment: BTreeMap<String, String>,
    problem: Option<String>,
    printed: [Printed; 2],
    /// Somebody wants the output from here on, which is not among what is here.
    seeks: [Option<u64>; 2],
    followers: usize,
    followed: Instant,
    is_driven: bool,
    /// What the command gets as input. Taken when it begins.
    input: Option<mpsc::Receiver<Vec<u8>>>,
}

/// Somebody's side of the input of a command.
struct Given {
    to: Option<mpsc::Sender<Vec<u8>>>,
    at: u64,
}

pub(super) struct Held {
    now: Mutex<Now>,
    given: tokio::sync::Mutex<Given>,
    /// When something was given last, to be read while more is.
    given_at: Mutex<Instant>,
    /// Changes with all that is of interest here.
    changes: watch::Sender<u64>,
}

/// Output that was read from the machine, until whoever follows the command has it.
#[derive(Default)]
struct Printed {
    begin: u64,
    bytes: VecDeque<u8>,
    /// Somebody has it up to here.
    read: u64,
    /// The machine has nothing from before.
    floor: u64,
    /// The next part is to begin here, or the machine lacks what is before it.
    expects: Option<u64>,
}

impl Printed {
    fn end(&self) -> u64 {
        self.begin + self.bytes.len() as u64
    }

    fn add(&mut self, at: u64, bytes: &[u8]) {
        if self.expects.take().is_some_and(|expects| expects < at) || at > self.end() {
            self.floor = self.floor.max(at);
        }
        if at != self.end() || self.bytes.is_empty() {
            self.bytes.clear();
            self.begin = at;
        }
        self.bytes.extend(bytes);
    }

    /// Whether there is room for more, once what somebody has is gone.
    fn has_room(&mut self) -> bool {
        if self.bytes.len() < KEPT_BYTES {
            return true;
        }
        let read = usize::try_from(self.read.saturating_sub(self.begin)).unwrap_or(usize::MAX);
        let goes = read.min(self.bytes.len());
        self.bytes.drain(..goes);
        self.begin += goes as u64;
        self.bytes.len() < KEPT_BYTES
    }

    /// Read again from here.
    fn begin_at(&mut self, at: u64) {
        self.bytes.clear();
        self.begin = at;
        self.expects = Some(at);
    }

    fn part(&self, from: u64, most: usize) -> Option<RunPart> {
        let from = from.max(self.floor);
        if from < self.begin || from >= self.end() {
            return None;
        }
        let skips = usize::try_from(from - self.begin).ok()?;
        let bytes = self.bytes.iter().skip(skips).take(most).copied();
        Some(RunPart {
            at: from,
            bytes: bytes.collect(),
        })
    }

    /// Whether somebody who has so much needs what is not here, and will not come by itself.
    fn lacks(&self, from: u64) -> bool {
        let from = from.max(self.floor);
        from < self.begin || from > self.end() && self.bytes.is_empty()
    }

    /// Nothing more comes, of so much in all.
    fn finish(&mut self, all: u64) {
        if self.end() < all {
            self.begin_at(all);
        }
        if self.bytes.is_empty() {
            self.floor = all;
        }
        self.expects = None;
    }
}

pub(super) const fn is_over(state: RunState) -> bool {
    matches!(
        state,
        RunState::Ended | RunState::NotStarted | RunState::Lost
    )
}

impl Now {
    const fn is_over(&self) -> bool {
        is_over(self.kept.run.state)
    }

    fn is_followed(&self) -> bool {
        self.followers > 0 || self.followed.elapsed() < FOLLOWED
    }

    const fn sizes(&self) -> [u64; 2] {
        [self.kept.run.out_bytes, self.kept.run.err_bytes]
    }

    /// Whether somebody who has so much has all of it.
    fn is_all(&self, has: [u64; 2]) -> bool {
        let sizes = self.sizes();
        self.is_over() && (0..2).all(|of| has[of].max(self.printed[of].floor) >= sizes[of])
    }

    /// How it is to be seen to, on a machine that sleeps by itself or not.
    fn way(&self, sleeps: bool) -> Way {
        if self.is_followed() || self.is_over() {
            Way::Output
        } else if sleeps && !self.kept.request.unattended && self.kept.run.stop.is_none() {
            Way::Look
        } else {
            Way::End
        }
    }

    /// Remember that somebody has so much. Returns whether the rest is on the machine alone.
    fn has_read(&mut self, has: [u64; 2]) -> bool {
        let sizes = self.sizes();
        let is_over = self.is_over();
        let mut seeks = false;
        for (of, has) in has.into_iter().enumerate() {
            let printed = &mut self.printed[of];
            printed.read = printed.read.max(has);
            let from = has.max(printed.floor);
            let is_left = is_over && from < sizes[of] && printed.part(from, 1).is_none();
            if printed.lacks(has) || is_left {
                self.seeks[of] = Some(from);
                seeks = true;
            }
        }
        seeks
    }

    /// What somebody who has so much does not have.
    fn news(&self, has: [u64; 2], most: &mut usize) -> RunNews {
        let mut part = |of: usize| {
            let part = self.printed[of]
                .part(has[of], *most)
                .filter(|part| !part.bytes.is_empty());
            *most -= part.as_ref().map_or(0, |part| part.bytes.len());
            part
        };
        RunNews {
            out: part(0),
            err: part(1),
            run: self.kept.run.clone(),
            problem: self.problem.clone(),
        }
    }
}

/// How a task sees to a command that began.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Way {
    /// Its output is wanted.
    Output,
    /// Only its end, which the machine tells.
    End,
    /// The machine sleeps unless somebody is connected, so that it is only looked at now and then.
    Look,
}

impl Held {
    fn new(kept: Kept, environment: BTreeMap<String, String>) -> Self {
        let (to, input) = mpsc::channel(2);
        let last = Instant::now();
        let has_input = kept.request.input && !kept.may_run;
        Self {
            now: Mutex::new(Now {
                kept,
                environment,
                problem: None,
                printed: <[Printed; 2]>::default(),
                seeks: [None; 2],
                followers: 0,
                followed: last,
                is_driven: false,
                input: has_input.then_some(input),
            }),
            given: tokio::sync::Mutex::new(Given {
                to: has_input.then_some(to),
                at: 0,
            }),
            given_at: Mutex::new(last),
            changes: watch::Sender::new(0),
        }
    }

    fn now(&self) -> MutexGuard<'_, Now> {
        self.now.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Do something with it, for as short as that takes.
    pub(super) fn with<T>(&self, does: impl FnOnce(&mut Now) -> T) -> T {
        does(&mut self.now())
    }

    fn change(&self) {
        self.changes.send_modify(|count| *count += 1);
    }

    /// Returns when this is so, looking whenever something changes and at the time that it tells.
    async fn until<T>(&self, mut is_so: impl FnMut(&mut Now) -> Result<T, Option<Instant>>) -> T {
        let mut changes = self.changes.subscribe();
        loop {
            changes.borrow_and_update();
            let answer = is_so(&mut self.now());
            let next = match answer {
                Ok(answer) => return answer,
                Err(next) => next,
            };
            let sleeps = async {
                match next {
                    Some(next) => tokio::time::sleep_until(next).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                _ = changes.changed() => {}
                () = sleeps => {}
            }
        }
    }

    /// Returns when a command that did not begin is not to begin any more, and why.
    async fn is_given_up(&self) -> (Option<RunStop>, String) {
        self.until(|now| {
            let run = &now.kept.run;
            if now.kept.may_run {
                return Err(None);
            }
            if run.stop.is_some() {
                return Ok((run.stop, "it was cancelled before it began".to_owned()));
            }
            let is_alone = !now.kept.request.unattended && now.followers == 0;
            let mut next = is_alone.then(|| now.followed + ATTENDED);
            if next.is_some_and(|gives_up| gives_up <= Instant::now()) {
                return Ok((None, "nobody waited for it any more".to_owned()));
            }
            // At once is left to whoever tries, so that it is tried once.
            if let Some(seconds @ 1..) = now.kept.request.wait_seconds {
                let over = run.asked_at_ms.saturating_add(seconds.saturating_mul(1000));
                let left = Duration::from_millis(over.saturating_sub(now_ms()));
                if left.is_zero() {
                    let why = run.detail.clone();
                    let why = why.unwrap_or_else(|| "its machine was not ready".to_owned());
                    return Ok((None, format!("it waited for {seconds} s: {why}")));
                }
                let over = Instant::now() + left;
                next = Some(next.map_or(over, |next: Instant| next.min(over)));
            }
            Err(next)
        })
        .await
    }

    /// Returns when the output of a command is wanted, or not any more, unlike before.
    async fn is_other(&self, way: Way, sleeps: bool) {
        self.until(|now| {
            if way != now.way(sleeps) || now.seeks.iter().any(Option::is_some) {
                return Ok(());
            }
            Err((way == Way::Output && now.followers == 0).then(|| now.followed + FOLLOWED))
        })
        .await;
    }

    /// Take what the machine tells of the output, as fast as somebody reads it.
    async fn collect(&self, engine: &Engine, mut parts: mpsc::Receiver<Part>) {
        while let Some(part) = parts.recv().await {
            let of = part.stream as usize;
            self.until(|now| {
                if now.printed[of].has_room() {
                    Ok(())
                } else {
                    Err(None)
                }
            })
            .await;
            self.with(|now| {
                now.printed[of].add(part.at, &part.bytes);
                let end = now.printed[of].end();
                let run = &mut now.kept.run;
                let size = match part.stream {
                    Stream::Output => &mut run.out_bytes,
                    Stream::Errors => &mut run.err_bytes,
                };
                *size = end.max(*size);
                run.seen_at_ms = Some(now_ms());
            });
            engine.tell(self);
        }
    }
}

/// Counts whoever follows commands, for as long as this lives.
struct Follows(Vec<Arc<Held>>);

impl Follows {
    fn new(runs: Vec<Arc<Held>>) -> Self {
        for run in &runs {
            run.now().followers += 1;
        }
        Self(runs)
    }
}

impl Drop for Follows {
    fn drop(&mut self) {
        for run in &self.0 {
            let mut now = run.now();
            now.followers -= 1;
            now.followed = Instant::now();
            drop(now);
            run.change();
        }
    }
}

/// What a machine tells of a command beside its output.
struct Listens<'a> {
    engine: &'a Engine,
    held: &'a Held,
    /// Only until it began. What runs there keeps the machine by itself.
    used: Mutex<Option<Used>>,
}

impl Hears for Listens<'_> {
    fn note(&self, text: &str) {
        self.held.now().problem = Some(printable_lines(text));
        self.engine.tell(self.held);
    }

    fn is_there(&self) {
        let began = self.held.with(|now| {
            now.problem = None;
            let run = &mut now.kept.run;
            run.seen_at_ms = Some(now_ms());
            let began = matches!(run.state, RunState::Waiting | RunState::Preparing);
            if began {
                run.state = RunState::Running;
                run.began_at_ms = Some(now_ms());
            }
            if !is_over(run.state) {
                run.detail = None;
            }
            began
        });
        drop(
            self.used
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take(),
        );
        if began {
            self.engine.save(self.held);
        }
        self.engine.tell(self.held);
    }

    fn has(&self, sizes: [u64; 2]) {
        self.held.with(|now| {
            [now.kept.run.out_bytes, now.kept.run.err_bytes] = sizes;
        });
    }

    fn skipped(&self, _bytes: u64) {
        // Whoever reads sees it at the position of the next part.
    }
}

impl Engine {
    fn new(reaches: Box<dyn Reaches>, directory: PathBuf, feed: NotificationFeed) -> Arc<Self> {
        let runs = load(&directory);
        let runs = runs.into_iter().map(|kept| {
            let id = kept.run.id.clone();
            (id, Arc::new(Held::new(kept, BTreeMap::new())))
        });
        Arc::new(Self {
            runs: Mutex::new(runs.collect()),
            reaches,
            copies: Mutex::default(),
            directory,
            feed,
            news: watch::Sender::new(0),
            transfers: tokio::sync::Semaphore::new(TRANSFERS),
            lock: tokio::sync::OnceCell::new(),
        })
    }

    fn runs(&self) -> MutexGuard<'_, BTreeMap<String, Arc<Held>>> {
        self.runs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The command that was recorded so, which is a new one unless it is known.
    fn known(&self, kept: &Kept, environment: BTreeMap<String, String>) -> Arc<Held> {
        let new = || Arc::new(Held::new(kept.clone(), environment));
        Arc::clone(self.runs().entry(kept.run.id.clone()).or_insert_with(new))
    }

    pub(super) fn held(&self, id: &str) -> author::Result<Arc<Held>> {
        self.runs().get(id).cloned().ok_or_else(|| unknown(id))
    }

    /// Wake whoever waits for news of a command.
    pub(super) fn tell(&self, held: &Held) {
        held.change();
        self.news.send_modify(|count| *count += 1);
    }

    /// Write a new state of a command, and tell everybody of it.
    pub(super) fn save(&self, held: &Held) {
        let kept = held.now().kept.clone();
        if let Err(error) = write(&self.directory, &kept) {
            eprintln!("a command on a machine could not be recorded: {error}");
        }
        self.feed.notify([kept.run.id]);
        self.tell(held);
    }

    /// Go on with the commands of an earlier server, once that ended.
    async fn resume(self: Arc<Self>) {
        let engine = Arc::clone(&self);
        let lock = self.lock.get_or_init(|| async move {
            let locks = move || {
                std::fs::create_dir_all(&engine.directory)?;
                let file = std::fs::File::create(engine.directory.join("lock"))?;
                file.lock().map(|()| Locked::new(file))
            };
            tokio::task::spawn_blocking(locks).await.ok()?.ok()
        });
        if lock.await.is_none() {
            return;
        }
        // The other one may have written more.
        for kept in load(&self.directory) {
            let held = self.known(&kept, BTreeMap::new());
            held.with(|now| {
                if !now.is_driven {
                    now.kept = kept;
                }
            });
        }
        let runs: Vec<_> = self.runs().values().cloned().collect();
        // These have their folders there, before any other command begins.
        for held in &runs {
            let running = held.with(|now| {
                let kept = &now.kept;
                (kept.may_run && !now.is_over()).then(|| kept.clone())
            });
            if let Some(Kept { request, run, .. }) = running
                && let (Some(on), Some(folder)) = (&run.on, &request.folder)
            {
                self.takes(&run.id, on, folder);
            }
        }
        for held in runs {
            let is_left = held.with(|now| {
                if now.is_over() || now.is_driven {
                    return false;
                }
                // Nobody has the rest of these any more.
                if now.kept.lacks_input && now.kept.may_run {
                    now.kept.run.stop.get_or_insert(RunStop::InputLost);
                } else if !now.kept.may_run && (now.kept.had_environment || now.kept.request.input)
                {
                    let why = "Bcode restarted before it began, and does not keep its environment or \
                               input";
                    now.kept.run.state = RunState::NotStarted;
                    now.kept.run.ended_at_ms = Some(now_ms());
                    now.kept.run.detail = Some(why.to_owned());
                }
                true
            });
            if !is_left {
                continue;
            }
            if held.now().is_over() {
                self.save(&held);
            } else {
                self.drive(&held);
            }
        }
    }

    pub(super) async fn start(self: Arc<Self>, mut request: RunRequest) -> author::Result<RunNews> {
        let invalid = |why: &str| failed("invalid_request", why);
        if uuid::Uuid::try_parse(&request.id).is_err() {
            return Err(invalid("the identifier is no UUID"));
        }
        if request.command.trim().is_empty() {
            return Err(invalid("there is no command"));
        }
        if request.env.keys().any(|name| !is_variable(name)) {
            return Err(invalid(
                "a variable of the environment has a name that no shell takes",
            ));
        }
        let below = request
            .folder
            .as_ref()
            .and_then(|folder| folder.directory.as_deref());
        if below.is_some_and(|below| !is_within(below)) {
            return Err(invalid("the directory is not within the folder"));
        }
        let waits = waits(request.wait_ms);
        // How long the answer may take makes it no other one.
        request.wait_ms = 0;
        let environment = std::mem::take(&mut request.env);
        let known = self.runs().get(&request.id).cloned();
        let held = if let Some(known) = known {
            known
        } else {
            let on = self.machine(&request).await?;
            let run = api::Run {
                id: request.id.clone(),
                machine: request.machine.clone(),
                on,
                command: request.command.clone(),
                session: request.session.clone(),
                group: request.group.clone(),
                state: RunState::Waiting,
                detail: None,
                stop: None,
                exit_code: None,
                asked_at_ms: now_ms(),
                began_at_ms: None,
                ended_at_ms: None,
                seen_at_ms: None,
                out_bytes: 0,
                err_bytes: 0,
                changed_files: None,
            };
            let kept = Kept {
                lacks_input: request.input,
                had_environment: !environment.is_empty(),
                request: request.clone(),
                run,
                may_run: false,
                place: None,
                changes: None,
            };
            // Without that, nobody would know of it after a restart.
            write(&self.directory, &kept).map_err(|error| failed("runs_failed", error))?;
            let held = self.known(&kept, environment);
            self.clean();
            held
        };
        if held.now().kept.request != request {
            let why = format!("{} was used for another command", request.id);
            return Err(failed("run_exists", why));
        }
        let position = RunPosition {
            id: request.id,
            out: 0,
            err: 0,
        };
        let news = self.news(vec![position], waits).await?;
        let mut news = news.into_iter();
        news.next()
            .ok_or_else(|| failed("runs_failed", "the command is gone"))
    }

    /// The machine that a request names. None when nobody can tell now.
    async fn machine(&self, request: &RunRequest) -> author::Result<Option<RunMachine>> {
        // Whoever knows both needs no list of all machines.
        if let (Some(id), Some((provider, name))) =
            (&request.machine_id, request.machine.split_once('/'))
        {
            return Ok(Some(RunMachine {
                provider: provider.to_owned(),
                id: id.clone(),
                name: name.to_owned(),
            }));
        }
        let Ok(providers) = self.reaches.providers().await else {
            return Ok(None);
        };
        providers.mean_only(request.machine_id.clone());
        match look_up(&providers, &request.machine, Purpose::Use).await {
            Ok(Looked::Found(provider, machine)) => Ok(Some(RunMachine {
                provider: provider.info.provider_id.clone(),
                id: machine.id,
                name: machine.name,
            })),
            Ok(Looked::Missing(answers)) if answers.problems().next().is_none() => {
                let why = crate::find::missing(&request.machine, &answers).await;
                Err(failed("machine_unknown", printable_lines(&why)))
            }
            // A provider may tell later.
            Ok(Looked::Missing(_)) => Ok(None),
            Err(why) => Err(failed("machine_ambiguous", printable_lines(&why))),
        }
    }

    async fn follow(self: Arc<Self>, request: FollowRequest) -> author::Result<Followed> {
        if request.runs.len() > MOST_NAMED {
            return Err(failed("invalid_request", "these are more than 64 commands"));
        }
        let waits = waits(request.wait_ms);
        let runs = self.news(request.runs, waits).await?;
        Ok(Followed { runs })
    }

    /// The commands with news, or all when the time is over.
    async fn news(
        self: &Arc<Self>,
        runs: Vec<RunPosition>,
        waits: Duration,
    ) -> author::Result<Vec<RunNews>> {
        let until = Instant::now() + waits;
        let mut changes = self.news.subscribe();
        let all = runs.iter().map(|run| self.held(&run.id));
        let all = all.collect::<author::Result<Vec<_>>>()?;
        let _follows = Follows::new(all.clone());
        let states: Vec<_> = (all.iter())
            .map(|held| {
                let now = held.now();
                (now.kept.run.clone(), now.problem.clone())
            })
            .collect();
        for (held, run) in all.iter().zip(&runs) {
            let seeks = held.now().has_read([run.out, run.err]);
            // There is room for more now, and maybe a reader.
            held.change();
            if seeks || !held.now().is_over() {
                self.drive(held);
            }
        }
        loop {
            changes.borrow_and_update();
            let is_late = Instant::now() >= until;
            let mut most = MOST_BYTES;
            let mut told = Vec::new();
            for ((held, run), (before, problem)) in all.iter().zip(&runs).zip(&states) {
                let has = [run.out, run.err];
                let (news, is_all) = held.with(|now| (now.news(has, &mut most), now.is_all(has)));
                let is_new = news.out.is_some()
                    || news.err.is_some()
                    || is_all
                    || news.run.state != before.state
                    || news.run.stop != before.stop
                    || news.run.detail != before.detail
                    || news.problem != *problem;
                if is_new || is_late {
                    told.push(news);
                }
            }
            if !told.is_empty() || is_late {
                return Ok(told);
            }
            let _ = tokio::time::timeout_at(until, changes.changed()).await;
        }
    }

    async fn give_input(self: Arc<Self>, request: InputRequest) -> author::Result<InputTaken> {
        if request.bytes.len() > MOST_BYTES {
            return Err(failed("invalid_request", "this is more than 512 KiB"));
        }
        let held = self.held(&request.id)?;
        if !held.now().kept.request.input {
            return Err(failed(
                "invalid_request",
                "the command was begun without input",
            ));
        }
        let mut given = held.given.lock().await;
        let is_closed = |given: &Given| {
            let is_gone = given.to.as_ref().is_none_or(mpsc::Sender::is_closed);
            is_gone || held.now().is_over()
        };
        if is_closed(&given) {
            let at = given.at;
            return Ok(InputTaken { at, closed: true });
        }
        *held.given_at.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
        let new = given.at.checked_sub(request.at);
        let Some(known) = new.and_then(|known| usize::try_from(known).ok()) else {
            let why = format!("the command has {} bytes so far", given.at);
            return Err(failed("invalid_request", why));
        };
        let new = request.bytes.get(known..).unwrap_or_default();
        if !new.is_empty()
            && let Some(to) = given.to.clone()
        {
            match tokio::time::timeout(LONGEST_WAIT, to.reserve()).await {
                Ok(Ok(place)) => {
                    place.send(new.to_vec());
                    given.at += new.len() as u64;
                }
                Ok(Err(_)) => {}
                // It is sent again.
                Err(_) => {
                    let at = given.at;
                    return Ok(InputTaken { at, closed: false });
                }
            }
        }
        let closed = is_closed(&given);
        if request.end {
            given.to = None;
        }
        let at = given.at;
        drop(given);
        Ok(InputTaken { at, closed })
    }

    fn cancel(self: &Arc<Self>, id: &str) -> author::Result<api::Run> {
        let held = self.held(id)?;
        self.stop(&held, RunStop::Cancelled);
        let run = held.now().kept.run.clone();
        if !is_over(run.state) {
            self.drive(&held);
        }
        Ok(run)
    }

    /// Have a command ended, unless it is over or ends already.
    fn stop(&self, held: &Held, why: RunStop) {
        {
            let mut now = held.now();
            if now.is_over() || now.kept.run.stop.is_some() {
                return;
            }
            now.kept.run.stop = Some(why);
        }
        self.save(held);
    }

    fn forget(self: &Arc<Self>, id: &str) -> author::Result<()> {
        let held = self.held(id)?;
        let on = {
            let now = held.now();
            if !now.is_over() {
                return Err(failed(
                    "run_not_over",
                    "the command goes on; cancel it first",
                ));
            }
            now.kept.run.on.clone().filter(|_| now.kept.may_run)
        };
        let place = held.with(|now| now.kept.place.clone());
        self.runs().remove(id);
        remove(&self.directory, id);
        // Whoever sees to it notices that nobody does any more.
        held.change();
        if let Some(on) = on {
            let (engine, id) = (Arc::clone(self), id.to_owned());
            // The machine forgets it by itself after a week.
            tokio::spawn(async move {
                let _ = engine.forget_there(&on, &id, place).await;
            });
        }
        Ok(())
    }

    async fn forget_there(
        &self,
        on: &RunMachine,
        id: &str,
        place: Option<String>,
    ) -> Result<(), String> {
        let providers = self.reaches.providers().await?;
        let provider = providers.wanted(&on.provider).await?;
        let Some(machine) = provider.look_up(&on.id).await? else {
            return Ok(());
        };
        if provider.is_asleep(&machine) || provider.usable(machine.clone()).is_err() {
            return Ok(());
        }
        let there = There {
            provider,
            machine: &machine,
            id,
        };
        there.does("forget_run").await;
        if let Some(place) = place {
            let forgets = format!("forget_state {} {}", quote(&place), quote(id));
            let script = format!("{}\n{forgets}", crate::folder::SCRIPT);
            there.talk(&script, MOST_BYTES as u64).await?;
        }
        Ok(())
    }

    fn list(&self, request: &RunsRequest) -> author::Result<RunList> {
        if request.ids.len() > MOST_NAMED {
            return Err(failed("invalid_request", "these are more than 64 commands"));
        }
        let all: Vec<_> = self.runs().values().cloned().collect();
        let mut runs: Vec<_> = (all.iter())
            .map(|held| held.now().kept.run.clone())
            .filter(|run| {
                (request.ids.is_empty() || request.ids.contains(&run.id))
                    && (request.session.is_none() || request.session == run.session)
                    && (request.group.is_none() || request.group == run.group)
                    && !(request.unfinished && is_over(run.state))
            })
            .collect();
        runs.sort_by_key(|run| std::cmp::Reverse(run.asked_at_ms));
        let more = runs.len() > MOST_LISTED;
        runs.truncate(MOST_LISTED);
        Ok(RunList { runs, more })
    }

    /// Forget what was over long ago.
    fn clean(&self) {
        self.runs().retain(|id, held| {
            let is_old = held.with(|now| is_old(&now.kept.run));
            if is_old {
                remove(&self.directory, id);
            }
            !is_old
        });
    }

    /// Have a task see to a command, unless one does.
    fn drive(self: &Arc<Self>, held: &Arc<Held>) {
        if std::mem::replace(&mut held.now().is_driven, true) {
            return;
        }
        let (engine, held) = (Arc::clone(self), Arc::clone(held));
        tokio::spawn(async move { engine.see_to(&held).await });
    }

    async fn see_to(&self, held: &Held) {
        let mut failures = 0;
        loop {
            if held.now().is_over() && !self.is_read_again(held).await {
                return;
            }
            let tried = tokio::select! {
                biased;
                (stop, why) = held.is_given_up() => {
                    self.finish(held, RunState::NotStarted, stop, None, Some(why));
                    Ok(())
                }
                tried = self.go(held) => tried,
            };
            self.leaves(held);
            let Err(why) = tried else {
                failures = 0;
                continue;
            };
            let why = printable_lines(&why);
            let is_waiting = {
                let mut now = held.now();
                let is_waiting = !now.kept.may_run;
                if is_waiting && now.kept.request.wait_seconds == Some(0) {
                    drop(now);
                    self.finish(held, RunState::NotStarted, None, None, Some(why));
                    continue;
                }
                if is_waiting {
                    now.kept.run.detail = Some(why);
                } else {
                    now.problem = Some(why);
                }
                is_waiting
            };
            self.tell(held);
            failures += 1;
            let pauses = tokio::time::sleep(LONGEST_TRY.min(pause(failures) * 5));
            tokio::select! {
                biased;
                (stop, why) = held.is_given_up(), if is_waiting => {
                    self.finish(held, RunState::NotStarted, stop, None, Some(why));
                }
                () = pauses => {}
            }
        }
    }

    /// Keep what a command that is over printed until nobody has read it for a while. Returns true when
    /// somebody wants what only the machine has.
    async fn is_read_again(&self, held: &Held) -> bool {
        held.until(|now| {
            if now.seeks.iter().any(Option::is_some) && now.kept.may_run {
                return Ok(true);
            }
            let rests = now.followed + RESTS;
            if now.followers == 0 && rests <= Instant::now() {
                now.printed = <[Printed; 2]>::default();
                now.is_driven = false;
                return Ok(false);
            }
            Err((now.followers == 0).then_some(rests))
        })
        .await
    }

    /// A command is over. That is told once.
    fn finish(
        &self,
        held: &Held,
        state: RunState,
        stop: Option<RunStop>,
        end: Option<End>,
        why: Option<String>,
    ) {
        let is_new = held.with(|now| {
            let is_new = !now.is_over();
            if let Some(end) = end {
                [now.kept.run.out_bytes, now.kept.run.err_bytes] = end.sizes;
            }
            if is_new {
                let run = &mut now.kept.run;
                run.state = state;
                run.exit_code = end.map(|end| end.status);
                run.ended_at_ms = Some(now_ms());
                run.detail = why;
                run.stop = stop.or(run.stop);
                if end.is_some() {
                    run.seen_at_ms = run.ended_at_ms;
                }
                now.kept.lacks_input = false;
            }
            now.problem = None;
            now.environment.clear();
            now.input = None;
            let is_read = now.is_followed();
            let sizes = now.sizes();
            for (printed, size) in now.printed.iter_mut().zip(sizes) {
                // Without a reader, the machine still has it.
                if is_read && !printed.bytes.is_empty() || printed.expects.is_some() || size == 0 {
                    printed.finish(size);
                }
            }
            is_new
        });
        if is_new {
            self.save(held);
        } else {
            self.tell(held);
        }
    }

    /// Reach the machine of a command, begin it if it did not, and see to it until it is over. Fails when
    /// that is to be tried again.
    async fn go(&self, held: &Held) -> Result<(), String> {
        let providers = self.reaches.providers().await?;
        let (on, request, may_run) = held.with(|now| {
            let kept = &now.kept;
            (kept.run.on.clone(), kept.request.clone(), kept.may_run)
        });
        let on = if let Some(on) = on {
            on
        } else {
            let on = self
                .machine(&request)
                .await
                .map_err(|error| error.to_string())?;
            let on =
                on.ok_or_else(|| format!("nobody can tell where {} is now", request.machine))?;
            held.now().kept.run.on = Some(on.clone());
            on
        };
        if let Some(folder) = &request.folder
            && !held.with(|now| now.is_over())
        {
            self.turn(held, &on, folder).await;
        }
        let provider = providers.wanted(&on.provider).await?;
        if let Some(problem) = provider.problem() {
            return Err(problem);
        }
        let Some(mut machine) = provider.look_up(&on.id).await? else {
            let why = format!("{} is gone", on.name);
            let state = if may_run {
                RunState::Lost
            } else {
                RunState::NotStarted
            };
            self.finish(held, state, None, None, Some(why));
            held.now().seeks = [None; 2];
            return Ok(());
        };
        let (mut used, mut directory) = (None, None);
        if !may_run {
            rest::start_if_stopping(provider, &machine).await?;
            let (use_of, now) = rest::keep_running(provider, &machine, For::Moment).await?;
            (used, machine) = (Some(use_of), now);
            let there = There {
                provider,
                machine: &machine,
                id: &request.id,
            };
            there.reach().await?;
            if let Some(folder) = &request.folder {
                match self.send(held, &there, &on, folder).await {
                    Ok(at) => directory = Some(at),
                    Err(Lacks::Now(why)) => {
                        held.with(|now| now.kept.run.state = RunState::Waiting);
                        return Err(why);
                    }
                    Err(Lacks::ForGood(why)) => {
                        self.finish(held, RunState::NotStarted, None, None, Some(why));
                        return Ok(());
                    }
                }
            }
        }
        let there = There {
            provider,
            machine: &machine,
            id: &request.id,
        };
        let begins = if may_run {
            None
        } else {
            match self.begins(held, &on, &machine, directory) {
                Some(begins) => Some(begins),
                None => return Ok(()),
            }
        };
        self.attend(held, &there, begins.as_ref(), used).await;
        Ok(())
    }

    /// What a command begins with, from now on. None when that cannot be written down, so that it is over.
    fn begins(
        &self,
        held: &Held,
        on: &RunMachine,
        machine: &Machine,
        directory: Option<String>,
    ) -> Option<Begins> {
        let (kept, environment, input) = held.with(|now| {
            now.kept.may_run = true;
            now.kept.run.on = Some(RunMachine {
                name: machine.name.clone(),
                ..on.clone()
            });
            let environment = std::mem::take(&mut now.environment);
            (now.kept.clone(), environment, now.input.is_some())
        });
        *held.given_at.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
        // Before the machine hears of it, so that nobody begins it again elsewhere.
        if let Err(error) = write(&self.directory, &kept) {
            self.finish(held, RunState::NotStarted, None, None, Some(error));
            return None;
        }
        let environment = environment
            .iter()
            .fold(String::new(), |all, (name, value)| {
                all + "export " + name + "=" + &quote(value) + "\n"
            });
        Some(Begins {
            command: kept.request.command,
            environment,
            input,
            limit: kept.request.limit_seconds,
            directory,
        })
    }

    /// See to a command that may have begun, until it is over.
    async fn attend(
        &self,
        held: &Held,
        there: &There<'_>,
        begins: Option<&Begins>,
        used: Option<Used>,
    ) {
        let hears = Listens {
            engine: self,
            held,
            used: Mutex::new(used),
        };
        let is_ending = AtomicBool::new(false);
        let ends = async {
            held.until(|now| {
                let is_ending = now.kept.run.stop.is_some() && !now.is_over();
                if is_ending { Ok(()) } else { Err(None) }
            })
            .await;
            is_ending.store(true, Ordering::Relaxed);
            // It is told when it did. Until then, it may not even have begun.
            loop {
                there.ends().await;
                tokio::time::sleep(ENDS_AGAIN).await;
            }
        };
        let gives = self.give(held, there);
        let sees = async {
            let mut begins = begins;
            loop {
                let ended = self
                    .follow_there(held, there, begins, (&hears, &is_ending))
                    .await;
                match ended {
                    Some(Ok(end)) => {
                        let stop = end.is_limit.then_some(RunStop::Limit);
                        let why = self.look_for_changes(held, there).await;
                        self.finish(held, RunState::Ended, stop, Some(end), why);
                        return;
                    }
                    Some(Err(Failed::Refused(why))) => {
                        self.finish(held, RunState::NotStarted, None, None, Some(why));
                        return;
                    }
                    Some(Err(Failed::Lost(why))) => {
                        self.finish(held, RunState::Lost, None, None, Some(why));
                        return;
                    }
                    // Whoever has it now asks for it in another way.
                    None => {
                        let began = held.now().kept.run.state == RunState::Running;
                        begins = begins.filter(|_| !began);
                    }
                }
            }
        };
        tokio::select! {
            () = sees => {}
            () = ends => {}
            () = gives => {}
        }
        // Nothing of the output is under way any more.
        held.with(|now| {
            for printed in &mut now.printed {
                printed.expects = None;
            }
        });
    }

    /// Find out what a command changed that just ended. Returns why nobody can tell.
    async fn look_for_changes(&self, held: &Held, there: &There<'_>) -> Option<String> {
        let request = held.with(|now| (!now.is_over()).then(|| now.kept.request.clone()))?;
        match self.note(held, there, &request).await {
            Ok(changes) => {
                held.with(|now| {
                    now.kept.run.changed_files = changes.as_ref().map(Changes::count);
                    now.kept.changes = changes;
                });
                None
            }
            Err(why) => Some(format!(
                "nobody can tell what it changed: {}",
                printable_lines(&why)
            )),
        }
    }

    /// Give the input to the command. Never returns.
    async fn give(&self, held: &Held, there: &There<'_>) {
        let input = held.now().input.take();
        if let Some(input) = input {
            // Whoever gives it says at least that there is none for now.
            let is_quiet = async {
                loop {
                    let last = *held.given_at.lock().unwrap_or_else(PoisonError::into_inner);
                    if last.elapsed() >= QUIET {
                        if held.given.lock().await.to.is_none() {
                            // All of it was given.
                            return std::future::pending::<()>().await;
                        }
                        return;
                    }
                    tokio::time::sleep_until(last + QUIET).await;
                }
            };
            let given = tokio::select! {
                given = Input(input, None).give(there) => given,
                () = is_quiet => Err("nobody gave more of its input".to_owned()),
            };
            match given {
                Ok(()) => {
                    held.now().kept.lacks_input = false;
                    let kept = held.now().kept.clone();
                    let _ = write(&self.directory, &kept);
                }
                Err(why) => {
                    held.now().kept.run.detail = Some(why);
                    self.stop(held, RunStop::InputLost);
                }
            }
        }
        std::future::pending::<()>().await;
    }

    /// Follow a command the way that is wanted now. None when that is another one by now.
    async fn follow_there(
        &self,
        held: &Held,
        there: &There<'_>,
        begins: Option<&Begins>,
        (hears, is_ending): (&Listens<'_>, &AtomicBool),
    ) -> Option<Result<End, Failed>> {
        let sleeps = there.provider.lets_sleep();
        // It has to begin first.
        let way = held.with(|now| now.way(sleeps && begins.is_none()));
        let other = held.is_other(way, sleeps && begins.is_none());
        let run = Run {
            there: There { ..*there },
            begins,
            output: None,
            hears,
            asks: false,
            is_ending,
        };
        match way {
            Way::Output => {
                let at = {
                    let mut now = held.now();
                    let seeks = std::mem::take(&mut now.seeks);
                    for (printed, seeks) in now.printed.iter_mut().zip(seeks) {
                        printed.begin_at(seeks.unwrap_or_else(|| printed.end()));
                    }
                    [now.printed[0].begin, now.printed[1].begin]
                };
                let (output, parts) = mpsc::channel(4);
                let follows = async move {
                    let output = output;
                    let run = Run {
                        output: Some(&output),
                        ..run
                    };
                    run.follow(at).await
                };
                tokio::select! {
                    (ended, ()) = join(follows, held.collect(self, parts)) => Some(ended),
                    () = other => None,
                }
            }
            Way::End => {
                held.now().printed = <[Printed; 2]>::default();
                tokio::select! {
                    ended = run.follow([0; 2]) => Some(ended),
                    () = other => None,
                }
            }
            Way::Look => {
                held.now().printed = <[Printed; 2]>::default();
                there.provider.leave(&there.machine.id);
                let looks = async {
                    loop {
                        held.now().kept.run.detail =
                            Some("its machine sleeps when nobody uses it, so it is looked at every five \
                                  minutes".to_owned());
                        self.tell(held);
                        tokio::time::sleep(Duration::from_secs(LOOK)).await;
                        match there.provider.look_up(&there.machine.id).await {
                            Ok(Some(now)) if !there.provider.is_asleep(&now) => {}
                            Ok(None) => {
                                let why = format!("{} is gone", there.machine.name);
                                return Err(Failed::Lost(why));
                            }
                            _ => continue,
                        }
                        let ended = tokio::time::timeout(LOOK_LIMIT, run.follow([0; 2]));
                        let ended = ended.await;
                        there.provider.leave(&there.machine.id);
                        if let Ok(ended) = ended {
                            return ended;
                        }
                    }
                };
                tokio::select! {
                    ended = looks => Some(ended),
                    () = other => None,
                }
            }
        }
    }
}

fn now_ms() -> u64 {
    bcode_session_models::current_unix_timestamp_ms()
}

/// How long a caller waits, which is no time that a caller may choose freely.
fn waits(ms: u32) -> Duration {
    Duration::from_millis(ms.into()).min(LONGEST_WAIT)
}

fn is_variable(name: &str) -> bool {
    !name.starts_with(|first: char| first.is_ascii_digit())
        && !name.is_empty()
        && (name.chars()).all(|one| one.is_ascii_alphanumeric() || one == '_')
}

fn is_old(run: &api::Run) -> bool {
    let ended = run.ended_at_ms.unwrap_or(run.asked_at_ms) / 1000;
    is_over(run.state) && ended + REMEMBERED < now()
}

/// The records of commands. One that cannot be read is left alone.
fn load(directory: &Path) -> Vec<Kept> {
    let files = std::fs::read_dir(directory).into_iter().flatten().flatten();
    let files = files.map(|file| file.path());
    let kept = files
        .filter(|file| {
            file.extension()
                .is_some_and(|extension| extension == "json")
        })
        .filter_map(|file| serde_json::from_slice::<Kept>(&std::fs::read(file).ok()?).ok());
    kept.filter(|kept| {
        let is_old = is_old(&kept.run);
        if is_old {
            remove(directory, &kept.run.id);
        }
        !is_old
    })
    .collect()
}

fn has_unfinished(directory: &Path) -> bool {
    load(directory).iter().any(|kept| !is_over(kept.run.state))
}

fn write(directory: &Path, kept: &Kept) -> Result<(), String> {
    let file = directory.join(format!("{}.json", kept.run.id));
    let text = serde_json::to_string(kept).map_err(|error| error.to_string())?;
    crate::claude::write_private(&file, &text)
        .map_err(|error| format!("could not write {}: {error}", file.display()))
}

fn remove(directory: &Path, id: &str) {
    let _ = std::fs::remove_file(directory.join(format!("{id}.json")));
}

#[cfg(all(test, unix))]
#[path = "service_tests.rs"]
pub(super) mod tests;

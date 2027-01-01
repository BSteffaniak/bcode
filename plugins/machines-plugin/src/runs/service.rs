//! `machine-runs/v1`: the commands on machines that this computer began, for whoever asks Bcode's server.
//!
//! One task sees to each command until that is over. While somebody follows it, the task has its output;
//! otherwise it only waits for the end, which the machine tells. What is known of a command is in a record, so
//! that the next server goes on with it, see [`owned`](super::owned). No call does anything with a command
//! before this server has it.
use super::{
    Begins, End, Failed, Hears, Input, Part, REACHED, Run, Stream, There,
    folders::{Changes, Lacks, is_within},
    owned::{Fed, Kept, Owned, Records, Seen, is_over, now_ms},
    pause,
};
use crate::{
    cli::printable_lines,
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
use std::{
    collections::{BTreeMap, VecDeque},
    path::PathBuf,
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

/// The error for a command that another server of this computer has.
pub(super) const RUN_ELSEWHERE: &str = "run_elsewhere";
/// Stable diagnostic code for a retryable pre-dispatch check. The published v1
/// run record carries the reason in detail. It cannot acquire another field.
pub(super) const READINESS_PENDING: &str = "[readiness_pending] ";
/// A failed setup or disk check cannot be remedied by interactive sign-in.
pub(super) const READINESS_BLOCKED: &str = "[readiness_blocked] ";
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
/// So long after the start of the server, it looks for commands of an earlier one. Other plugins are not there
/// before either.
const SETTLED: Duration = Duration::from_secs(3);
/// How long it may take until this process is known as a server, if it is one.
const REGISTERED: Duration = Duration::from_mins(1);
/// How often a server looks for commands of another one that ended. Nothing tells it of that.
const LOOKS: Duration = Duration::from_mins(1);
/// How long a command has no server until any other than the one that somebody asks takes it. The next one of
/// the same version, which whoever follows the command asks, is to have it when there are several.
const ORPHANED: Duration = Duration::from_secs(20);
/// How often the end of a command is written again that could not be.
const WRITES: Duration = if cfg!(test) {
    Duration::from_millis(100)
} else {
    Duration::from_secs(10)
};
/// How long a machine may take to tell what a command changed that somebody cancelled.
const LAST_LOOK: Duration = Duration::from_secs(30);
/// How long a command that ended waits for word that all of its input arrived.
const FED: Duration = Duration::from_secs(1);
/// How many folders are sent or brought at once.
const TRANSFERS: usize = 4;

/// The commands of this computer, for the plugin.
#[derive(Clone, Default)]
pub struct Runs {
    feed: NotificationFeed,
    engine: Arc<OnceLock<(Arc<Engine>, tokio::runtime::Handle)>>,
}

impl Runs {
    /// Tells of every command that began or ended.
    pub const fn feed(&self) -> &NotificationFeed {
        &self.feed
    }

    /// Go on with what earlier servers began, also with what one leaves later. Every process that loads the
    /// plugin calls this, and only Bcode's server does something.
    pub fn wake(&self) {
        if cfg!(test) {
            return;
        }
        let runs = self.clone();
        let looks = move || {
            std::thread::sleep(SETTLED);
            let since = std::time::Instant::now();
            while !is_server() {
                if since.elapsed() > REGISTERED {
                    return;
                }
                std::thread::sleep(SETTLED);
            }
            if let Ok((engine, tasks)) = runs.engine() {
                let engine = Arc::clone(engine);
                tasks.spawn(async move {
                    let mut before = Before::default();
                    loop {
                        engine.look(&mut before, ORPHANED);
                        let is_quiet = before.orphans.is_empty();
                        tokio::time::sleep(if is_quiet { LOOKS } else { ORPHANED }).await;
                    }
                });
            }
        };
        let thread = std::thread::Builder::new().name("bcode-machine-runs".to_owned());
        if let Err(error) = thread.spawn(looks) {
            eprintln!("commands on machines do not go on by themselves: {error}");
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

/// Another server of this computer has a command.
fn elsewhere(id: &str) -> author::Error {
    let why = format!("another running version of Bcode's server sees to the command {id}");
    failed(RUN_ELSEWHERE, why)
}

/// Whether this process is Bcode's server.
fn is_server() -> bool {
    let pid = std::process::id();
    bcode_daemon_lifecycle::read_records(&bcode_config::default_state_dir())
        .iter()
        .any(|(_, record)| record.pid == Some(pid))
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
    pub(super) records: Records,
    feed: NotificationFeed,
    /// Those that this server has, and those that are over and that somebody asked for.
    runs: Mutex<BTreeMap<String, Arc<Held>>>,
    /// Changes with every command.
    news: watch::Sender<u64>,
    /// Changes whenever a working copy may be free.
    pub(super) frees: watch::Sender<u64>,
    pub(super) transfers: tokio::sync::Semaphore,
}

/// How the commands were when a server looked for them the last time.
#[derive(Default)]
struct Before {
    /// None the first time.
    states: Option<BTreeMap<String, RunState>>,
    /// Those that had no server, and since when.
    orphans: BTreeMap<String, Instant>,
}

/// When a command may begin as far as whoever wants it is concerned.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Start {
    AnyTime,
    OnceFollowed,
}

/// Whether a machine is asked what a command changed that ended there.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Looks {
    No,
    Asks,
    /// Nobody wants to know any more.
    Enough,
}

/// What this process has of a command.
pub(super) struct Now {
    pub(super) kept: Kept,
    environment: BTreeMap<String, String>,
    problem: Option<String>,
    /// It did not begin, and its machine could not be reached the last time.
    pub(super) is_unreachable: bool,
    looks: Looks,
    printed: [Printed; 2],
    /// The machine is gone, with all that is not here.
    is_rest_gone: bool,
    /// Somebody wants the output from here on, which is not among what is here.
    seeks: [Option<u64>; 2],
    followers: usize,
    followed: Instant,
    /// Those who only wait for the end.
    waiters: usize,
    waited: Option<Instant>,
    begins: Start,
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
    /// The right to change its record, until it is over. Locked before `now`, and for as long as it is written,
    /// so that an older state never replaces a newer one.
    record: Mutex<Option<Owned>>,
    /// Its working copy, from before its folder is sent until its changes are known.
    pub(super) copy: Mutex<Option<Locked>>,
    /// Whatever sees to it, for a test to end.
    #[cfg(test)]
    task: Mutex<Option<tokio::task::AbortHandle>>,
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

    /// Nothing more comes, of so much in all. What is here stays for whoever has not read it. When that is not
    /// all, the machine is asked for the rest once it was read.
    fn finish(&mut self, all: u64) {
        if self.bytes.is_empty() {
            self.begin_at(all);
            self.floor = all;
        }
        self.expects = None;
    }
}

impl Now {
    const fn is_over(&self) -> bool {
        is_over(self.kept.run.state)
    }

    fn is_followed(&self) -> bool {
        self.followers > 0 || self.followed.elapsed() < FOLLOWED
    }

    /// Until when somebody counts as waiting for the end who does not ask right now.
    fn waited_until(&self) -> Option<Instant> {
        let until = self.waited? + FOLLOWED;
        (until > Instant::now()).then_some(until)
    }

    fn is_waited_for(&self) -> bool {
        self.waiters > 0 || self.waited_until().is_some()
    }

    const fn sizes(&self) -> [u64; 2] {
        [self.kept.run.out_bytes, self.kept.run.err_bytes]
    }

    /// Whether somebody who has so much has all of it.
    fn is_all(&self, has: [u64; 2]) -> bool {
        let sizes = self.sizes();
        let is_last = |of: usize| {
            has[of].max(self.printed[of].floor) >= sizes[of]
                || self.is_rest_gone && self.printed[of].part(has[of], 1).is_none()
        };
        self.is_over() && (0..2).all(is_last)
    }

    #[cfg(test)]
    pub(super) const fn is_looked_at(&self) -> bool {
        matches!(self.looks, Looks::Asks)
    }

    /// How it is to be seen to, on a machine that sleeps by itself or not.
    fn way(&self, sleeps: bool) -> Way {
        if self.is_followed() || self.is_over() {
            Way::Output
        } else if sleeps
            && !self.kept.request.unattended
            && self.kept.run.stop.is_none()
            && !self.is_waited_for()
        {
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
            // What is under way from there would never arrive if each question began it anew.
            let is_under_way = printed.expects == Some(from);
            let is_left =
                is_over && !is_under_way && from < sizes[of] && printed.part(from, 1).is_none();
            if !self.is_rest_gone && (printed.lacks(has) || is_left) {
                self.seeks[of] = Some(from);
                seeks = true;
            }
        }
        seeks
    }

    /// The same for somebody who wants no output.
    fn state(&self) -> RunNews {
        RunNews {
            run: self.kept.run.clone(),
            out: None,
            err: None,
            complete: self.is_over(),
            problem: self.problem.clone(),
        }
    }

    /// What somebody who has so much does not have, with at most so many bytes of it.
    fn news(&self, mut has: [u64; 2], most: usize) -> RunNews {
        let errors = self.printed[1].part(has[1], most / 2);
        let errors = errors.map_or(0, |part| part.bytes.len());
        let mut left = most;
        let mut parts = [None, None];
        for (of, most) in [(0, most - errors), (1, most)] {
            let part = self.printed[of].part(has[of], most.min(left));
            if let Some(part) = part.filter(|part| !part.bytes.is_empty()) {
                left -= part.bytes.len();
                has[of] = part.at + part.bytes.len() as u64;
                parts[of] = Some(part);
            }
        }
        let [out, err] = parts;
        RunNews {
            out,
            err,
            complete: self.is_all(has),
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
    fn new(kept: Kept, environment: BTreeMap<String, String>, record: Option<Owned>) -> Self {
        let (to, input) = mpsc::channel(2);
        let last = Instant::now();
        let has_input = kept.takes_input();
        Self {
            now: Mutex::new(Now {
                kept,
                environment,
                problem: None,
                is_unreachable: false,
                looks: Looks::No,
                printed: <[Printed; 2]>::default(),
                is_rest_gone: false,
                seeks: [None; 2],
                followers: 0,
                followed: last,
                waiters: 0,
                waited: None,
                begins: Start::AnyTime,
                is_driven: false,
                input: has_input.then_some(input),
            }),
            given: tokio::sync::Mutex::new(Given {
                to: has_input.then_some(to),
                at: 0,
            }),
            given_at: Mutex::new(last),
            changes: watch::Sender::new(0),
            record: Mutex::new(record),
            copy: Mutex::default(),
            #[cfg(test)]
            task: Mutex::default(),
        }
    }

    fn record(&self) -> MutexGuard<'_, Option<Owned>> {
        self.record.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether this server sees to it.
    fn is_owned(&self) -> bool {
        self.record().is_some()
    }

    /// Write how it is now. The record of one that is over is anybody's, once that is written: whoever read an
    /// earlier one could begin the command.
    fn write(&self) -> Result<(), String> {
        let mut record = self.record();
        let kept = self.now().kept.clone();
        let written = match &*record {
            Some(owned) => owned.write(&kept),
            // It was forgotten.
            None if kept.is_over() => Ok(()),
            None => Err("nobody may change the command's record".to_owned()),
        };
        if kept.is_over() && written.is_ok() {
            *record = None;
        }
        drop(record);
        written
    }

    fn now(&self) -> MutexGuard<'_, Now> {
        self.now.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Do something with it, for as short as that takes.
    pub(super) fn with<T>(&self, does: impl FnOnce(&mut Now) -> T) -> T {
        does(&mut self.now())
    }

    fn id(&self) -> String {
        self.now().kept.run.id.clone()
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
            let is_alone = !now.kept.request.unattended && now.followers == 0 && now.waiters == 0;
            let mut next = is_alone.then(|| {
                let last = now.waited.map_or(now.followed, |at| at.max(now.followed));
                last + ATTENDED
            });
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

    /// Returns when a command may begin as far as somebody has to follow it.
    async fn somebody(&self) {
        self.until(|now| {
            if now.followers > 0 || now.waiters > 0 {
                now.begins = Start::AnyTime;
            }
            if now.begins == Start::OnceFollowed && !now.is_over() {
                Err(None)
            } else {
                Ok(())
            }
        })
        .await;
    }

    /// Returns when the output of a command is wanted, or not any more, unlike before.
    async fn is_other(&self, way: Way, sleeps: bool) {
        self.until(|now| {
            if way != now.way(sleeps) || now.seeks.iter().any(Option::is_some) {
                return Ok(());
            }
            Err(match way {
                Way::Output if now.followers == 0 => Some(now.followed + FOLLOWED),
                Way::End if now.waiters == 0 => now.waited_until(),
                _ => None,
            })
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

/// Counts whoever follows commands, or only waits for them, for as long as this lives.
struct Follows(Vec<Arc<Held>>, bool);

impl Follows {
    fn new(runs: Vec<Arc<Held>>, only_waits: bool) -> Self {
        for run in &runs {
            let mut now = run.now();
            if only_waits {
                now.waiters += 1;
            } else {
                now.followers += 1;
            }
        }
        Self(runs, only_waits)
    }
}

impl Drop for Follows {
    fn drop(&mut self) {
        for run in &self.0 {
            let mut now = run.now();
            if self.1 {
                now.waiters -= 1;
                now.waited = Some(Instant::now());
            } else {
                now.followers -= 1;
                now.followed = Instant::now();
            }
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
            // Why it is ended stays.
            if !is_over(run.state) && run.stop.is_none() {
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
        Arc::new(Self {
            reaches,
            records: Records::new(directory),
            feed,
            runs: Mutex::default(),
            news: watch::Sender::new(0),
            frees: watch::Sender::new(0),
            transfers: tokio::sync::Semaphore::new(TRANSFERS),
        })
    }

    fn runs(&self) -> MutexGuard<'_, BTreeMap<String, Arc<Held>>> {
        self.runs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The command with this identifier, if there is one. Unless it is over, this server sees to it from now
    /// on. Fails when another one does, or nobody can tell what became of it.
    fn known(self: &Arc<Self>, id: &str) -> author::Result<Option<Arc<Held>>> {
        // It names a file.
        if uuid::Uuid::try_parse(id).is_err() {
            return Ok(None);
        }
        let unreadable = |why| failed("run_unreadable", why);
        let mut runs = self.runs();
        if let Some(held) = runs.get(id)
            && (held.is_owned() || self.records.has(id))
        {
            return Ok(Some(Arc::clone(held)));
        }
        runs.remove(id);
        let Some(mut kept) = self.records.read(id).map_err(unreadable)? else {
            return Ok(None);
        };
        let mut owned = None;
        if !kept.is_over() {
            let own = self.records.own(id);
            let own = own.map_err(|why| failed("runs_failed", why))?;
            owned = Some(own.ok_or_else(|| elsewhere(id))?);
            // Whoever had it may have written more.
            match self.records.read(id).map_err(unreadable)? {
                Some(now) => kept = now,
                None => return Ok(None),
            }
        }
        let is_changed = kept.recover();
        let begins = if kept.needs_somebody() {
            Start::OnceFollowed
        } else {
            Start::AnyTime
        };
        let held = Arc::new(Held::new(kept, BTreeMap::new(), owned));
        held.now().begins = begins;
        runs.insert(id.to_owned(), Arc::clone(&held));
        drop(runs);
        if is_changed {
            self.save(&held);
        }
        if held.is_owned() {
            // It may have been over when this server got it.
            let is_over = held.now().is_over();
            if !is_over || held.write().is_err() {
                self.drive(&held);
            }
        }
        Ok(Some(held))
    }

    pub(super) fn held(self: &Arc<Self>, id: &str) -> author::Result<Arc<Held>> {
        self.known(id)?.ok_or_else(|| unknown(id))
    }

    /// Go on with the commands that no server had for so long, and tell of the others.
    fn look(self: &Arc<Self>, before: &mut Before, orphaned: Duration) {
        let mut orphans = std::mem::take(&mut before.orphans);
        let mut states = BTreeMap::new();
        let mut changed = Vec::new();
        for (id, seen) in self.records.all() {
            let Seen::Known { run, .. } = &*seen else {
                continue;
            };
            states.insert(id.clone(), run.state);
            let is_here = self.runs().contains_key(&id);
            if is_here {
                continue;
            }
            if !is_over(run.state) && self.records.is_free(&id) {
                let since = orphans.remove(&id).unwrap_or_else(Instant::now);
                // One that this server has now is told of when it changes, like all of its own.
                if since.elapsed() >= orphaned && matches!(self.known(&id), Ok(Some(_))) {
                    continue;
                }
                before.orphans.insert(id.clone(), since);
            }
            let is_same = |before: &BTreeMap<_, _>| before.get(&id) == Some(&run.state);
            if (before.states.as_ref()).is_some_and(|before| !is_same(before)) {
                changed.push(id);
            }
        }
        before.states = Some(states);
        if !changed.is_empty() {
            self.feed.notify(changed);
        }
    }

    /// Wake whoever waits for news of a command.
    pub(super) fn tell(&self, held: &Held) {
        held.change();
        self.news.send_modify(|count| *count += 1);
    }

    /// Write a new state of a command, and tell everybody of it.
    pub(super) fn save(&self, held: &Held) {
        if let Err(error) = held.write() {
            eprintln!("a command on a machine could not be recorded: {error}");
        }
        self.feed.notify([held.id()]);
        self.tell(held);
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
        let held = if let Some(known) = self.known(&request.id)? {
            known
        } else {
            let on = self.machine(&request).await?;
            let kept = Kept::new(request.clone(), on, !environment.is_empty());
            self.begin(kept, environment)?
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
        let news = self.news(vec![position], waits, false).await?;
        let mut news = news.into_iter();
        news.next()
            .ok_or_else(|| failed("runs_failed", "the command is gone"))
    }

    /// Have a new command, unless there is one with its identifier by now.
    fn begin(
        self: &Arc<Self>,
        kept: Kept,
        environment: BTreeMap<String, String>,
    ) -> author::Result<Arc<Held>> {
        let broken = |why| failed("runs_failed", why);
        let id = kept.run.id.clone();
        let mut runs = self.runs();
        let owned = self.records.own(&id).map_err(broken)?;
        // Whoever has it wrote it down, or is about to.
        let Some(owned) = owned.filter(|_| !self.records.has(&id)) else {
            drop(runs);
            return self.known(&id)?.ok_or_else(|| elsewhere(&id));
        };
        // Without that, nobody would know of it after a restart.
        owned.write(&kept).map_err(broken)?;
        let held = Arc::new(Held::new(kept, environment, Some(owned)));
        runs.insert(id, Arc::clone(&held));
        drop(runs);
        self.drive(&held);
        self.records.clean();
        self.runs()
            .retain(|id, held| held.is_owned() || self.records.has(id));
        Ok(held)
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
        let runs = self.news(request.runs, waits, request.state_only).await?;
        Ok(Followed { runs })
    }

    /// The commands with news, or all when the time is over.
    async fn news(
        self: &Arc<Self>,
        runs: Vec<RunPosition>,
        waits: Duration,
        state_only: bool,
    ) -> author::Result<Vec<RunNews>> {
        let until = Instant::now() + waits;
        let mut changes = self.news.subscribe();
        let all = runs.iter().map(|run| self.held(&run.id));
        let all = all.collect::<author::Result<Vec<_>>>()?;
        let _follows = Follows::new(all.clone(), state_only);
        let states: Vec<_> = (all.iter())
            .map(|held| {
                let now = held.now();
                (now.kept.run.clone(), now.problem.clone())
            })
            .collect();
        for (held, run) in all.iter().zip(&runs) {
            let seeks = !state_only && held.now().has_read([run.out, run.err]);
            // There is room for more now, and maybe a reader.
            held.change();
            if seeks {
                self.drive(held);
            }
        }
        loop {
            changes.borrow_and_update();
            let is_late = Instant::now() >= until;
            let mut most = MOST_BYTES;
            let mut told = Vec::new();
            let all = all.iter().zip(&runs).zip(&states).enumerate();
            for (at, ((held, run), (before, problem))) in all {
                // What one does not need is for those after it.
                let share = most / (runs.len() - at);
                let news = if state_only {
                    held.now().state()
                } else {
                    held.now().news([run.out, run.err], share)
                };
                let parts = [&news.out, &news.err].into_iter().flatten();
                most -= parts.map(|part| part.bytes.len()).sum::<usize>();
                let is_new = news.out.is_some()
                    || news.err.is_some()
                    || news.complete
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
        if (!new.is_empty() || request.end) && held.now().kept.fed == Fed::Nothing {
            // The next server has to know that the rest is missing.
            held.with(|now| now.kept.fed = Fed::Some);
            if let Err(why) = held.write() {
                // It is not taken, and may be sent again.
                held.with(|now| now.kept.fed = Fed::Nothing);
                return Err(failed("runs_failed", why));
            }
        }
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

    pub(super) fn cancel(self: &Arc<Self>, id: &str) -> author::Result<api::Run> {
        let held = self.held(id)?;
        // One that ended by itself was not cancelled.
        let has_ended = held.with(|now| {
            let has_ended = now.looks != Looks::No;
            if has_ended {
                now.looks = Looks::Enough;
            }
            has_ended
        });
        if has_ended {
            held.change();
        } else {
            self.stop(&held, RunStop::Cancelled);
        }
        let run = held.now().kept.run.clone();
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
        {
            let mut runs = self.runs();
            // It may have ended just now.
            let owned = held.record().take();
            let owned = match owned {
                Some(owned) => Some(owned),
                None => self
                    .records
                    .own(id)
                    .map_err(|why| failed("runs_failed", why))?,
            };
            let owned = owned.ok_or_else(|| elsewhere(id))?;
            owned.remove().map_err(|why| failed("runs_failed", why))?;
            runs.remove(id);
        }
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
            let script = crate::folder::script(&forgets);
            there.talk(&script, MOST_BYTES as u64).await?;
        }
        Ok(())
    }

    fn list(&self, request: &RunsRequest) -> author::Result<RunList> {
        if request.ids.len() > MOST_NAMED {
            return Err(failed("invalid_request", "these are more than 64 commands"));
        }
        let after = match request.after.as_deref().map(position) {
            Some(None) => return Err(failed("invalid_request", "nobody told this position")),
            after => after.flatten(),
        };
        let is_named = |id: &String| request.ids.is_empty() || request.ids.contains(id);
        let (mut runs, mut unreadable) = (Vec::new(), Vec::new());
        for (id, seen) in self.records.all() {
            if !is_named(&id) {
                continue;
            }
            let held = self.runs().get(&id).cloned();
            match (held, &*seen) {
                (Some(held), _) => runs.push(held.now().kept.run.clone()),
                (None, Seen::Known { run, .. }) => runs.push((**run).clone()),
                (None, Seen::Unreadable) if after.is_none() => unreadable.push(id),
                (None, Seen::Unreadable) => {}
            }
        }
        let place = |run: &api::Run| (std::cmp::Reverse(run.asked_at_ms), run.id.clone());
        runs.retain(|run| {
            (request.session.is_none() || request.session == run.session)
                && (request.group.is_none() || request.group == run.group)
                && !(request.unfinished && is_over(run.state))
                && after.as_ref().is_none_or(|after| place(run) > *after)
        });
        runs.sort_by_key(place);
        let has_more = runs.len() > MOST_LISTED;
        runs.truncate(MOST_LISTED);
        unreadable.truncate(MOST_LISTED);
        let last = runs.last().filter(|_| has_more);
        Ok(RunList {
            next: last.map(|run| format!("{}-{}", run.asked_at_ms, run.id)),
            runs,
            unreadable,
        })
    }

    /// Have a task see to a command, unless one does.
    fn drive(self: &Arc<Self>, held: &Arc<Held>) {
        if std::mem::replace(&mut held.now().is_driven, true) {
            return;
        }
        let (engine, seen) = (Arc::clone(self), Arc::clone(held));
        let task = tokio::spawn(async move { engine.see_to(&seen).await });
        #[cfg(test)]
        held.task
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(task.abort_handle());
        #[cfg(not(test))]
        drop(task);
    }

    async fn see_to(&self, held: &Held) {
        let mut failures = 0;
        loop {
            if held.now().is_over() {
                let is_read_again = tokio::select! {
                    is_read_again = self.is_read_again(held) => is_read_again,
                    () = self.writes_again(held) => continue,
                };
                if !is_read_again {
                    return;
                }
            }
            let goes = async {
                held.somebody().await;
                self.go(held).await
            };
            let tried = tokio::select! {
                biased;
                (stop, why) = held.is_given_up() => {
                    self.finish(held, RunState::NotStarted, stop, None, Some(why));
                    Ok(())
                }
                tried = goes => tried,
            };
            self.leaves(held);
            let Err(why) = tried else {
                failures = 0;
                continue;
            };
            let why = printable_lines(&why);
            let mut is_told = false;
            let is_waiting = {
                let mut now = held.now();
                let is_waiting = !now.kept.may_run;
                if is_waiting && now.kept.request.wait_seconds == Some(0) {
                    drop(now);
                    self.finish(held, RunState::NotStarted, None, None, Some(why));
                    continue;
                }
                if is_waiting {
                    is_told = now.kept.run.detail.as_ref() != Some(&why);
                    now.kept.run.detail = Some(why);
                } else {
                    now.problem = Some(why);
                }
                is_waiting
            };
            if is_told {
                self.feed.notify([held.id()]);
            }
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
        let is_owned = held.is_owned();
        held.until(|now| {
            if now.seeks.iter().any(Option::is_some) && now.kept.may_run {
                return Ok(true);
            }
            let rests = now.followed + RESTS;
            // Its end is to be written first.
            if is_owned {
                return Err(None);
            }
            if now.followers == 0 && rests <= Instant::now() {
                now.printed = <[Printed; 2]>::default();
                now.is_driven = false;
                return Ok(false);
            }
            Err((now.followers == 0).then_some(rests))
        })
        .await
    }

    /// Write the end of a command that could not be written, until it is. Never returns when it was.
    async fn writes_again(&self, held: &Held) {
        if !held.is_owned() {
            return std::future::pending().await;
        }
        loop {
            tokio::time::sleep(WRITES).await;
            if held.write().is_ok() {
                return;
            }
        }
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
                run.stop = stop.or(run.stop);
                let ended = match run.stop {
                    _ if state == RunState::NotStarted => None,
                    None => None,
                    Some(RunStop::Cancelled) => Some("it was cancelled".to_owned()),
                    Some(RunStop::Limit) => Some("its time was over".to_owned()),
                    Some(RunStop::InputLost) => {
                        let why = run.detail.take();
                        Some(why.unwrap_or_else(|| "its input broke off".to_owned()))
                    }
                };
                let all: Vec<_> = ended.into_iter().chain(why).collect();
                run.detail = (!all.is_empty()).then(|| all.join("; "));
                run.unreachable =
                    state == RunState::NotStarted && run.stop.is_none() && now.is_unreachable;
                if end.is_some() {
                    run.seen_at_ms = run.ended_at_ms;
                }
            }
            now.looks = Looks::No;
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
        if !may_run {
            // One that may have begun has its working copy by its record.
            if let Some(folder) = &request.folder {
                self.turn(held, &on, folder).await?;
            }
            held.now().is_unreachable = true;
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
            held.with(|now| {
                now.is_unreachable = false;
                now.is_rest_gone = true;
                now.seeks = [None; 2];
            });
            self.finish(held, state, None, None, Some(why));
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
            held.now().is_unreachable = false;
            let ready = crate::readiness::dispatch(provider, &machine, "before command dispatch");
            if let Err(failure) = ready.await {
                use crate::readiness::Failure;
                let why = match failure {
                    Failure::Unreachable(why) => {
                        held.now().is_unreachable = true;
                        return Err(format!("{READINESS_PENDING}{why}"));
                    }
                    Failure::Arriving(why) => return Err(format!("{READINESS_PENDING}{why}")),
                    Failure::Blocked(why) => format!("{READINESS_BLOCKED}{why}"),
                };
                self.finish(held, RunState::NotStarted, None, None, Some(why));
                return Ok(());
            }
            if let Some(folder) = &request.folder {
                match self.send(held, &there, &on, folder).await {
                    Ok(at) => directory = Some(at),
                    Err(Lacks::Now(why)) => {
                        held.with(|now| now.kept.run.state = RunState::Waiting);
                        self.save(held);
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
        self.attend(held, &there, begins.as_ref(), used).await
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
        if let Err(error) = held.write() {
            held.now().kept.may_run = false;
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

    /// See to a command that may have begun, until it is over. Fails when the rest of the output of one that is
    /// cannot be had now.
    async fn attend(
        &self,
        held: &Held,
        there: &There<'_>,
        begins: Option<&Begins>,
        used: Option<Used>,
    ) -> Result<(), String> {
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
        // The machine answers for a server that is gone. A connection is known to work by then.
        let limit = if begins.is_some() { FED } else { REACHED };
        let sees = async {
            let mut begins = begins;
            loop {
                let ended = self
                    .follow_there(held, there, begins, (&hears, &is_ending))
                    .await;
                match ended {
                    Some(Ok(end)) => {
                        self.waits_for_input(held, limit).await;
                        let stop = end.is_limit.then_some(RunStop::Limit);
                        let why = self.look_for_changes(held, there).await;
                        self.finish(held, RunState::Ended, stop, Some(end), why);
                        return Ok(());
                    }
                    Some(Err(Failed::Refused(why))) => {
                        self.finish(held, RunState::NotStarted, None, None, Some(why));
                        return Ok(());
                    }
                    // The machine has the rest, and may run again.
                    Some(Err(Failed::Stopped(why))) if held.now().is_over() => {
                        return Err(format!("{why}; the rest of the output is there"));
                    }
                    Some(Err(Failed::Stopped(why))) => {
                        let why = format!("{why}, which ended the command");
                        self.finish(held, RunState::Lost, None, None, Some(why));
                        return Ok(());
                    }
                    Some(Err(Failed::Lost(why))) => {
                        self.finish(held, RunState::Lost, None, None, Some(why));
                        return Ok(());
                    }
                    // Whoever has it now asks for it in another way.
                    None => {
                        let began = held.now().kept.run.state == RunState::Running;
                        begins = begins.filter(|_| !began);
                    }
                }
            }
        };
        let result = tokio::select! {
            result = sees => result,
            () = ends => Ok(()),
            () = gives => Ok(()),
        };
        // Nothing of the output is under way any more.
        held.with(|now| {
            for printed in &mut now.printed {
                printed.expects = None;
            }
        });
        result
    }

    /// A command that ended may have taken a break of the connection for the end of its input. Whoever gives it
    /// knows that soon.
    async fn waits_for_input(&self, held: &Held, limit: Duration) {
        let is_known = held.until(|now| {
            let is_known =
                now.is_over() || now.kept.fed != Fed::Some || now.kept.run.stop.is_some();
            if is_known { Ok(()) } else { Err(None) }
        });
        let _ = tokio::time::timeout(limit, is_known).await;
    }

    /// Find out what a command changed that just ended. Returns why nobody can tell.
    async fn look_for_changes(&self, held: &Held, there: &There<'_>) -> Option<String> {
        let request = held.with(|now| {
            if now.is_over() || now.kept.request.folder.is_none() {
                return None;
            }
            now.looks = Looks::Asks;
            Some(now.kept.request.clone())
        })?;
        let is_enough = held.until(|now| {
            if now.looks == Looks::Enough {
                Ok(())
            } else {
                Err(None)
            }
        });
        let is_late = async {
            if held.with(|now| now.kept.run.stop.is_some()) {
                tokio::time::sleep(LAST_LOOK).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        let noted = tokio::select! {
            noted = self.note(held, there, &request) => noted,
            () = is_enough => Err("that was cancelled".to_owned()),
            () = is_late => Err("the machine did not tell in time".to_owned()),
        };
        match noted {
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
                    if last.elapsed() < QUIET {
                        tokio::time::sleep_until(last + QUIET).await;
                        continue;
                    }
                    let given = held.given.lock().await;
                    if given.to.is_none() {
                        // All of it was given. Whoever says so again is answered.
                        drop(given);
                        return std::future::pending::<()>().await;
                    }
                    if given.at > 0 {
                        return;
                    }
                    drop(given);
                    // It goes on without, as when a terminal was closed where nobody typed anything.
                    tokio::time::sleep(QUIET).await;
                }
            };
            let given = tokio::select! {
                given = Input(input, None).give(there, true) => given,
                () = is_quiet => Err("nobody gave more of its input".to_owned()),
            };
            match given {
                Ok(()) => {
                    held.now().kept.fed = Fed::All;
                    let _ = held.write();
                    held.change();
                }
                Err(why) => {
                    held.now().kept.run.detail = Some(why);
                    self.stop(held, RunStop::InputLost);
                }
            }
        } else if held.with(|now| now.kept.fed == Fed::Some && !now.is_over()) {
            // An earlier server gave it.
            if there.has_input().await {
                held.now().kept.fed = Fed::All;
                let _ = held.write();
                held.change();
            } else {
                let why = "Bcode restarted before all of its input was there";
                held.now().kept.run.detail = Some(why.to_owned());
                self.stop(held, RunStop::InputLost);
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
            pending_server: None,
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
                        let why = "its machine sleeps when nobody uses it, so it is looked at every \
                                   five minutes";
                        held.with(|now| {
                            if now.kept.run.stop.is_none() {
                                now.kept.run.detail = Some(why.to_owned());
                            }
                        });
                        self.feed.notify([held.id()]);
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

/// How long a caller waits, which is no time that a caller may choose freely.
fn waits(ms: u32) -> Duration {
    Duration::from_millis(ms.into()).min(LONGEST_WAIT)
}

fn is_variable(name: &str) -> bool {
    !name.starts_with(|first: char| first.is_ascii_digit())
        && !name.is_empty()
        && (name.chars()).all(|one| one.is_ascii_alphanumeric() || one == '_')
}

/// Where a list goes on: when the last command of the one before was asked for, and its identifier.
fn position(told: &str) -> Option<(std::cmp::Reverse<u64>, String)> {
    let (at, id) = told.split_once('-')?;
    Some((std::cmp::Reverse(at.parse().ok()?), id.to_owned()))
}

#[cfg(all(test, unix))]
#[path = "service_tests.rs"]
pub(super) mod tests;

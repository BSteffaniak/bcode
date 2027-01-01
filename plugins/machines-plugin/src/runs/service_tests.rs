use super::{
    super::{
        Shown,
        attached::{Server, run, run_with_interrupt},
        folders,
        tests::first,
    },
    *,
};
use crate::{find::tests::Fakes, fleet::Fleet};
use bcode_machine_models::{
    MachineState,
    folders::{BringRequest, Brought, ChangedFiles, FolderState, TakeRequest},
};
use bcode_plugin_sdk::ServiceError;
use std::{
    os::unix::fs::PermissionsExt as _,
    sync::atomic::{AtomicBool, Ordering},
};

/// Output that nobody reads any more.
struct Closed;

impl std::io::Write for Closed {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        Err(std::io::ErrorKind::BrokenPipe.into())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Reaches the machines of a fleet.
struct Reached(Arc<Fakes>);

impl Reaches for Reached {
    fn providers(&self) -> BoxFuture<'_, Result<Providers<'_>, String>> {
        Box::pin(std::future::ready(Ok(self.0.providers())))
    }
}

/// A server with nothing between it and whoever asks.
pub(in crate::runs) struct Direct(pub Arc<Engine>);

fn told<T>(answer: author::Result<T>) -> Result<T, ServiceError> {
    answer.map_err(|error| ServiceError {
        code: error.service_code().unwrap_or("failed").to_owned(),
        message: error.to_string(),
    })
}

impl Server for Direct {
    fn start(&self, request: RunRequest) -> BoxFuture<'_, Result<RunNews, ServiceError>> {
        let engine = Arc::clone(&self.0);
        Box::pin(async move { told(engine.start(request).await) })
    }

    fn follow(&self, request: FollowRequest) -> BoxFuture<'_, Result<Vec<RunNews>, ServiceError>> {
        let engine = Arc::clone(&self.0);
        Box::pin(async move { Ok(told(engine.follow(request).await)?.runs) })
    }

    fn give_input(&self, request: InputRequest) -> BoxFuture<'_, Result<InputTaken, ServiceError>> {
        let engine = Arc::clone(&self.0);
        Box::pin(async move { told(engine.give_input(request).await) })
    }

    fn cancel(&self, id: &str) -> BoxFuture<'_, Result<(), ServiceError>> {
        let run = told(self.0.cancel(id)).map(drop);
        Box::pin(std::future::ready(run))
    }

    fn forget(&self, id: &str) -> BoxFuture<'_, Result<(), ServiceError>> {
        Box::pin(std::future::ready(told(self.0.forget(id))))
    }

    fn list(&self, request: RunsRequest) -> BoxFuture<'_, Result<RunList, ServiceError>> {
        Box::pin(std::future::ready(told(self.0.list(&request))))
    }

    fn take(&self, request: TakeRequest) -> BoxFuture<'_, Result<FolderState, ServiceError>> {
        Box::pin(async move { told(folders::take(request).await) })
    }

    fn changes(&self, id: &str) -> BoxFuture<'_, Result<ChangedFiles, ServiceError>> {
        Box::pin(std::future::ready(told(self.0.changes(id))))
    }

    fn bring(&self, request: BringRequest) -> BoxFuture<'_, Result<Brought, ServiceError>> {
        let engine = Arc::clone(&self.0);
        Box::pin(async move { told(engine.bring(request).await) })
    }
}

pub(in crate::runs) enum StartReply {
    Normal,
    Lost,
    Delayed(Box<OnceLock<RunRequest>>),
    LoseFollow,
    Held(PathBuf),
    LoseWaiting(PathBuf),
    StallForget(tokio::sync::Notify),
    StallCancel(tokio::sync::Notify),
    RaceCancel {
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
    },
}

/// What comes between the command line and its server.
pub(in crate::runs) struct Between {
    pub to: Direct,
    pub start_reply: StartReply,
    /// Which server has the commands, if not that one.
    pub follows: Option<Arc<Engine>>,
    /// The server answers no more.
    pub is_gone: AtomicBool,
    /// It is gone as soon as it has some input.
    pub ends_with_input: bool,
    /// It ends as soon as it has all of the input.
    pub dies_with_input: bool,
    /// How much of the output does not arrive.
    pub loses: u64,
}

impl Between {
    pub const fn new(to: Arc<Engine>) -> Self {
        Self {
            to: Direct(to),
            start_reply: StartReply::Normal,
            follows: None,
            is_gone: AtomicBool::new(false),
            ends_with_input: false,
            dies_with_input: false,
            loses: 0,
        }
    }

    fn answers(&self) -> Result<(), ServiceError> {
        if self.is_gone.load(Ordering::Relaxed) {
            return Err(ServiceError {
                code: "daemon_unavailable".to_owned(),
                message: "gone".to_owned(),
            });
        }
        Ok(())
    }
}

impl Server for Between {
    fn start(&self, request: RunRequest) -> BoxFuture<'_, Result<RunNews, ServiceError>> {
        Box::pin(async move {
            match &self.start_reply {
                StartReply::Normal | StartReply::StallForget(_) => {
                    return self.to.start(request).await;
                }
                StartReply::StallCancel(_) | StartReply::RaceCancel { .. } => {}
                StartReply::LoseWaiting(_) if request.wait_seconds.is_some() => {
                    return self.to.start(request).await;
                }
                StartReply::Held(marker) | StartReply::LoseWaiting(marker) => {
                    let mut request = request;
                    request.wait_ms = 0;
                    self.to.start(request).await?;
                    while !marker.exists() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }
                StartReply::Lost => {
                    self.to.start(request).await?;
                }
                StartReply::Delayed(saved) => {
                    let previous = saved.get_or_init(|| request.clone());
                    assert_eq!(previous.id, request.id);
                }
                StartReply::LoseFollow => {
                    let mut request = request;
                    if request.wait_seconds.is_none() {
                        request.wait_ms = 0;
                        self.is_gone.store(true, Ordering::Relaxed);
                    }
                    return self.to.start(request).await;
                }
            }
            Err(ServiceError {
                code: "daemon_unavailable".into(),
                message: "lost reply".into(),
            })
        })
    }

    fn follow(&self, request: FollowRequest) -> BoxFuture<'_, Result<Vec<RunNews>, ServiceError>> {
        let to = self.follows.as_ref().unwrap_or(&self.to.0);
        let to = Direct(Arc::clone(to));
        Box::pin(async move {
            self.answers()?;
            let mut runs = to.follow(request).await?;
            for news in &mut runs {
                news.run.out_bytes += self.loses;
            }
            Ok(runs)
        })
    }

    fn give_input(&self, request: InputRequest) -> BoxFuture<'_, Result<InputTaken, ServiceError>> {
        Box::pin(async move {
            self.answers()?;
            let is_some = !request.bytes.is_empty();
            let is_all = request.end;
            let taken = self.to.give_input(request).await;
            if is_some && self.ends_with_input {
                self.is_gone.store(true, Ordering::Relaxed);
            }
            if is_all && self.dies_with_input {
                self.is_gone.store(true, Ordering::Relaxed);
                dies(&self.to.0).await;
            }
            taken
        })
    }

    fn cancel(&self, id: &str) -> BoxFuture<'_, Result<(), ServiceError>> {
        if let StartReply::StallCancel(entered) = &self.start_reply {
            entered.notify_one();
            return Box::pin(std::future::pending());
        }
        if let StartReply::RaceCancel { entered, release } = &self.start_reply {
            let result = self.to.cancel(id);
            return Box::pin(async move {
                entered.notify_one();
                release.notified().await;
                result.await
            });
        }
        self.to.cancel(id)
    }

    fn forget(&self, id: &str) -> BoxFuture<'_, Result<(), ServiceError>> {
        if let StartReply::StallForget(entered) = &self.start_reply {
            entered.notify_one();
            return Box::pin(std::future::pending());
        }
        self.to.forget(id)
    }

    fn list(&self, request: RunsRequest) -> BoxFuture<'_, Result<RunList, ServiceError>> {
        self.to.list(request)
    }

    fn take(&self, request: TakeRequest) -> BoxFuture<'_, Result<FolderState, ServiceError>> {
        self.to.take(request)
    }

    fn changes(&self, id: &str) -> BoxFuture<'_, Result<ChangedFiles, ServiceError>> {
        self.to.changes(id)
    }

    fn bring(&self, request: BringRequest) -> BoxFuture<'_, Result<Brought, ServiceError>> {
        self.to.bring(request)
    }
}

/// Input that comes after a while. With the last, it never ends.
struct Later(Duration, &'static [u8], bool);

impl std::io::Read for Later {
    fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
        std::thread::sleep(std::mem::take(&mut self.0));
        if self.1.is_empty() && self.2 {
            std::thread::sleep(Duration::from_mins(5));
        }
        self.1.read(into)
    }
}

/// Bcode's server on this computer, which may restart.
pub(in crate::runs) struct Computer {
    pub fleet: Fleet,
    pub fakes: Arc<Fakes>,
    directory: tempfile::TempDir,
}

impl Computer {
    pub fn new(change: impl FnOnce(&mut Fleet)) -> Self {
        let mut fleet = Fleet::new(["web"]);
        change(&mut fleet);
        Self {
            fakes: Arc::new(fleet.fakes()),
            directory: tempfile::tempdir().expect("directory"),
            fleet,
        }
    }

    pub fn engine(&self) -> Arc<Engine> {
        let reaches = Box::new(Reached(Arc::clone(&self.fakes)));
        let feed = NotificationFeed::new();
        Engine::new(reaches, self.directory.path().join("runs"), feed)
    }

    /// Have a server end as when it is killed, and the next one begin.
    pub async fn restarts(&self, engine: Arc<Engine>) -> Arc<Engine> {
        dies(&engine).await;
        self.engine()
    }

    /// Whether something can be written to the records.
    fn has_room(&self, has_room: bool) {
        let mode = if has_room { 0o700 } else { 0o500 };
        let runs = self.directory.path().join("runs");
        std::fs::set_permissions(runs, std::fs::Permissions::from_mode(mode)).expect("set");
    }

    pub fn is_there(&self, file: &str) -> bool {
        self.fleet.home("web").join(file).exists()
    }

    pub async fn appears(&self, file: &str) {
        let until = Instant::now() + Duration::from_secs(20);
        while !self.is_there(file) {
            assert!(Instant::now() < until, "{file} did not appear");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

async fn dies(engine: &Engine) {
    let all: Vec<_> = engine.runs().values().cloned().collect();
    for held in &all {
        let task = held.task.lock().expect("task").take();
        if let Some(task) = task {
            task.abort();
        }
    }
    tokio::task::yield_now().await;
    for held in &all {
        *held.record() = None;
        *held.copy.lock().expect("copy") = None;
    }
}

/// Wait until a command is as wanted.
async fn is_so(held: &Held, mut is_so: impl FnMut(&Now) -> bool) {
    let so = held.until(|now| if is_so(now) { Ok(()) } else { Err(None) });
    let so = tokio::time::timeout(Duration::from_secs(60), so).await;
    so.expect("in time");
}

pub(in crate::runs) async fn runs(held: &Held) {
    is_so(held, |now| now.kept.run.state == RunState::Running).await;
}

pub(in crate::runs) fn request(command: &str) -> RunRequest {
    RunRequest {
        id: uuid::Uuid::new_v4().to_string(),
        machine: "web".to_owned(),
        machine_id: None,
        command: command.to_owned(),
        folder: None,
        env: BTreeMap::new(),
        input: false,
        limit_seconds: None,
        wait_seconds: None,
        unattended: false,
        session: None,
        group: None,
        wait_ms: 0,
    }
}

pub(in crate::runs) async fn started(engine: &Arc<Engine>, request: &RunRequest) -> RunNews {
    let started = Arc::clone(engine).start(request.clone()).await;
    started.expect("started")
}

/// Follow a command to its end, with all that it printed from there on.
pub(in crate::runs) async fn followed(
    engine: &Arc<Engine>,
    id: &str,
    mut has: [u64; 2],
) -> (api::Run, [Vec<u8>; 2]) {
    let mut printed = [Vec::new(), Vec::new()];
    loop {
        let position = RunPosition {
            id: id.to_owned(),
            out: has[0],
            err: has[1],
        };
        let request = FollowRequest {
            runs: vec![position],
            wait_ms: 10_000,
            state_only: false,
        };
        let followed = Arc::clone(engine).follow(request).await.expect("followed");
        let news = followed.runs.into_iter().next().expect("news");
        let is_last = news.complete;
        for (of, part) in [news.out, news.err].into_iter().enumerate() {
            if let Some(part) = part {
                assert_eq!(part.at, has[of]);
                has[of] += part.bytes.len() as u64;
                printed[of].extend(part.bytes);
            }
        }
        if is_last {
            assert!(is_over(news.run.state));
            return (news.run, printed);
        }
    }
}

/// Wait for a notification that a command is over, without asking anybody meanwhile.
pub(in crate::runs) async fn told_over(engine: &Arc<Engine>, id: &str) -> api::Run {
    let held = engine.held(id).expect("known");
    let over = held.until(|now| {
        if now.is_over() {
            Ok(now.kept.run.clone())
        } else {
            Err(None)
        }
    });
    tokio::time::timeout(Duration::from_secs(60), over)
        .await
        .expect("over")
}

#[tokio::test]
async fn a_command_is_followed_and_read_again() {
    let computer = Computer::new(|_| {});
    let engine = computer.engine();
    let mut wants = request("echo \"$ONE\"; echo error >&2; exit 3");
    wants.env.insert("ONE".to_owned(), "it's $HOME".to_owned());
    let news = started(&engine, &wants).await;
    assert_eq!(news.run.on.expect("known").name, "web");
    let (run, printed) = followed(&engine, &wants.id, [0; 2]).await;
    assert_eq!((run.state, run.exit_code), (RunState::Ended, Some(3)));
    assert_eq!(printed, [b"it's $HOME\n".to_vec(), b"error\n".to_vec()]);
    assert_eq!((run.out_bytes, run.err_bytes), (11, 6));
    // Asked for once more, it is told once more and does nothing.
    let again = started(&engine, &wants).await;
    assert_eq!(again.run, run);
    let mut other = request("other");
    other.id.clone_from(&wants.id);
    let refused = Arc::clone(&engine).start(other).await;
    assert!(
        refused
            .expect_err("another")
            .to_string()
            .contains("used for another")
    );
    // Nothing secret is written, here or there.
    let records = computer.directory.path().join("runs");
    let kept = std::fs::read_to_string(records.join(format!("{}.json", wants.id)));
    assert!(!kept.expect("kept").contains("it's"));

    // The next server has it from the machine.
    let engine = computer.engine();
    let (_, printed) = followed(&engine, &wants.id, [5, 0]).await;
    assert_eq!(printed, [b"$HOME\n".to_vec(), b"error\n".to_vec()]);
    engine.forget(&wants.id).expect("forgotten");
    assert!(engine.held(&wants.id).is_err());
    let runs = computer.fleet.home("web").join(".local/state/bcode/runs");
    let until = Instant::now() + Duration::from_secs(20);
    while std::fs::read_dir(&runs).expect("runs").next().is_some() {
        assert!(Instant::now() < until, "it is still there");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn the_end_is_told_without_anybody_who_asks_also_to_the_next_server() {
    let computer = Computer::new(|_| {});
    let engine = computer.engine();
    let wants = request("echo ran >>ran; while [ ! -e go ]; do sleep 0.1; done; exit 4");
    let since = engine.feed.revision();
    started(&engine, &wants).await;
    computer.appears("ran").await;
    // Nobody follows it.
    engine.held(&wants.id).expect("known").now().followed -= FOLLOWED;
    engine.held(&wants.id).expect("known").change();
    computer.fleet.write("web", "go", "");
    let run = told_over(&engine, &wants.id).await;
    assert_eq!((run.state, run.exit_code), (RunState::Ended, Some(4)));
    // That it began, and that it ended.
    assert_eq!(engine.feed.revision() - since, 2);

    std::fs::remove_file(computer.fleet.home("web").join("go")).expect("removed");
    let wants = request("touch second; while [ ! -e go ]; do sleep 0.1; done; exit 5");
    started(&engine, &wants).await;
    computer.appears("second").await;
    let held = engine.held(&wants.id).expect("known");
    runs(&held).await;
    // It ends while there is no server.
    let next = computer.restarts(engine).await;
    computer.fleet.write("web", "go", "");
    next.look(&mut Before::default(), Duration::ZERO);
    let run = told_over(&next, &wants.id).await;
    assert_eq!((run.state, run.exit_code), (RunState::Ended, Some(5)));
    assert!(next.feed.revision() >= 1);
}

#[tokio::test]
async fn a_command_waits_for_its_machine_and_can_be_given_up() {
    let computer = Computer::new(|_| {});
    let engine = computer.engine();
    computer.fleet.write("web", "unreachable", "");
    let mut once = request("touch once");
    once.wait_seconds = Some(0);
    started(&engine, &once).await;
    let (run, _) = followed(&engine, &once.id, [0; 2]).await;
    assert_eq!(run.state, RunState::NotStarted);
    assert!(run.unreachable && run.detail.expect("why").contains("cannot be reached"));

    let cancelled = request("touch cancelled");
    started(&engine, &cancelled).await;
    engine.cancel(&cancelled.id).expect("cancelled");
    let run = told_over(&engine, &cancelled.id).await;
    assert_eq!(
        (run.state, run.stop, run.unreachable),
        (RunState::NotStarted, Some(RunStop::Cancelled), false)
    );

    let left = request("touch left");
    started(&engine, &left).await;
    let held = engine.held(&left.id).expect("known");
    held.now().followed -= ATTENDED;
    held.change();
    assert_eq!(
        told_over(&engine, &left.id).await.state,
        RunState::NotStarted
    );

    let mut waits = request("touch waited");
    waits.unattended = true;
    started(&engine, &waits).await;
    held.until(|now| if now.is_over() { Ok(()) } else { Err(None) })
        .await;
    let held = engine.held(&waits.id).expect("known");
    held.until(|now| {
        if now.kept.run.detail.is_some() {
            Ok(())
        } else {
            Err(None)
        }
    })
    .await;
    std::fs::remove_file(computer.fleet.home("web").join("unreachable")).expect("removed");
    assert_eq!(told_over(&engine, &waits.id).await.exit_code, Some(0));
    for (file, wanted) in [
        ("once", false),
        ("cancelled", false),
        ("left", false),
        ("waited", true),
    ] {
        assert_eq!(computer.is_there(file), wanted, "{file}");
    }
}

#[tokio::test]
async fn a_command_is_ended_when_that_is_asked_for_or_its_time_is_over() {
    let computer = Computer::new(|_| {});
    let engine = computer.engine();
    let long = request("touch began; sleep 300");
    started(&engine, &long).await;
    computer.appears("began").await;
    engine.cancel(&long.id).expect("cancelled");
    let run = told_over(&engine, &long.id).await;
    assert_eq!(
        (run.state, run.stop),
        (RunState::Ended, Some(RunStop::Cancelled))
    );
    assert_eq!(run.exit_code, Some(143));
    assert_eq!(run.detail.as_deref(), Some("it was cancelled"));

    let mut short = request("echo before; sleep 300");
    short.limit_seconds = Some(1);
    started(&engine, &short).await;
    let (run, printed) = followed(&engine, &short.id, [0; 2]).await;
    assert_eq!(
        (run.state, run.stop),
        (RunState::Ended, Some(RunStop::Limit))
    );
    assert_eq!(printed[0], b"before\n");
}

#[tokio::test]
async fn input_is_taken_once_and_its_loss_ends_the_command() {
    let computer = Computer::new(|_| {});
    let engine = computer.engine();
    let mut wants = request("cat");
    wants.input = true;
    started(&engine, &wants).await;
    let give = |at, bytes: &[u8], end| {
        let request = InputRequest {
            id: wants.id.clone(),
            at,
            bytes: bytes.to_vec(),
            end,
        };
        Arc::clone(&engine).give_input(request)
    };
    assert_eq!(give(0, b"one ", false).await.expect("taken").at, 4);
    // The answer was lost.
    assert_eq!(give(0, b"one ", false).await.expect("taken").at, 4);
    assert!(give(9, b"later", false).await.is_err());
    assert_eq!(give(4, b"two", true).await.expect("taken").at, 7);
    let (run, printed) = followed(&engine, &wants.id, [0; 2]).await;
    assert_eq!((run.exit_code, &*printed[0]), (Some(0), &b"one two"[..]));
    assert!(give(7, b"three", false).await.expect("told").closed);

    // Nothing is lost of an input that never began, and the next server gives it.
    let mut quiet = request("cat");
    quiet.input = true;
    started(&engine, &quiet).await;
    runs(&engine.held(&quiet.id).expect("known")).await;
    let next = computer.restarts(engine).await;
    let give = |engine: &Arc<Engine>, bytes: &[u8]| {
        let request = InputRequest {
            id: quiet.id.clone(),
            at: 0,
            bytes: bytes.to_vec(),
            end: false,
        };
        Arc::clone(engine).give_input(request)
    };
    assert_eq!(give(&next, b"some").await.expect("taken").at, 4);
    // The one after it cannot give the rest, whatever it is asked first.
    let last = computer.restarts(next).await;
    assert!(give(&last, b"some").await.expect("told").closed);
    let run = told_over(&last, &quiet.id).await;
    assert_eq!(run.stop, Some(RunStop::InputLost));
    assert!(run.detail.expect("why").contains("restarted before all"));
}

#[tokio::test]
async fn a_machine_that_sleeps_is_left_alone() {
    let computer = Computer::new(|fleet| fleet.fake.asleep = vec!["other"]);
    let engine = computer.engine();
    let wants = request("touch began; sleep 1; echo done");
    started(&engine, &wants).await;
    computer.appears("began").await;
    let held = engine.held(&wants.id).expect("known");
    runs(&held).await;
    held.now().followed -= FOLLOWED;
    held.change();
    held.until(|now| {
        if now.kept.run.detail.is_some() {
            Ok(())
        } else {
            Err(None)
        }
    })
    .await;
    let run = held.now().kept.run.clone();
    assert!(run.detail.expect("told").contains("every five minutes"));
    // Whoever follows it has it reached.
    let (run, printed) = followed(&engine, &wants.id, [0; 2]).await;
    assert_eq!((run.state, &*printed[0]), (RunState::Ended, &b"done\n"[..]));
}

#[tokio::test]
async fn much_output_waits_until_it_is_read() {
    let computer = Computer::new(|_| {});
    let engine = computer.engine();
    let wants = request("head -c 12000000 /dev/zero | tr '\\0' a; exit 6");
    started(&engine, &wants).await;
    let held = engine.held(&wants.id).expect("known");
    held.until(|now| {
        if now.printed[0].bytes.len() >= KEPT_BYTES {
            Ok(())
        } else {
            Err(None)
        }
    })
    .await;
    assert!(held.now().printed[0].bytes.len() < KEPT_BYTES + (1 << 20));
    let (run, printed) = followed(&engine, &wants.id, [0; 2]).await;
    assert_eq!((run.exit_code, printed[0].len()), (Some(6), 12_000_000));
    // The beginning is on the machine alone by now.
    let (_, printed) = followed(&engine, &wants.id, [0; 2]).await;
    assert_eq!(printed[0].len(), 12_000_000);
}

#[tokio::test]
async fn the_command_line_has_the_server_do_it_or_does_it_itself() {
    let computer = Computer::new(|_| {});
    let direct = Direct(computer.engine());
    let providers = computer.fakes.providers();
    let provider = providers.all().await[0];
    let machine = provider.machines().await.expect("asked").machines.remove(0);
    let shown = || Shown::to(std::io::sink(), std::io::sink());
    let input = &b"from here"[..];
    let command = "cat >given; exit 7";
    let done = run(Some(&direct), provider, &machine, command, input, shown()).await;
    assert_eq!(done, Ok(7));
    let given = std::fs::read(computer.fleet.home("web").join("given"));
    assert_eq!(given.expect("given"), b"from here");
    // It is forgotten once its status was passed on.
    assert!(direct.0.runs().is_empty());

    // One that nobody reads ends there, and nothing of it is left.
    let closed = Shown::to(Closed, std::io::sink());
    let done = run(Some(&direct), provider, &machine, "yes", input, closed).await;
    assert_eq!(done, Ok(141));
    assert!(direct.0.runs().is_empty());

    // This one takes nothing.
    std::fs::remove_dir_all(computer.directory.path()).expect("removed");
    std::fs::write(computer.directory.path(), "").expect("written");
    let done = run(Some(&direct), provider, &machine, command, input, shown()).await;
    assert_eq!(done, Ok(7));
    std::fs::remove_file(computer.directory.path()).expect("removed");
}

#[tokio::test]
async fn whoever_asks_first_after_a_restart_hears_what_is_lost() {
    let computer = Computer::new(|_| {});
    let engine = computer.engine();
    let away = Computer::new(|_| {});
    away.fleet.write("web", "unreachable", "");
    let without = away.engine();
    let mut secret = request("touch began");
    secret.env.insert("ONE".to_owned(), "secret".to_owned());
    secret.unattended = true;
    started(&without, &secret).await;
    let mut half = request("cat >half");
    half.input = true;
    started(&engine, &half).await;
    runs(&engine.held(&half.id).expect("known")).await;
    let first = InputRequest {
        id: half.id.clone(),
        at: 0,
        bytes: b"begin".to_vec(),
        end: false,
    };
    Arc::clone(&engine).give_input(first).await.expect("taken");

    // The same request again begins nothing without its environment.
    let next = away.restarts(without).await;
    let news = started(&next, &secret).await;
    assert_eq!(news.run.state, RunState::NotStarted);
    assert!(news.complete && !news.run.unreachable);
    let next = computer.restarts(engine).await;
    let (run, _) = followed(&next, &half.id, [0; 2]).await;
    // It may have ended by itself, as if that were all.
    assert_eq!(run.stop, Some(RunStop::InputLost));
}

#[tokio::test]
async fn one_server_at_a_time_sees_to_a_command() {
    let computer = Computer::new(|_| {});
    let [engine, other] = [(); 2].map(|()| computer.engine());
    let wants = request("echo ran >>ran; while [ ! -e go ]; do sleep 0.1; done; echo done");
    started(&engine, &wants).await;
    let code = |error: author::Error| error.service_code().map(str::to_owned);
    let elsewhere = Some("run_elsewhere".to_owned());
    let refused = Arc::clone(&other).start(wants.clone()).await;
    assert_eq!(code(refused.expect_err("elsewhere")), elsewhere);
    assert_eq!(
        code(other.cancel(&wants.id).expect_err("elsewhere")),
        elsewhere
    );
    // It is known there all the same, and that it ended is told.
    let mut before = Before::default();
    other.look(&mut before, ORPHANED);
    let list = |engine: &Arc<Engine>| engine.list(&RunsRequest::default()).expect("list").runs;
    assert_eq!(list(&other).len(), 1);
    let since = other.feed.revision();
    computer.appears("ran").await;
    runs(&engine.held(&wants.id).expect("known")).await;
    dies(&engine).await;
    // The next server of its own version may be about to begin, which its command line asks.
    other.look(&mut before, ORPHANED);
    other.look(&mut before, ORPHANED);
    assert!(before.orphans.contains_key(&wants.id));
    assert!(!other.runs().contains_key(&wants.id));
    // Nobody asked for it, and the other one has it.
    other.look(&mut before, Duration::ZERO);
    let held = other.held(&wants.id).expect("known");
    assert!(held.is_owned());
    computer.fleet.write("web", "go", "");
    let (run, printed) = followed(&other, &wants.id, [0; 2]).await;
    assert_eq!((run.exit_code, &*printed[0]), (Some(0), &b"done\n"[..]));
    assert!(other.feed.revision() > since);
    let ran = std::fs::read_to_string(computer.fleet.home("web").join("ran"));
    assert_eq!(ran.expect("ran"), "ran\n");
    // Once it is over, anybody may forget it.
    let third = computer.engine();
    third.forget(&wants.id).expect("forgotten");
    assert_eq!(
        code(other.held(&wants.id).err().expect("gone")).as_deref(),
        Some("run_unknown")
    );
}

#[tokio::test]
async fn output_that_only_the_machine_has_is_not_all_that_there_is() {
    let computer = Computer::new(|_| {});
    let engine = computer.engine();
    let wants = request("echo one; echo two");
    started(&engine, &wants).await;
    let (_, printed) = followed(&engine, &wants.id, [0; 2]).await;
    assert_eq!(printed[0], b"one\ntwo\n");
    // The next server has nothing of it yet.
    let next = computer.restarts(engine).await;
    let position = |out| RunPosition {
        id: wants.id.clone(),
        out,
        err: 0,
    };
    let news = async |position| {
        let request = FollowRequest {
            runs: vec![position],
            wait_ms: 0,
            state_only: false,
        };
        let followed = Arc::clone(&next).follow(request).await;
        followed.expect("followed").runs
    };
    let lacks = news(position(4)).await;
    assert_eq!(lacks[0].run.state, RunState::Ended);
    assert!(lacks[0].out.is_none() && !lacks[0].complete);
    assert!(news(position(8)).await[0].complete);
    let (_, printed) = followed(&next, &wants.id, [4, 0]).await;
    assert_eq!(printed[0], b"two\n");
}

#[test]
fn every_command_has_its_share_of_an_answer() {
    let now = |sizes: [usize; 2]| {
        let mut kept = Kept::new(request("true"), None, false);
        kept.run.state = RunState::Ended;
        [kept.run.out_bytes, kept.run.err_bytes] = sizes.map(|size| size as u64);
        let held = Held::new(kept, BTreeMap::new(), None);
        for (of, size) in sizes.into_iter().enumerate() {
            held.now().printed[of].add(0, &vec![b'x'; size]);
        }
        held
    };
    let sizes = |sizes, most| {
        let news = now(sizes).now().news([0; 2], most);
        let size = |part: Option<RunPart>| part.map_or(0, |part| part.bytes.len());
        (size(news.out), size(news.err), news.complete)
    };
    assert_eq!(sizes([100, 100], 40), (20, 20, false));
    assert_eq!(sizes([100, 5], 40), (35, 5, false));
    assert_eq!(sizes([5, 100], 40), (5, 35, false));
    assert_eq!(sizes([5, 6], 40), (5, 6, true));
    assert_eq!(sizes([0, 0], 40), (0, 0, true));
}

#[tokio::test]
async fn a_list_goes_on_where_it_ended_and_names_what_nobody_can_read() {
    let computer = Computer::new(|_| {});
    let engine = computer.engine();
    let mut all = Vec::new();
    for at in 0..=MOST_LISTED as u64 {
        let mut kept = Kept::new(request("true"), None, false);
        kept.run.state = RunState::NotStarted;
        kept.run.asked_at_ms = now_ms() - at / 2;
        let owned = engine
            .records
            .own(&kept.run.id)
            .expect("told")
            .expect("free");
        owned.write(&kept).expect("written");
        all.push(kept.run.id);
    }
    let broken = uuid::Uuid::new_v4().to_string();
    let file = computer
        .directory
        .path()
        .join("runs")
        .join(format!("{broken}.json"));
    std::fs::write(&file, "{}").expect("written");
    let first = engine.list(&RunsRequest::default()).expect("list");
    assert_eq!(
        (first.runs.len(), &first.unreadable),
        (MOST_LISTED, &vec![broken.clone()])
    );
    let rest = RunsRequest {
        after: first.next,
        ..RunsRequest::default()
    };
    let rest = engine.list(&rest).expect("list");
    assert_eq!(
        (rest.runs.len(), rest.next, rest.unreadable.len()),
        (1, None, 0)
    );
    let told: std::collections::BTreeSet<_> = first
        .runs
        .iter()
        .chain(&rest.runs)
        .map(|run| &run.id)
        .collect();
    assert_eq!(told, all.iter().collect());
    // Its identifier never begins anything again.
    let mut again = request("touch again");
    again.id = broken;
    let error = Arc::clone(&engine)
        .start(again)
        .await
        .expect_err("unreadable");
    assert_eq!(error.service_code(), Some("run_unreadable"));
    assert_eq!(std::fs::read_to_string(file).expect("left alone"), "{}");
    let names_a_file = engine.held("../runs/x").err().expect("unknown");
    assert_eq!(names_a_file.service_code(), Some("run_unknown"));
}

#[tokio::test]
async fn another_reason_to_wait_is_told() {
    let computer = Computer::new(|_| {});
    let engine = computer.engine();
    computer.fleet.write("web", "unreachable", "");
    let wants = request("true");
    started(&engine, &wants).await;
    let held = engine.held(&wants.id).expect("known");
    is_so(&held, |now| now.kept.run.detail.is_some()).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let before = engine.feed.revision();
    held.now().kept.run.detail = Some("something else".to_owned());
    is_so(&held, |now| {
        now.kept.run.detail.as_deref() != Some("something else")
    })
    .await;
    let until = Instant::now() + Duration::from_secs(2);
    while engine.feed.revision() == before {
        assert!(Instant::now() < until, "nobody was told");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn what_nobody_waits_for_any_more_does_not_begin_after_a_restart() {
    let computer = Computer::new(|_| {});
    let engine = computer.engine();
    computer.fleet.write("web", "unreachable", "");
    let [left, wanted, mut alone] =
        ["left", "wanted", "alone"].map(|file| request(&format!("touch {file}")));
    alone.unattended = true;
    for wants in [&left, &wanted, &alone] {
        started(&engine, wants).await;
        let held = engine.held(&wants.id).expect("known");
        is_so(&held, |now| now.kept.run.detail.is_some()).await;
    }
    let next = computer.restarts(engine).await;
    std::fs::remove_file(computer.fleet.home("web").join("unreachable")).expect("removed");
    next.look(&mut Before::default(), Duration::ZERO);
    let run = told_over(&next, &alone.id).await;
    assert_eq!(run.exit_code, Some(0));
    let (run, _) = followed(&next, &wanted.id, [0; 2]).await;
    assert_eq!(run.exit_code, Some(0));
    assert!(computer.is_there("wanted"));

    let held = next.held(&left.id).expect("known");
    assert_eq!(held.now().kept.run.state, RunState::Waiting);
    held.now().followed -= ATTENDED;
    held.change();
    assert_eq!(told_over(&next, &left.id).await.state, RunState::NotStarted);
    assert!(!computer.is_there("left"));
}

#[tokio::test]
async fn output_on_a_machine_that_stopped_is_missing_not_over() {
    let computer = Computer::new(|_| {});
    let engine = computer.engine();
    let wants = request("echo one; echo two");
    started(&engine, &wants).await;
    told_over(&engine, &wants.id).await;
    let next = computer.restarts(engine).await;
    let providers = computer.fakes.providers();
    let provider = providers.all().await[0];
    let id = provider.machines().await.expect("asked").machines[0]
        .id
        .clone();
    computer.fakes.set(&id, MachineState::Stopped);
    computer.fleet.write("web", "unreachable", "");
    let news = async |wait_ms| {
        let position = RunPosition {
            id: wants.id.clone(),
            out: 4,
            err: 0,
        };
        let request = FollowRequest {
            runs: vec![position],
            wait_ms,
            state_only: false,
        };
        let followed = Arc::clone(&next).follow(request).await;
        followed.expect("followed").runs.remove(0)
    };
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        let told = news(1000).await;
        assert!(!told.complete, "it lacks something");
        if (told.problem).is_some_and(|why| why.contains("the rest of the output is there")) {
            break;
        }
        assert!(Instant::now() < until, "nobody says why");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // It is read as soon as the machine runs again.
    computer.fakes.set(&id, MachineState::Running);
    std::fs::remove_file(computer.fleet.home("web").join("unreachable")).expect("removed");
    let (run, printed) = followed(&next, &wants.id, [4, 0]).await;
    assert_eq!((run.exit_code, &*printed[0]), (Some(0), &b"two\n"[..]));

    // One that is gone has nothing any more, which whoever asks sees by the sizes.
    let last = computer.restarts(next).await;
    computer.fakes.set_gone(&id);
    let (run, printed) = followed(&last, &wants.id, [4, 0]).await;
    assert_eq!((run.out_bytes, &*printed[0]), (8, &b""[..]));
}

#[tokio::test]
async fn the_rest_of_the_output_comes_however_often_it_is_asked_for() {
    // To connect takes longer than each question waits.
    let computer = Computer::new(|fleet| {
        let connects = &mut fleet.fake.reach[1];
        *connects = format!("sleep 0.5; {connects}");
    });
    let engine = computer.engine();
    let wants = request("echo one; echo two");
    started(&engine, &wants).await;
    told_over(&engine, &wants.id).await;
    let next = computer.restarts(engine).await;
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        let request = FollowRequest {
            runs: vec![RunPosition {
                id: wants.id.clone(),
                out: 4,
                err: 0,
            }],
            wait_ms: 100,
            state_only: false,
        };
        let followed = Arc::clone(&next).follow(request).await;
        if let Some(part) = followed.expect("followed").runs.remove(0).out {
            assert_eq!((part.at, &*part.bytes), (4, &b"two\n"[..]));
            break;
        }
        assert!(Instant::now() < until, "each question began it anew");
    }
}

/// Run a command line on the machine as `bcode machine run` does.
async fn ran(
    computer: &Computer,
    server: &Between,
    command: &str,
    input: impl std::io::Read + Send + 'static,
) -> Result<u8, String> {
    let providers = computer.fakes.providers();
    let provider = providers.all().await[0];
    let machine = provider.machines().await.expect("asked").machines.remove(0);
    let shown = Shown::to(std::io::sink(), std::io::sink());
    let done = run(Some(server), provider, &machine, command, input, shown);
    let done = tokio::time::timeout(Duration::from_secs(60), done).await;
    done.expect("in time")
}

#[tokio::test]
async fn the_command_line_fails_when_the_end_of_the_output_is_missing() {
    let computer = Computer::new(|_| {});
    let server = Between {
        loses: 3,
        ..Between::new(computer.engine())
    };
    let done = ran(&computer, &server, "echo one", &b""[..]).await;
    let why = done.expect_err("missing");
    assert!(why.contains("at least 3 bytes"), "{why}");
}

#[tokio::test]
async fn the_command_line_fails_when_its_server_ends_with_a_part_of_the_input() {
    let computer = Computer::new(|_| {});
    let server = Between {
        ends_with_input: true,
        ..Between::new(computer.engine())
    };
    let input = Later(Duration::ZERO, b"half", true);
    let done = ran(&computer, &server, "cat >half; touch ended", input).await;
    let why = done.expect_err("cut");
    assert!(why.contains("its input broke off"), "{why}");
}

#[tokio::test]
async fn input_that_the_server_has_nothing_of_is_given_without_it() {
    let computer = Computer::new(|_| {});
    let server = Between::new(computer.engine());
    server.is_gone.store(true, Ordering::Relaxed);
    let input = Later(Duration::from_secs(6), b"later", false);
    let done = ran(&computer, &server, "cat >given; exit 7", input).await;
    assert_eq!(done, Ok(7));
    let given = std::fs::read(computer.fleet.home("web").join("given"));
    assert_eq!(given.expect("given"), b"later");
}

#[tokio::test]
async fn a_command_keeps_its_server_until_its_end_is_written() {
    let computer = Computer::new(|_| {});
    let engine = computer.engine();
    let mut wants = request("cat >given; while [ ! -e go ]; do sleep 0.1; done");
    wants.input = true;
    started(&engine, &wants).await;
    let held = engine.held(&wants.id).expect("known");
    runs(&held).await;
    computer.has_room(false);
    let give = || {
        let request = InputRequest {
            id: wants.id.clone(),
            at: 0,
            bytes: b"all".to_vec(),
            end: true,
        };
        Arc::clone(&engine).give_input(request)
    };
    // Nothing of it was taken, so it may come again.
    assert!(give().await.is_err());
    assert_eq!(held.now().kept.fed, Fed::Nothing);
    computer.has_room(true);
    assert_eq!(give().await.expect("taken").at, 3);
    is_so(&held, |now| now.kept.fed == Fed::All).await;
    computer.has_room(false);
    computer.fleet.write("web", "go", "");
    assert_eq!(told_over(&engine, &wants.id).await.exit_code, Some(0));
    assert!(held.is_owned());

    // One that did not begin is no other server's to begin either.
    let next = computer.engine();
    assert!(next.held(&wants.id).is_err());
    computer.has_room(true);
    let until = Instant::now() + Duration::from_secs(20);
    while held.is_owned() {
        assert!(Instant::now() < until, "nobody writes it");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let run = next.held(&wants.id).expect("known").now().kept.run.clone();
    assert_eq!((run.state, run.exit_code), (RunState::Ended, Some(0)));
}

#[tokio::test]
async fn what_did_not_begin_for_want_of_a_record_never_does() {
    let computer = Computer::new(|_| {});
    let engine = computer.engine();
    computer.fleet.write("web", "unreachable", "");
    let mut wants = request("touch began");
    wants.unattended = true;
    started(&engine, &wants).await;
    let held = engine.held(&wants.id).expect("known");
    is_so(&held, |now| now.kept.run.detail.is_some()).await;
    computer.has_room(false);
    std::fs::remove_file(computer.fleet.home("web").join("unreachable")).expect("removed");
    let run = told_over(&engine, &wants.id).await;
    assert_eq!(run.state, RunState::NotStarted);
    // The record says that it waits, so nobody else may have it.
    let next = computer.engine();
    assert!(held.is_owned() && next.held(&wants.id).is_err());
    computer.has_room(true);
    let until = Instant::now() + Duration::from_secs(20);
    while held.is_owned() {
        assert!(Instant::now() < until, "nobody writes it");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let known = next.held(&wants.id).expect("known");
    assert_eq!(known.now().kept.run.state, RunState::NotStarted);
    assert!(!computer.is_there("began"));
}

#[tokio::test]
async fn what_goes_on_printing_makes_no_command_fail() {
    let computer = Computer::new(|_| {});
    let prints = "(i=0; while [ $i -lt 300 ]; do echo $i; i=$((i + 1)); sleep 0.01; done) &";
    let command = format!("{prints} sleep 0.5; head -c 3000000 /dev/zero >&2; echo ok");
    let server = Between::new(computer.engine());
    let done = ran(&computer, &server, &command, &b""[..]).await;
    assert_eq!(done, Ok(0));
    // Each stream is there up to the end of the command.
    let engine = computer.engine();
    let wants = request(&command);
    started(&engine, &wants).await;
    let (run, printed) = followed(&engine, &wants.id, [0; 2]).await;
    assert_eq!(printed[1].len(), 3_000_000);
    assert_eq!(run.out_bytes, printed[0].len() as u64);
    let text = String::from_utf8_lossy(&printed[0]);
    assert!(text.lines().any(|line| line == "ok"));
}

#[test]
fn what_nobody_read_yet_stays_when_the_command_ends() {
    let mut printed = Printed::default();
    printed.add(0, b"some");
    printed.finish(9);
    assert_eq!(printed.part(0, 9).expect("kept").bytes, b"some");
    assert_eq!(printed.floor, 0);
}

#[tokio::test]
async fn output_that_a_full_disk_lost_is_missing() {
    let computer = Computer::new(|fleet| {
        let dd = "#!/bin/sh\nfor one; do case $one in of=*) of=$one;; esac; done\n\
                  PATH=/usr/bin:/bin dd bs=1 count=100 \"$of\" 2>/dev/null\n[ ! -s \"${of#of=}\" ]\n";
        fleet.program("web", "dd", dd);
        // What sees to a command has the path of the connection.
        first(fleet, "PATH=$HOME/bin:$PATH; export PATH");
    });
    let command = "head -c 5000 /dev/zero >&2; head -c 5000 /dev/zero; exit 0";
    let server = Between::new(computer.engine());
    let done = ran(&computer, &server, command, &b""[..]).await;
    let why = done.expect_err("missing");
    assert!(why.contains("at least 9800 bytes"), "{why}");
    // Without the server as well.
    server.is_gone.store(true, Ordering::Relaxed);
    let done = ran(&computer, &server, command, &b""[..]).await;
    let why = done.expect_err("missing");
    assert!(why.contains("at least 9800 bytes"), "{why}");
}

#[tokio::test]
async fn input_that_the_server_never_gave_ends_the_command() {
    let computer = Computer::new(|fleet| {
        first(fleet, "case $0 in *'feed_run '*-*-*) exit 255;; esac");
    });
    let server = Between {
        dies_with_input: true,
        ..Between::new(computer.engine())
    };
    let done = ran(&computer, &server, "cat >given; touch ended", &b"all"[..]).await;
    let why = done.expect_err("lacks");
    assert!(why.contains("its input broke off"), "{why}");
    assert!(!computer.is_there("ended"));
}

#[tokio::test]
async fn a_command_that_had_all_of_its_input_is_not_ended_after_a_restart() {
    for ends_before in [false, true] {
        let computer = Computer::new(|_| {});
        let engine = computer.engine();
        let mut wants =
            request("cat >got; touch all; while [ ! -e go ]; do sleep 0.1; done; exit 3");
        wants.input = true;
        started(&engine, &wants).await;
        let input = InputRequest {
            id: wants.id.clone(),
            at: 0,
            bytes: b"all of it".to_vec(),
            end: true,
        };
        Arc::clone(&engine).give_input(input).await.expect("taken");
        let held = engine.held(&wants.id).expect("known");
        is_so(&held, |now| now.kept.fed == Fed::All).await;
        computer.appears("all").await;
        // The server is killed before it could write that down.
        held.now().kept.fed = Fed::Some;
        held.write().expect("written");
        dies(&engine).await;
        if ends_before {
            computer.fleet.write("web", "go", "");
            let runs = computer.fleet.home("web").join(".local/state/bcode/runs");
            let status = runs.join(&wants.id).join("status");
            let until = Instant::now() + Duration::from_secs(20);
            while !status.exists() {
                assert!(Instant::now() < until, "it does not end");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        let next = computer.engine();
        let held = next.held(&wants.id).expect("known");
        is_so(&held, |now| now.kept.fed == Fed::All).await;
        computer.fleet.write("web", "go", "");
        let (run, _) = followed(&next, &wants.id, [0; 2]).await;
        assert_eq!((run.exit_code, run.stop), (Some(3), None));
    }
}

#[tokio::test]
async fn a_command_that_ended_before_its_input_is_read_again_at_once() {
    let computer = Computer::new(|_| {});
    let engine = computer.engine();
    let mut wants = request("read -r line; echo \"got $line\"; exit 3");
    wants.input = true;
    started(&engine, &wants).await;
    let line = InputRequest {
        id: wants.id.clone(),
        at: 0,
        bytes: b"some\n".to_vec(),
        end: false,
    };
    Arc::clone(&engine).give_input(line).await.expect("taken");
    assert_eq!(told_over(&engine, &wants.id).await.exit_code, Some(3));

    // Nobody can tell the next server whether there was more, and it does not matter any more.
    let next = computer.restarts(engine).await;
    let held = next.held(&wants.id).expect("known");
    held.now().kept.fed = Fed::Some;
    let read = async {
        for from in [4, 0] {
            let (_, printed) = followed(&next, &wants.id, [from, 0]).await;
            assert_eq!(
                printed[0],
                b"got some\n"[usize::try_from(from).expect("small")..]
            );
            // By then, the machine has told its end too.
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    };
    let read = tokio::time::timeout(Duration::from_secs(30), read).await;
    read.expect("in time");
}

#[tokio::test]
async fn a_command_that_takes_no_more_input_goes_on_without_a_server() {
    let computer = Computer::new(|_| {});
    let engine = computer.engine();
    let command = "read -r line; exec </dev/null; touch \"$line\"; \
                   while [ ! -e go ]; do sleep 0.1; done; exit 3";
    let mut wants = request(command);
    wants.input = true;
    started(&engine, &wants).await;
    let line = InputRequest {
        id: wants.id.clone(),
        at: 0,
        bytes: b"some\n".to_vec(),
        end: false,
    };
    Arc::clone(&engine).give_input(line).await.expect("taken");
    computer.appears("some").await;
    let next = computer.restarts(engine).await;
    let held = next.held(&wants.id).expect("known");
    is_so(&held, |now| {
        now.kept.fed == Fed::All || now.kept.run.stop.is_some()
    })
    .await;
    computer.fleet.write("web", "go", "");
    let (run, _) = followed(&next, &wants.id, [0; 2]).await;
    assert_eq!((run.exit_code, run.stop), (Some(3), None));
}

fn probing_computer() -> Computer {
    Computer::new(|fleet| {
        fleet.fake = fleet
            .fake
            .clone()
            .offering(&[bcode_machine_models::Ability::SetupDiskProbe]);
    })
}

#[tokio::test]
async fn probe_connection_loss_honours_wait_and_cancellation() {
    let computer = probing_computer();
    let engine = computer.engine();
    // The channel answers reach, then the fake login drops that channel mid-probe.
    computer.fleet.write(
        "web",
        ".profile",
        "echo partial; kill -TERM $PPID; exit 255\n",
    );
    let mut once = request("touch once");
    once.wait_seconds = Some(0);
    started(&engine, &once).await;
    let run = told_over(&engine, &once.id).await;
    assert_eq!(run.state, RunState::NotStarted);
    assert!(run.unreachable && run.detail.unwrap().contains("space probe unavailable"));
    for cancel in [true, false] {
        let waits = request("echo once >> dispatched");
        started(&engine, &waits).await;
        let held = engine.held(&waits.id).unwrap();
        is_so(&held, |now| now.kept.run.detail.is_some()).await;
        assert_eq!(held.now().kept.run.state, RunState::Waiting);
        assert!(!computer.is_there("dispatched"));
        if cancel {
            engine.cancel(&waits.id).unwrap();
            assert_eq!(
                told_over(&engine, &waits.id).await.stop,
                Some(RunStop::Cancelled)
            );
        } else {
            computer.fleet.write("web", ".profile", "");
            assert_eq!(told_over(&engine, &waits.id).await.exit_code, Some(0));
        }
    }
    assert!(!computer.is_there("once"));
    assert_eq!(
        std::fs::read_to_string(computer.fleet.home("web").join("dispatched")).unwrap(),
        "once\n"
    );
}

#[tokio::test]
async fn probe_distinguishes_arrival_pressure_from_persistent_full_disk() {
    let computer = probing_computer();
    let engine = computer.engine();
    computer.fleet.program(
        "web",
        "df",
        "#!/bin/sh\necho 'disk 102400 102400 0 100% /'\n",
    );
    let blocked = request("touch blocked");
    started(&engine, &blocked).await;
    let run = told_over(&engine, &blocked.id).await;
    assert_eq!(run.state, RunState::NotStarted);
    assert!(!run.unreachable && run.detail.unwrap().contains("no space left"));
    assert!(!computer.is_there("blocked"));
    let state = computer.fleet.home("web").join(".local/state/bcode");
    let arriving = std::fs::File::create(state.join("arriving")).unwrap();
    arriving.lock().unwrap();
    let waits = request("touch waited");
    started(&engine, &waits).await;
    let held = engine.held(&waits.id).unwrap();
    is_so(&held, |now| now.kept.run.detail.is_some()).await;
    assert_eq!(held.now().kept.run.state, RunState::Waiting);
    assert!(!held.now().is_unreachable);
    assert!(!computer.is_there("waited"));
    std::fs::remove_file(computer.fleet.home("web").join("bin/df")).unwrap();
    assert_eq!(told_over(&engine, &waits.id).await.exit_code, Some(0));
    assert!(computer.is_there("waited"));
    drop(arriving);
}

async fn attached_command(client: &Computer, server: &Direct, command: &str) -> Result<u8, String> {
    let providers = client.fakes.providers();
    let provider = providers.all().await[0];
    let machine = &client.fleet.fake.machines[0];
    let shown = Shown::to(std::io::sink(), std::io::sink());
    run(
        Some(server),
        provider,
        machine,
        command,
        std::io::empty(),
        shown,
    )
    .await
}

#[tokio::test]
async fn attached_probe_failure_cannot_fall_back_but_interactive_sign_in_can() {
    // Different homes make an unintended client-side dispatch visible even if
    // the client's own probe would succeed.
    let client = probing_computer();
    let computer = probing_computer();
    let server = Direct(computer.engine());
    let full = "#!/bin/sh\necho 'disk 102400 102400 0 100% /'\n";
    computer.fleet.program("web", "df", full);
    let why = attached_command(&client, &server, "touch blocked")
        .await
        .unwrap_err();
    assert!(why.contains("no space left"), "{why}");
    assert!(!client.is_there("blocked") && !computer.is_there("blocked"));
    assert!(server.0.runs().is_empty());

    // The server cannot reach this machine without the user. The fallback
    // still has to check the disk before starting anything.
    computer.fleet.write("web", "unreachable", "");
    client.fleet.program("web", "df", full);
    let why = attached_command(&client, &server, "touch unsafe")
        .await
        .unwrap_err();
    assert!(why.contains("no space left"), "{why}");
    assert!(!client.is_there("unsafe"));
    std::fs::remove_file(client.fleet.home("web").join("bin/df")).unwrap();
    assert_eq!(
        attached_command(&client, &server, "touch signed_in").await,
        Ok(0)
    );
    assert!(client.is_there("signed_in"));
}

#[tokio::test]
async fn attached_probe_waits_for_arrival_and_can_be_cancelled_on_disconnect() {
    let client = probing_computer();
    let computer = probing_computer();
    let server = Direct(computer.engine());
    let home = computer.fleet.home("web");
    let state = home.join(".local/state/bcode");
    std::fs::create_dir_all(&state).unwrap();
    let arriving = std::fs::File::create(state.join("arriving")).unwrap();
    arriving.lock().unwrap();
    computer.fleet.program(
        "web",
        "df",
        "#!/bin/sh\necho 'disk 102400 102400 0 100% /'\n",
    );
    let waiting = async || {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let held = server.0.runs().values().next().cloned();
                if let Some(held) = held {
                    let now = held.now();
                    if now.kept.run.state == RunState::Waiting && now.kept.run.detail.is_some() {
                        return now.kept.run.id.clone();
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("waiting for readiness")
    };
    let recover = async {
        waiting().await;
        assert!(!client.is_there("ran") && !computer.is_there("ran"));
        std::fs::remove_file(home.join("bin/df")).unwrap();
        drop(arriving);
    };
    let command = attached_command(&client, &server, "echo once >> ran");
    let (result, ()) = tokio::join!(command, recover);
    assert_eq!(result, Ok(0));
    assert_eq!(std::fs::read_to_string(home.join("ran")).unwrap(), "once\n");
    assert!(!client.is_there("ran"));
    computer.fleet.write(
        "web",
        ".profile",
        "echo partial; kill -TERM $PPID; exit 255\n",
    );
    let cancel = async {
        let id = waiting().await;
        server.0.cancel(&id).unwrap();
    };
    let command = attached_command(&client, &server, "touch cancelled");
    let (result, ()) = tokio::join!(command, cancel);
    assert!(result.unwrap_err().contains("cancelled"));
    assert!(!client.is_there("cancelled") && !computer.is_there("cancelled"));
    assert!(server.0.runs().is_empty());
}

#[tokio::test]
async fn attached_probe_blocks_incomplete_setup() {
    use crate::record::{self, Record, Setup};

    let computer = probing_computer();
    let server = Direct(computer.engine());
    let providers = computer.fakes.providers();
    let provider = providers.all().await[0];
    let machine = &computer.fleet.fake.machines[0];
    let record = Record {
        setup: Some(Box::new(Setup {
            before_settings: true,
            ..Setup::default()
        })),
        ..Record::default()
    };
    record::save(provider, machine, &record).unwrap();
    let why = attached_command(&computer, &server, "touch premature")
        .await
        .unwrap_err();
    assert!(why.contains("setup pending"), "{why}");
    assert!(!computer.is_there("premature"));
    assert!(server.0.runs().is_empty());
}

#[tokio::test]
async fn lost_start_reply_follows_the_existing_command_even_on_a_full_disk() {
    let computer = probing_computer();
    let server = Between {
        start_reply: StartReply::Lost,
        ..Between::new(computer.engine())
    };
    computer.fleet.program(
        "web",
        "df",
        r#"#!/bin/sh
if test -e "$HOME/ran"; then
    touch "$HOME/probed-again"
    echo 'disk 102400 102400 0 100% /'
else
    echo 'disk 102400 1024 101376 1% /'
fi
"#,
    );
    let result = ran(
        &computer,
        &server,
        "echo once >> ran; exit 7",
        std::io::empty(),
    )
    .await;
    assert_eq!(result, Ok(7));
    assert!(!computer.is_there("probed-again"));
    assert_eq!(
        std::fs::read_to_string(computer.fleet.home("web").join("ran")).unwrap(),
        "once\n"
    );
}

/// The first lookup finds no run. The lost request gets through during the
/// client's probe, which either disconnects or is interrupted.
async fn delayed_start(interrupt: bool) {
    let computer = probing_computer();
    let server = Between {
        start_reply: StartReply::Delayed(Box::default()),
        ..Between::new(computer.engine())
    };
    let home = computer.fleet.home("web");
    std::fs::create_dir_all(home.join(".local/state/bcode/runs")).unwrap();
    computer.fleet.write(
        "web",
        ".profile",
        r#"
if mkdir "$HOME/probing" 2>/dev/null; then
    for i in $(seq 1 150); do
        test ! -e "$HOME/disconnect" || { echo partial; kill -TERM "$PPID"; exit 255; }
        sleep 0.05
    done
fi
"#,
    );
    let late = async {
        computer.appears("probing").await;
        let StartReply::Delayed(saved) = &server.start_reply else {
            unreachable!()
        };
        let mut request = saved.get().unwrap().clone();
        request.wait_ms = 0;
        started(&server.to.0, &request).await;
        computer.appears("ran").await;
        if !interrupt {
            computer.fleet.write("web", "disconnect", "");
        }
        told_over(&server.to.0, &request.id).await
    };
    let stop = || async {
        if !interrupt {
            std::future::pending::<()>().await;
        }
        computer.appears("ran").await;
        130
    };
    let providers = computer.fakes.providers();
    let provider = providers.all().await[0];
    let machine = &computer.fleet.fake.machines[0];
    let command = if interrupt {
        "echo once >> ran; sleep 45; touch escaped"
    } else {
        "echo once >> ran; exit 7"
    };
    let shown = Shown::to(std::io::sink(), std::io::sink());
    let client = run_with_interrupt(
        Some(&server),
        provider,
        machine,
        command,
        std::io::empty(),
        shown,
        stop,
    );
    let (result, seen) = tokio::join!(client, late);
    if interrupt {
        assert_eq!(result, Ok(130));
        assert_eq!(seen.stop, Some(RunStop::Cancelled));
        assert!(!computer.is_there("escaped"));
    } else {
        assert_eq!(result, Ok(7));
        assert_eq!(seen.exit_code, Some(7));
    }
    assert_eq!(std::fs::read_to_string(home.join("ran")).unwrap(), "once\n");
}

#[tokio::test]
async fn lost_start_reply_rechecks_the_id_after_a_probe_disconnect() {
    delayed_start(false).await;
}

#[tokio::test]
async fn lost_start_reply_interrupt_during_probe_cancels_the_original_command() {
    delayed_start(true).await;
}

#[tokio::test]
async fn lost_start_reply_without_a_lookup_warns_against_replay() {
    let client = probing_computer();
    let computer = probing_computer();
    let server = Between {
        start_reply: StartReply::Lost,
        ..Between::new(computer.engine())
    };
    client.fleet.write("web", "unreachable", "");
    let result = ran(&client, &server, "echo once >> ran", std::io::empty()).await;
    let why = result.unwrap_err();
    assert!(
        why.contains("may still be running") && why.contains("Do not start it again"),
        "{why}"
    );
    let id = server.to.0.runs().keys().next().unwrap().clone();
    assert!(why.contains(&super::super::listed::does("read", &id)));
    assert!(!client.is_there("ran"));
    assert_eq!(
        std::fs::read_to_string(computer.fleet.home("web").join("ran")).unwrap(),
        "once\n"
    );
}

#[tokio::test]
async fn losing_the_server_while_waiting_reports_the_last_known_state() {
    let computer = probing_computer();
    let server = Between {
        start_reply: StartReply::LoseFollow,
        ..Between::new(computer.engine())
    };
    computer.fleet.write("web", ".profile", "exit 255\n");
    let why = ran(&computer, &server, "touch premature", std::io::empty())
        .await
        .unwrap_err();
    assert!(
        why.contains("still waiting when last seen") && why.contains("runs end"),
        "{why}"
    );
    assert!(!computer.is_there("premature"));
    let id = server.to.0.runs().keys().next().unwrap().clone();
    server.to.0.cancel(&id).unwrap();
    assert_eq!(
        told_over(&server.to.0, &id).await.stop,
        Some(RunStop::Cancelled)
    );
}

#[tokio::test]
async fn a_failed_server_record_still_allows_a_checked_direct_start() {
    let client = probing_computer();
    let computer = probing_computer();
    let server = Direct(computer.engine());
    computer.fleet.program(
        "web",
        "df",
        r#"#!/bin/sh
touch "$HOME/probing"
for i in $(seq 1 100); do test ! -e "$HOME/go" || break; sleep 0.05; done
echo 'disk 102400 1024 101376 1% /'
"#,
    );
    let fill = async {
        computer.appears("probing").await;
        computer.has_room(false);
        computer.fleet.write("web", "go", "");
    };
    let command = attached_command(&client, &server, "touch ran");
    let (result, ()) = tokio::join!(command, fill);
    computer.has_room(true);
    assert_eq!(result, Ok(0));
    assert!(client.is_there("ran") && !computer.is_there("ran"));
}

#[derive(Clone, Copy)]
enum Exit {
    Interrupt,
    Input,
    Output,
}

/// Hold the server's first probe while the direct client gets through.
async fn late_server(exit: Exit) {
    use std::{io::Write as _, os::unix::net::UnixStream};
    let computer = probing_computer();
    let home = computer.fleet.home("web");
    let server = Between {
        start_reply: StartReply::Held(home.join("probing")),
        ..Between::new(computer.engine())
    };
    computer.fleet.program(
        "web",
        "df",
        r#"#!/bin/sh
if mkdir "$HOME/probing" 2>/dev/null; then
    for i in $(seq 1 180); do test ! -e "$HOME/release" || break; sleep 0.05; done
fi
echo 'disk 102400 1024 101376 1% /'
"#,
    );
    let (input, send) = UnixStream::pair().unwrap();
    let shown = if matches!(exit, Exit::Output) {
        Shown::to(Closed, std::io::sink())
    } else {
        Shown::to(std::io::sink(), std::io::sink())
    };
    let providers = computer.fakes.providers();
    let provider = providers.all().await[0];
    let machine = &computer.fleet.fake.machines[0];
    let stop = || async {
        computer.appears("ran").await;
        match exit {
            Exit::Interrupt => return 130,
            Exit::Input => {
                // Another feeder already sent a prefix. Never replay that input.
                let id = server.to.0.runs().keys().next().unwrap().clone();
                computer
                    .fleet
                    .write("web", &format!(".local/state/bcode/runs/{id}/in.begun"), "");
                (&send).write_all(b"more").unwrap();
            }
            Exit::Output => {}
        }
        std::future::pending().await
    };
    let client = run_with_interrupt(
        Some(&server),
        provider,
        machine,
        // No second write to reveal that the reader disappeared.
        "echo once >> ran; echo hello; sleep 20; touch escaped",
        input,
        shown,
        stop,
    );
    let result = tokio::time::timeout(Duration::from_secs(15), client)
        .await
        .unwrap();
    computer.fleet.write("web", "release", "");
    let id = server.to.0.runs().keys().next().unwrap().clone();
    let seen = told_over(&server.to.0, &id).await;
    assert_eq!(seen.stop, Some(RunStop::Cancelled));
    match exit {
        Exit::Interrupt => assert_eq!(result, Ok(130)),
        Exit::Input => {
            let why = result.unwrap_err();
            assert!(
                why.contains("input broke off") && !why.contains("may still"),
                "{why}"
            );
        }
        Exit::Output => assert_eq!(result, Ok(super::super::UNREAD)),
    }
    let directory = home.join(".local/state/bcode/runs").join(&id);
    assert!(directory.join("cancelled").exists());
    computer
        .appears(&format!(".local/state/bcode/runs/{id}/status"))
        .await;
    // Even a begin already in flight when the server heard cancellation
    // must see the old record and return the original exit status.
    let there = There {
        provider,
        machine,
        id: &id,
    };
    let begins = Begins {
        command: "echo twice >> ran; touch escaped".into(),
        ..Begins::default()
    };
    let (begin, bytes) = begins.told(&id);
    let mut channel = there.channel().await.unwrap();
    let script = super::super::script(&format!("{begin}follow_run {id} 0 0"));
    let (_, reply) = channel.run(&script, bytes.as_bytes()).await.unwrap();
    assert!(String::from_utf8_lossy(&reply).contains("status "));
    assert_eq!(std::fs::read_to_string(home.join("ran")).unwrap(), "once\n");
    assert!(!home.join("escaped").exists());
}

#[tokio::test]
async fn lost_start_reply_interrupt_while_following_keeps_the_id() {
    late_server(Exit::Interrupt).await;
}

#[tokio::test]
async fn lost_start_reply_broken_input_cancels_both_owners() {
    late_server(Exit::Input).await;
}

#[tokio::test]
async fn lost_start_reply_closed_reader_cancels_both_owners() {
    late_server(Exit::Output).await;
}

/// Only the leader of our isolated test group may signal that group.
fn interrupt_fixture() {
    use std::os::unix::process::CommandExt as _;
    let pid = std::process::id().to_string();
    let group = std::process::Command::new("ps")
        .args(["-o", "pgid=", "-p", &pid])
        .output()
        .unwrap();
    assert!(group.status.success());
    assert_eq!(String::from_utf8(group.stdout).unwrap().trim(), pid);
    let sent = std::process::Command::new("kill")
        .process_group(0)
        .args(["-INT", "--", &format!("-{pid}")])
        .status()
        .unwrap();
    assert!(sent.success());
}

async fn interrupt_probe(stall: bool) {
    let computer = probing_computer();
    let server = Between {
        start_reply: if stall {
            StartReply::StallCancel(tokio::sync::Notify::new())
        } else {
            StartReply::Delayed(Box::default())
        },
        ..Between::new(computer.engine())
    };
    computer
        .fleet
        .write("web", ".profile", "touch probing; sleep 8\n");
    let providers = computer.fakes.providers();
    let provider = providers.all().await[0];
    let machine = &computer.fleet.fake.machines[0];
    let signals = async {
        computer.appears("probing").await;
        // Every pooled connection is dead. A second take from the pool
        // would fail just like the first.
        for _ in 0..2 {
            let dead = provider
                .channels
                .open(&bcode_machine_models::MachineCommand {
                    program: "sh".into(),
                    args: vec!["-c".into(), "exit 255".into()],
                })
                .unwrap();
            provider.channels.put(&machine.id, dead);
        }
        interrupt_fixture();
        if let StartReply::StallCancel(entered) = &server.start_reply {
            entered.notified().await;
            interrupt_fixture();
        }
    };
    let shown = Shown::to(std::io::sink(), std::io::sink());
    let client = run(
        Some(&server),
        provider,
        machine,
        "touch escaped",
        std::io::empty(),
        shown,
    );
    let (result, ()) = tokio::join!(client, signals);
    assert_eq!(result, Ok(130));
    if let StartReply::Delayed(saved) = &server.start_reply {
        let mut request = saved.get().unwrap().clone();
        let status = format!(".local/state/bcode/runs/{}/status", request.id);
        assert!(computer.is_there(&status));
        computer.fleet.write("web", ".profile", "");
        request.wait_ms = 0;
        started(&server.to.0, &request).await;
        let seen = told_over(&server.to.0, &request.id).await;
        assert_eq!(seen.exit_code, Some(143));
        assert!(!computer.is_there("escaped"));
    }
}

async fn interrupt_wait_transition() {
    let computer = probing_computer();
    let server = Between {
        start_reply: StartReply::StallForget(tokio::sync::Notify::new()),
        ..Between::new(computer.engine())
    };
    computer.fleet.write("web", ".profile", "exit 255\n");
    let signal = async {
        let StartReply::StallForget(entered) = &server.start_reply else {
            unreachable!()
        };
        entered.notified().await;
        interrupt_fixture();
    };
    let client = ran(&computer, &server, "touch escaped", std::io::empty());
    let (result, ()) = tokio::join!(client, signal);
    assert_eq!(result, Ok(130));
    assert_eq!(server.to.0.runs().len(), 1);
    assert!(!computer.is_there("escaped"));
}

#[tokio::test]
async fn lost_start_reply_terminal_signals() {
    use std::os::unix::process::CommandExt as _;
    const CHILD: &str = "BCODE_TEST_ATTACHED_SIGNALS";
    if let Ok(case) = std::env::var(CHILD) {
        let fixture = async {
            match case.as_str() {
                "wait" => interrupt_wait_transition().await,
                "probe" => interrupt_probe(false).await,
                "second" => interrupt_probe(true).await,
                _ => unreachable!(),
            }
        };
        tokio::time::timeout(Duration::from_secs(20), fixture)
            .await
            .unwrap();
        eprintln!("finished isolated {case}");
        return;
    }
    let name = std::thread::current();
    for case in ["wait", "probe", "second"] {
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .process_group(0)
            .args(["--exact", name.name().unwrap(), "--nocapture"])
            .env(CHILD, case)
            .output()
            .unwrap();
        let errors = String::from_utf8_lossy(&child.stderr);
        assert!(
            child.status.success() && errors.contains(&format!("finished isolated {case}")),
            "{case}: {errors}"
        );
        if case != "wait" {
            assert!(
                errors.contains("ending the command on the server and machine"),
                "{errors}"
            );
            assert!(
                errors.contains("may still be running") && errors.contains("runs end"),
                "{errors}"
            );
        }
    }
}

#[tokio::test]
async fn lost_start_reply_known_exit_with_missing_output_is_terminal() {
    let computer = probing_computer();
    let server = Between {
        start_reply: StartReply::Lost,
        ..Between::new(computer.engine())
    };
    // Model the machine recording bytes lost to a full disk.
    let command =
        r#"for dir in "$HOME"/.local/state/bcode/runs/*; do ln -s 3 "$dir/o.lost"; done; exit 7"#;
    let why = ran(&computer, &server, command, std::io::empty())
        .await
        .unwrap_err();
    assert!(
        why.contains("ended with status 7") && !why.contains("may still be running"),
        "{why}"
    );
    let id = server.to.0.runs().keys().next().unwrap().clone();
    assert!(!computer.is_there(&format!(".local/state/bcode/runs/{id}/cancelled")));
}

/// The immediate request loses its probe. Its unlimited replacement is
/// still probing when the direct connection breaks before delivering input.
#[tokio::test]
async fn lost_start_reply_stopped_before_dispatch_cancels_the_waiting_server() {
    for reachable in [true, false] {
        let computer = Computer::new(|fleet| {
            fleet.fake = fleet
                .fake
                .clone()
                .offering(&[bcode_machine_models::Ability::SetupDiskProbe]);
            first(fleet, r#"export PATH="$HOME/bin:$PATH""#);
        });
        let home = computer.fleet.home("web");
        let server = Between {
            start_reply: StartReply::LoseWaiting(home.join("waiting")),
            ..Between::new(computer.engine())
        };
        computer.fleet.write(
            "web",
            ".profile",
            r#"
export PATH="$HOME/bin:$PATH"
if mkdir initial 2>/dev/null; then exit 255; fi
if mkdir waiting 2>/dev/null; then
    for i in $(seq 1 180); do test ! -e recovered || break; sleep 0.05; done
fi
"#,
        );
        computer.fleet.program(
            "web",
            "df",
            r#"#!/bin/sh
touch "$HOME/ready"
echo 'disk 102400 1024 101376 1% /'
"#,
        );
        // Drop the command payload after a successful direct probe. The
        // receiving shell cannot create a run without a complete payload.
        computer.fleet.program(
            "web",
            "base64",
            r#"#!/bin/sh
if test -e "$HOME/ready" && mkdir "$HOME/dropped" 2>/dev/null; then
    for i in $(seq 1 150); do test ! -e "$HOME/off" || break; sleep 0.05; done
    exit 255
fi
command -p base64 "$@"
"#,
        );
        let stop = async {
            computer.appears("dropped").await;
            let held = server.to.0.runs().values().next().unwrap().clone();
            assert_eq!(held.now().kept.request.wait_seconds, None);
            assert!(!held.now().kept.may_run);
            assert!(
                !home
                    .join(".local/state/bcode/runs")
                    .join(held.id())
                    .exists()
            );
            computer.fakes.set("web", MachineState::Stopped);
            if !reachable {
                computer.fleet.write("web", "unreachable", "");
            }
            computer.fleet.write("web", "off", "");
        };
        let client = ran(
            &computer,
            &server,
            "echo ran >> executions",
            std::io::empty(),
        );
        let (result, ()) = tokio::join!(client, stop);
        let why = result.unwrap_err();
        assert!(
            why.contains("web is stopped") && !why.contains("which ended"),
            "{why}"
        );
        assert_eq!(why.contains("may still be running"), !reachable, "{why}");
        let id = server.to.0.runs().keys().next().unwrap().clone();
        let status = home
            .join(".local/state/bcode/runs")
            .join(&id)
            .join("status");
        if reachable {
            assert_eq!(std::fs::read_to_string(status).unwrap().trim(), "143");
        } else {
            assert!(
                why.contains(&super::super::listed::does("end", &id)),
                "{why}"
            );
            std::fs::remove_file(home.join("unreachable")).unwrap();
        }
        computer.fakes.set("web", MachineState::Running);
        computer.fleet.write("web", "recovered", "");
        let seen = told_over(&server.to.0, &id).await;
        assert_eq!(seen.stop, Some(RunStop::Cancelled));
        assert_eq!(seen.state, RunState::NotStarted);
        assert!(!computer.is_there("executions"));
    }
}

/// Deliver the original interrupt only after the probe error has won the
/// first select. The in-flight cancellation must finish without a second call.
#[tokio::test]
async fn lost_start_reply_interrupt_delivered_during_probe_failure_returns_130() {
    let computer = probing_computer();
    let server = Between {
        start_reply: StartReply::RaceCancel {
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        },
        ..Between::new(computer.engine())
    };
    computer.fleet.write("web", ".profile", "exit 255\n");
    let providers = computer.fakes.providers();
    let provider = providers.all().await[0];
    let machine = &computer.fleet.fake.machines[0];
    let signal = || async {
        let StartReply::RaceCancel { entered, release } = &server.start_reply else {
            unreachable!()
        };
        entered.notified().await;
        release.notify_one();
        130
    };
    let client = run_with_interrupt(
        Some(&server),
        provider,
        machine,
        "touch escaped",
        std::io::empty(),
        Shown::to(std::io::sink(), std::io::sink()),
        signal,
    );
    let result = tokio::time::timeout(Duration::from_secs(15), client)
        .await
        .unwrap();
    assert_eq!(result, Ok(130));
    let runs = computer.fleet.home("web").join(".local/state/bcode/runs");
    let record = std::fs::read_dir(runs)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert_eq!(
        std::fs::read_to_string(record.join("status"))
            .unwrap()
            .trim(),
        "143"
    );
    assert!(!computer.is_there("escaped"));
}

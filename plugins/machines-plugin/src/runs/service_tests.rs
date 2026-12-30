use super::{
    super::{
        Shown,
        attached::{Server, run},
        folders,
    },
    *,
};
use crate::{find::tests::Fakes, fleet::Fleet};
use bcode_machine_models::folders::{
    BringRequest, Brought, ChangedFiles, FolderState, TakeRequest,
};
use bcode_plugin_sdk::ServiceError;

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
        code: "failed".to_owned(),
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
        };
        let followed = Arc::clone(engine).follow(request).await.expect("followed");
        let news = followed.runs.into_iter().next().expect("news");
        if is_over(news.run.state) && news.out.is_none() && news.err.is_none() {
            return (news.run, printed);
        }
        for (of, part) in [news.out, news.err].into_iter().enumerate() {
            if let Some(part) = part {
                assert_eq!(part.at, has[of]);
                has[of] += part.bytes.len() as u64;
                printed[of].extend(part.bytes);
            }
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
    let kept = std::fs::read_to_string(engine.directory.join(format!("{}.json", wants.id)));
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
    held.until(|now| {
        if now.kept.run.state == RunState::Running {
            Ok(())
        } else {
            Err(None)
        }
    })
    .await;
    // It ends while there is no server.
    let next = computer.engine();
    computer.fleet.write("web", "go", "");
    Arc::clone(&next).resume().await;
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
    assert!(run.detail.expect("why").contains("cannot be reached"));

    let cancelled = request("touch cancelled");
    started(&engine, &cancelled).await;
    engine.cancel(&cancelled.id).expect("cancelled");
    let run = told_over(&engine, &cancelled.id).await;
    assert_eq!(
        (run.state, run.stop),
        (RunState::NotStarted, Some(RunStop::Cancelled))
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

    let mut quiet = request("cat; touch all");
    quiet.input = true;
    started(&engine, &quiet).await;
    let held = engine.held(&quiet.id).expect("known");
    held.until(|now| {
        if now.kept.run.state == RunState::Running {
            Ok(())
        } else {
            Err(None)
        }
    })
    .await;
    let next = computer.engine();
    Arc::clone(&next).resume().await;
    // The next server cannot give the rest.
    let run = told_over(&next, &quiet.id).await;
    assert_eq!(run.stop, Some(RunStop::InputLost));
}

#[tokio::test]
async fn a_machine_that_sleeps_is_left_alone() {
    let computer = Computer::new(|fleet| fleet.fake.asleep = vec!["other"]);
    let engine = computer.engine();
    let wants = request("touch began; sleep 1; echo done");
    started(&engine, &wants).await;
    computer.appears("began").await;
    let held = engine.held(&wants.id).expect("known");
    held.until(|now| {
        if now.kept.run.state == RunState::Running {
            Ok(())
        } else {
            Err(None)
        }
    })
    .await;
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

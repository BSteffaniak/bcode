//! A command on a machine with the input and output of this process. Bcode's server has it, so that it is
//! known there. This process does the same itself where that server is of an earlier version, cannot reach
//! the machine without the user, or is gone.
use super::{
    Begins, CANCEL_LIMIT, FIRST_TRIES, Failed, Hears, Input, Part, Run, Shown, Stream, There,
    UNREAD, is_cut, owned::is_over, pause, service::RUN_ELSEWHERE,
};
use crate::{
    PLUGIN_ID,
    cli::{printable, until_its_end},
    config::{Changes, RunConfig, Unreachable},
    placement::going::For,
    providers::{Host, Provider, call},
    rest,
};
use bcode_machine_models::{
    Machine,
    folders::{
        BringRequest, Brought, ChangedFiles, ChangesRequest, FolderState, TakeRequest,
        client as folders,
    },
    runs::{
        FollowRequest, InputRequest, InputTaken, Run as Seen, RunFolder, RunId, RunNews,
        RunPosition, RunRequest, RunState, RunStop, client as api,
    },
};
use bcode_plugin_sdk::{ServiceError, is_unsupported_service_code};
use futures_util::future::BoxFuture;
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Mutex, OnceLock, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{io::AsyncWriteExt as _, sync::watch};

/// How often the server hears that there is no input for now.
const NO_INPUT: Duration = Duration::from_secs(20);
/// How often a server that does not answer is asked when nobody else can do its work, which takes about ten
/// minutes.
const PATIENT_TRIES: u32 = 24;
/// How long to wait for news in one call.
const WAIT_MS: u32 = 10_000;
/// How long to wait for output of a command that is over, which only its machine has.
const REST_LIMIT: Duration = Duration::from_mins(10);
const ELSEWHERE: &str = "another running version of Bcode's server has the command";

/// Returns when somebody wants this to end, with the exit status for that.
async fn stopped() -> u8 {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut ends) = signal(SignalKind::terminate()) {
            return tokio::select! {
                _ = tokio::signal::ctrl_c() => 130,
                _ = ends.recv() => 143,
            };
        }
    }
    let _ = tokio::signal::ctrl_c().await;
    130
}

type Answer<'a, T> = BoxFuture<'a, Result<T, ServiceError>>;

/// Who has the commands of this computer.
pub(super) trait Server: Sync {
    fn start(&self, request: RunRequest) -> Answer<'_, RunNews>;
    fn follow(&self, request: FollowRequest) -> Answer<'_, Vec<RunNews>>;
    fn give_input(&self, request: InputRequest) -> Answer<'_, InputTaken>;
    fn cancel(&self, id: &str) -> Answer<'_, ()>;
    fn forget(&self, id: &str) -> Answer<'_, ()>;
    fn take(&self, request: TakeRequest) -> Answer<'_, FolderState>;
    fn changes(&self, id: &str) -> Answer<'_, ChangedFiles>;
    fn bring(&self, request: BringRequest) -> Answer<'_, Brought>;
}

impl<H: Host> Server for H {
    fn start(&self, request: RunRequest) -> Answer<'_, RunNews> {
        let request = api::StartRequest { request };
        Box::pin(async move { call::<api::StartEndpoint>(self, PLUGIN_ID, &request).await })
    }

    fn follow(&self, request: FollowRequest) -> Answer<'_, Vec<RunNews>> {
        let request = api::FollowRequest { request };
        Box::pin(async move {
            let followed = call::<api::FollowEndpoint>(self, PLUGIN_ID, &request).await?;
            Ok(followed.runs)
        })
    }

    fn give_input(&self, request: InputRequest) -> Answer<'_, InputTaken> {
        let request = api::GiveInputRequest { request };
        Box::pin(async move { call::<api::GiveInputEndpoint>(self, PLUGIN_ID, &request).await })
    }

    fn cancel(&self, id: &str) -> Answer<'_, ()> {
        let request = RunId { id: id.to_owned() };
        let request = api::CancelRequest { request };
        Box::pin(async move {
            let run = call::<api::CancelEndpoint>(self, PLUGIN_ID, &request).await;
            run.map(drop)
        })
    }

    fn forget(&self, id: &str) -> Answer<'_, ()> {
        let request = RunId { id: id.to_owned() };
        let request = api::ForgetRequest { request };
        Box::pin(async move { call::<api::ForgetEndpoint>(self, PLUGIN_ID, &request).await })
    }

    fn take(&self, request: TakeRequest) -> Answer<'_, FolderState> {
        let request = folders::TakeRequest { request };
        Box::pin(async move { call::<folders::TakeEndpoint>(self, PLUGIN_ID, &request).await })
    }

    fn changes(&self, id: &str) -> Answer<'_, ChangedFiles> {
        let request = ChangesRequest { run: id.to_owned() };
        let request = folders::ChangesRequest { request };
        Box::pin(async move { call::<folders::ChangesEndpoint>(self, PLUGIN_ID, &request).await })
    }

    fn bring(&self, request: BringRequest) -> Answer<'_, Brought> {
        let request = folders::BringRequest { request };
        Box::pin(async move { call::<folders::BringEndpoint>(self, PLUGIN_ID, &request).await })
    }
}

/// Tells the user what is of interest.
struct Tells<'a>(&'a str);

impl Hears for Tells<'_> {
    fn note(&self, text: &str) {
        eprintln!("{}: {text}", self.0);
    }
}

/// How following a command ended without its exit status.
#[derive(Debug, Eq, PartialEq)]
enum Ended {
    Failed(String),
    /// Somebody stopped it, which gives this exit status.
    Stopped(u8),
    /// It certainly did not begin, and never will.
    NotStarted {
        why: String,
        /// Only because its machine could not be reached.
        unreachable: bool,
        /// Somebody wanted that.
        stopped: bool,
    },
    /// The server refused to have it, so that it certainly did not begin.
    Refused(String),
    /// Nobody can tell whether the server has it.
    Unanswered(String),
    /// The server does not answer any more. This much was shown.
    Away([u64; 2]),
    /// Another server of this computer has it. This much was shown, unless that was so from the beginning.
    Elsewhere(Option<[u64; 2]>),
}

impl Ended {
    /// What became of the server that does not see to the command any more.
    const fn server(&self) -> &'static str {
        match self {
            Self::Elsewhere(_) => ELSEWHERE,
            _ => "Bcode's server does not answer",
        }
    }
}

/// Who sees to the command.
enum By<'a> {
    Server(Box<OnServer<'a>>),
    /// This process, which has shown so much already, and whether the server had all of the input.
    Itself(Run<'a>, [u64; 2], bool),
}

impl By<'_> {
    async fn follow(&self, shown: &Shown) -> Result<u8, Ended> {
        match self {
            Self::Server(server) => server.follow(shown).await,
            Self::Itself(run, at, _) => {
                let why = match run.follow(*at).await {
                    Ok(end) if end.missing == 0 => return Ok(end.status),
                    Ok(end) => is_cut(end.missing, end.status),
                    Err(Failed::Refused(why) | Failed::Lost(why)) => why,
                    Err(Failed::Stopped(why)) => format!("{why}, which ended the command"),
                };
                Err(Ended::Failed(why))
            }
        }
    }

    /// Give it the input, once it began. Goes on for ever when that went well.
    async fn give(&self, input: &Mutex<Option<Input>>) -> String {
        let take = || input.lock().unwrap_or_else(PoisonError::into_inner).take();
        let given = match self {
            Self::Server(server) => {
                let mut began = server.began.subscribe();
                let _ = began.wait_for(|began| *began).await;
                match take() {
                    Some(given) => {
                        let is_handed = false;
                        let lent = Lent {
                            input,
                            given: Some(given),
                            is_handed,
                        };
                        server.give(lent).await
                    }
                    None => Ok(()),
                }
            }
            Self::Itself(run, _, had_input) => match take() {
                Some(input) => input.give(&run.there, false).await,
                None if *had_input => has_input(&run.there).await,
                None => Ok(()),
            },
        };
        match given {
            Ok(()) => std::future::pending().await,
            Err(why) => why,
        }
    }

    /// End it. `rest` shows what it prints until then.
    async fn cancel_after(&self, rest: impl Future<Output = ()>) {
        match self {
            Self::Server(server) => server.cancel_after(rest).await,
            Self::Itself(run, ..) => run.cancel_after(rest).await,
        }
    }

    async fn forget(&self) {
        match self {
            Self::Server(server) => drop(server.server.forget(server.id).await),
            Self::Itself(run, ..) => drop(run.there.does("forget_run").await),
        }
    }
}

/// Whether the machine heard that all of the input came, which only a server can tell it that is gone. Fails
/// when not, as the command would wait for the rest for ever.
async fn has_input(there: &There<'_>) -> Result<(), String> {
    let mut failures = 0;
    loop {
        match there.does("tell_input").await.as_deref().map(str::trim) {
            Some("whole") => return Ok(()),
            Some("lacks") => return Err("Bcode's server ended before it gave all of it".to_owned()),
            _ => failures += 1,
        }
        tokio::time::sleep(pause(failures)).await;
    }
}

/// Input that goes back as long as the server has nothing of it.
struct Lent<'a> {
    input: &'a Mutex<Option<Input>>,
    given: Option<Input>,
    is_handed: bool,
}

impl Drop for Lent<'_> {
    fn drop(&mut self) {
        if !self.is_handed {
            let mut input = self.input.lock().unwrap_or_else(PoisonError::into_inner);
            *input = self.given.take();
        }
    }
}

/// A command that the server has.
struct OnServer<'a> {
    server: &'a dyn Server,
    id: &'a str,
    request: RunRequest,
    hears: &'a dyn Hears,
    began: watch::Sender<bool>,
    /// How many files it changed, once it ended. None when nobody can tell.
    changed: OnceLock<Option<u64>>,
    /// This process had it ended.
    is_cancelled: AtomicBool,
    /// The server has some of its input, and not all.
    is_cut: AtomicBool,
    /// It has all of it, and may not have given it to the command yet.
    is_whole: AtomicBool,
}

/// Whether a server that answers so certainly did not take a command, and never will.
fn is_refusal(code: &str) -> bool {
    is_unsupported_service_code(code)
        || matches!(
            code,
            "invalid_request"
                | "run_exists"
                | "run_unreadable"
                | "machine_unknown"
                | "machine_ambiguous"
        )
}

impl<'a> OnServer<'a> {
    fn new(server: &'a dyn Server, id: &'a str, request: RunRequest, hears: &'a dyn Hears) -> Self {
        Self {
            server,
            id,
            request,
            hears,
            began: watch::Sender::new(false),
            changed: OnceLock::new(),
            is_cancelled: AtomicBool::new(false),
            is_cut: AtomicBool::new(false),
            is_whole: AtomicBool::new(false),
        }
    }

    /// Have the server begin it, and show what it prints until it ends.
    async fn follow(&self, shown: &Shown) -> Result<u8, Ended> {
        let mut news = self.start().await?;
        let (mut at, mut problem, mut waits, mut over) = ([0; 2], None, None, None);
        loop {
            if !matches!(news.run.state, RunState::Waiting | RunState::Preparing) {
                self.began.send_replace(true);
            } else if news.run.detail.is_some() && news.run.detail != waits {
                waits.clone_from(&news.run.detail);
                if let Some(why) = &waits {
                    self.hears.note(&format!("waiting: {why}"));
                }
            }
            if news.problem != problem {
                if let Some(problem) = &news.problem {
                    self.hears.note(problem);
                }
                problem = news.problem.take();
            }
            let parts = [
                (Stream::Output, news.out.take()),
                (Stream::Errors, news.err.take()),
            ];
            let is_quiet = parts.iter().all(|(_, part)| part.is_none());
            for (stream, part) in parts {
                let Some(part) = part else { continue };
                let has = &mut at[stream as usize];
                if part.at > *has {
                    self.hears.skipped(part.at - *has);
                }
                *has = part.at + part.bytes.len() as u64;
                let part = Part {
                    stream,
                    at: part.at,
                    bytes: part.bytes,
                };
                if shown.0.send(part).await.is_err() {
                    self.cancel_after(self.leaves_unread(at)).await;
                    return Ok(UNREAD);
                }
            }
            if !is_quiet || !is_over(news.run.state) {
                over = None;
            }
            let is_late = is_over(news.run.state)
                && over.get_or_insert_with(Instant::now).elapsed() >= REST_LIMIT;
            if news.complete || is_late {
                return self.ended(news.run, at);
            }
            news = self.news(at).await?;
        }
    }

    /// How a command ended that is over, which is told unless its exit status says enough. So much of its output
    /// was shown.
    fn ended(&self, run: Seen, at: [u64; 2]) -> Result<u8, Ended> {
        let sizes = [run.out_bytes, run.err_bytes].into_iter().zip(at);
        let missing: u64 = sizes.map(|(size, at)| size.saturating_sub(at)).sum();
        self.changed.get_or_init(|| run.changed_files);
        let why = run.detail.unwrap_or_default();
        match (run.state, run.exit_code) {
            (RunState::NotStarted, _) => Err(Ended::NotStarted {
                why,
                unreachable: run.unreachable,
                stopped: run.stop.is_some(),
            }),
            // Whatever status it ended with, it took a part for all of its input.
            (RunState::Ended, _) if run.stop == Some(RunStop::InputLost) => {
                Err(Ended::Failed(format!("the command was ended: {why}")))
            }
            (RunState::Ended, Some(status)) if missing > 0 => {
                Err(Ended::Failed(is_cut(missing, status)))
            }
            (RunState::Ended, Some(status)) => {
                let is_known = run.stop == Some(RunStop::Cancelled)
                    && self.is_cancelled.load(Ordering::Relaxed);
                if !why.is_empty() && !is_known {
                    self.hears.note(&why);
                }
                Ok(status)
            }
            _ => Err(Ended::Failed(why)),
        }
    }

    /// Have the server begin it. The same request again never begins it twice, so one whose answer was lost is
    /// sent again.
    async fn start(&self) -> Result<RunNews, Ended> {
        let mut failures = 0;
        loop {
            let error = match self.server.start(self.request.clone()).await {
                Ok(news) => return Ok(news),
                Err(error) => error,
            };
            if is_refusal(&error.code) {
                return Err(Ended::Refused(error.message));
            }
            failures += 1;
            if error.code == RUN_ELSEWHERE && failures == FIRST_TRIES {
                return Err(Ended::Elsewhere(None));
            }
            if failures == self.tries() {
                return Err(Ended::Unanswered(error.message));
            }
            tokio::time::sleep(pause(failures)).await;
        }
    }

    /// How often a server that does not answer is asked.
    const fn tries(&self) -> u32 {
        // Only a server can bring a folder back, so its next one is worth waiting for.
        if self.request.folder.is_some() {
            PATIENT_TRIES
        } else {
            FIRST_TRIES
        }
    }

    /// Wait until it is over, whatever it still prints.
    async fn leaves_unread(&self, mut at: [u64; 2]) {
        while let Ok(news) = self.news(at).await {
            let parts = [&news.out, &news.err];
            for (at, part) in at.iter_mut().zip(parts) {
                *at = part
                    .as_ref()
                    .map_or(*at, |part| part.at + part.bytes.len() as u64);
            }
            if news.complete || is_over(news.run.state) && parts.iter().all(|part| part.is_none()) {
                return;
            }
        }
    }

    async fn news(&self, at: [u64; 2]) -> Result<RunNews, Ended> {
        let mut failures = 0;
        loop {
            let position = RunPosition {
                id: self.id.to_owned(),
                out: at[0],
                err: at[1],
            };
            let request = FollowRequest {
                runs: vec![position],
                wait_ms: WAIT_MS,
            };
            match self.server.follow(request).await {
                Ok(mut runs) => {
                    failures = 0;
                    if let Some(news) = runs.pop() {
                        return Ok(news);
                    }
                }
                Err(error) => {
                    failures += 1;
                    if error.code == RUN_ELSEWHERE && failures == FIRST_TRIES {
                        return Err(Ended::Elsewhere(Some(at)));
                    }
                    if failures == self.tries() {
                        return Err(Ended::Away(at));
                    }
                    tokio::time::sleep(pause(failures)).await;
                }
            }
        }
    }

    async fn give(&self, mut lent: Lent<'_>) -> Result<(), String> {
        let mut at = 0;
        loop {
            let Some(Input(parts, next)) = &mut lent.given else {
                return Ok(());
            };
            let part = match next.take() {
                Some(part) => Some(part),
                // The server would take silence for the end of this process.
                None => (tokio::time::timeout(NO_INPUT, parts.recv()).await)
                    .unwrap_or_else(|_| Some(Vec::new())),
            };
            let end = part.is_none();
            let part = part.unwrap_or_default();
            let after = at + part.len() as u64;
            if after > 0 || end {
                lent.is_handed = true;
                self.is_cut.store(true, Ordering::Relaxed);
            }
            let mut failures = 0;
            loop {
                let request = InputRequest {
                    id: self.id.to_owned(),
                    at,
                    bytes: part.clone(),
                    end,
                };
                match self.server.give_input(request).await {
                    Ok(taken) if taken.closed => {
                        self.is_cut.store(false, Ordering::Relaxed);
                        return Ok(());
                    }
                    Ok(taken) if taken.at >= after => break,
                    // There is no room yet.
                    Ok(_) => failures = 0,
                    // Nothing is lost, and the next server takes what comes.
                    Err(_) if after == 0 && !end => break,
                    Err(error) => {
                        failures += 1;
                        if failures == FIRST_TRIES {
                            return Err(error.message);
                        }
                        tokio::time::sleep(pause(failures)).await;
                    }
                }
            }
            if end {
                self.is_whole.store(true, Ordering::Relaxed);
                self.is_cut.store(false, Ordering::Relaxed);
                return Ok(());
            }
            at = after;
        }
    }

    async fn cancel_after(&self, rest: impl Future<Output = ()>) {
        self.is_cancelled.store(true, Ordering::Relaxed);
        let mut failures = 0;
        // What asked the server to begin it may still be under way.
        while self.server.cancel(self.id).await.is_err() && failures < FIRST_TRIES {
            failures += 1;
            tokio::time::sleep(pause(failures)).await;
        }
        let _ = tokio::time::timeout(CANCEL_LIMIT, rest).await;
        if self.server.forget(self.id).await.is_err() {
            let text = "the command may still run there, as it could not be ended yet";
            self.hears.note(text);
        }
    }
}

/// Run a command line with this process's input and output, and return its exit status. When the connection
/// breaks, it is found again. When this process is interrupted or terminated, it ends there too.
///
/// # Errors
/// When it did not run to its end, as far as is known.
pub async fn attached(
    server: &impl Host,
    provider: &Provider<'_>,
    machine: &Machine,
    command: &str,
) -> Result<u8, String> {
    let shown = Shown::to(std::io::stdout(), std::io::stderr());
    let input = std::io::stdin();
    run(Some(server), provider, machine, command, input, shown).await
}

pub(super) async fn run(
    server: Option<&dyn Server>,
    provider: &Provider<'_>,
    machine: &Machine,
    command: &str,
    input: impl std::io::Read + Send + 'static,
    shown: Shown,
) -> Result<u8, String> {
    rest::start_if_stopping(provider, machine).await?;
    let (used, machine) = rest::keep_running(provider, machine, For::Moment).await?;
    let id = uuid::Uuid::new_v4().to_string();
    let input = Input::of(input).await;
    let begins = Begins {
        command: command.to_owned(),
        input: input.is_some(),
        ..Begins::default()
    };
    let input = Mutex::new(input);
    let is_ending = AtomicBool::new(false);
    let hears = Tells(&machine.name);
    let itself = |begins, at, had_input| {
        let there = There {
            provider,
            machine: &machine,
            id: &id,
        };
        let run = Run {
            there,
            begins,
            output: Some(&shown.0),
            hears: &hears,
            asks: true,
            is_ending: &is_ending,
        };
        By::Itself(run, at, had_input)
    };
    let mut by = match server {
        Some(server) => {
            let request = RunRequest {
                machine: format!("{}/{}", provider.info.provider_id, machine.name),
                machine_id: Some(machine.id.clone()),
                wait_seconds: Some(0),
                ..request(&id, command, begins.input)
            };
            By::Server(Box::new(OnServer::new(server, &id, request, &hears)))
        }
        None => itself(Some(&begins), [0; 2], false),
    };
    // Whether the server may have a record of a command that this process sees to by now, and whether it may
    // begin it as well. The machine tells the two apart by what is kept there.
    let (mut is_recorded, mut may_begin) = (false, false);
    let ended = loop {
        // It goes on when the machine does.
        let ends = until_its_end(provider, &machine, &used, false);
        let ended = see_to(&by, &shown, &input, &hears, ends).await;
        match ended {
            Ok(status) => {
                if !may_begin {
                    by.forget().await;
                }
                if let Some(server) = server.filter(|_| is_recorded) {
                    let _ = server.forget(&id).await;
                }
                break Ok(status);
            }
            Err(Ended::Stopped(status)) => {
                finish_soon(shown).await;
                return Ok(status);
            }
            Err(Ended::Failed(why)) => break Err(why),
            Err(Ended::NotStarted { why, stopped, .. }) if stopped => {
                by.forget().await;
                break Err(why);
            }
            // Here, the user can sign in to the machine.
            Err(Ended::NotStarted { .. }) => {
                is_recorded = true;
                by = itself(Some(&begins), [0; 2], false);
            }
            Err(Ended::Refused(_)) => by = itself(Some(&begins), [0; 2], false),
            // The machine begins one with the same identifier only once, whoever asks for it.
            Err(ended @ (Ended::Unanswered(_) | Ended::Elsewhere(None))) => {
                may_begin = true;
                hears.note(&format!("{}, so this goes on without it", ended.server()));
                by = itself(Some(&begins), [0; 2], false);
            }
            Err(ended @ (Ended::Away(at) | Ended::Elsewhere(Some(at)))) => {
                let why = ended.server();
                let flags = match &by {
                    By::Server(server) => [&server.is_cut, &server.is_whole],
                    By::Itself(..) => break Err(why.to_owned()),
                };
                let [is_cut, had_input] = flags.map(|flag| flag.load(Ordering::Relaxed));
                by = itself(None, at, had_input);
                if is_cut {
                    // Nobody else can tell how much of it arrived.
                    by.cancel_after(std::future::ready(())).await;
                    let why = format!("the command was ended, as its input broke off: {why}");
                    break Err(why);
                }
                hears.note(&format!("{why}, so this goes on without it"));
            }
        }
    };
    drop(by);
    shown.finish().await;
    ended
}

/// What a command begins with that somebody waits for at a terminal.
fn request(id: &str, command: &str, input: bool) -> RunRequest {
    RunRequest {
        id: id.to_owned(),
        machine: String::new(),
        machine_id: None,
        command: command.to_owned(),
        folder: None,
        env: std::collections::BTreeMap::new(),
        input,
        limit_seconds: None,
        wait_seconds: None,
        unattended: false,
        session: None,
        group: None,
        wait_ms: WAIT_MS,
    }
}

/// Whoever reads what a command prints may have stopped as well as the command.
async fn finish_soon(shown: Shown) {
    let _ = tokio::time::timeout(Duration::from_secs(2), shown.finish()).await;
}

/// See to a command until it ends, somebody stops this, its input breaks off, or `ends` returns why not to go
/// on.
async fn see_to(
    by: &By<'_>,
    shown: &Shown,
    input: &Mutex<Option<Input>>,
    hears: &dyn Hears,
    ends: impl Future<Output = String>,
) -> Result<u8, Ended> {
    let mut follows = Box::pin(by.follow(shown));
    tokio::select! {
        biased;
        status = stopped() => {
            hears.note("ending the command there");
            tokio::select! {
                () = by.cancel_after(async { drop((&mut follows).await) }) => {}
                _ = stopped() => hears.note("the command may still run there"),
            }
            Err(Ended::Stopped(status))
        }
        ended = &mut follows => ended,
        problem = by.give(input) => {
            by.cancel_after(async { drop((&mut follows).await) }).await;
            let why = format!("the command was ended, as its input broke off: {problem}");
            Err(Ended::Failed(why))
        }
        why = ends => Err(Ended::Failed(why)),
    }
}

/// How a command begins that has a folder of this computer.
pub struct FromHere {
    /// Somewhere in the folder. It runs in the same directory there.
    pub directory: PathBuf,
    pub command: String,
    pub settings: RunConfig,
    /// Also when much of it is new, there or here.
    pub large: bool,
    pub limit: Option<Duration>,
}

/// Run a command line on a machine in the folder that this process is in, as it is now, with this process's
/// input and output. Returns its exit status.
///
/// # Errors
/// When it did not run to its end, as far as is known, or what it changed cannot be brought here.
pub async fn from_here(server: &impl Host, name: &str, wants: &FromHere) -> Result<u8, String> {
    let shown = Shown::to(std::io::stdout(), std::io::stderr());
    run_from_here(server, name, wants, std::io::stdin(), shown).await
}

pub(super) async fn run_from_here(
    server: &dyn Server,
    name: &str,
    wants: &FromHere,
    input: impl std::io::Read + Send + 'static,
    shown: Shown,
) -> Result<u8, String> {
    let hears = Tells(name);
    let settings = &wants.settings;
    let (folder, directory) = send_from(server, wants).await?;
    let input = Input::of(input).await;
    let id = uuid::Uuid::new_v4().to_string();
    let request = RunRequest {
        machine: name.to_owned(),
        folder: Some(RunFolder {
            state: folder,
            directory: Some(directory),
            copy: None,
            ignore_changes: settings.changed == Changes::Never,
        }),
        limit_seconds: wants.limit.map(|limit| limit.as_secs()),
        wait_seconds: waits(settings),
        ..request(&id, &wants.command, input.is_some())
    };
    let on_server = OnServer::new(server, &id, request, &hears);
    let input = Mutex::new(input);
    let by = By::Server(Box::new(on_server));
    let ended = see_to(&by, &shown, &input, &hears, std::future::pending()).await;
    let By::Server(on_server) = &by else {
        return Err("nobody has the command".to_owned());
    };
    match ended {
        Ok(status) => {
            shown.finish().await;
            let changed = on_server.changed.get().copied().flatten();
            let Some(changed) = changed else {
                // What it changed is there for as long as the command is known.
                if settings.changed == Changes::Never {
                    by.forget().await;
                }
                return Ok(status);
            };
            if changed == 0 {
                by.forget().await;
            } else if settings.changed == Changes::Always {
                bring(server, &id, wants.large, &hears).await?;
                by.forget().await;
            } else {
                tell_changes(server, &id, changed, &hears).await;
            }
            Ok(status)
        }
        Err(Ended::Stopped(status)) => {
            finish_soon(shown).await;
            Ok(status)
        }
        Err(Ended::NotStarted {
            why,
            unreachable: true,
            stopped: false,
        }) if settings.unreachable == Unreachable::Here => {
            by.forget().await;
            hears.note(&format!("{why}; running it on this computer"));
            shown.finish().await;
            here(
                wants,
                input.into_inner().unwrap_or_else(PoisonError::into_inner),
            )
            .await
        }
        Err(Ended::NotStarted { why, .. } | Ended::Refused(why) | Ended::Failed(why)) => {
            shown.finish().await;
            Err(why)
        }
        Err(Ended::Unanswered(why)) => {
            shown.finish().await;
            Err(format!(
                "Bcode's server does not answer, and the command may have begun on {name}: {why}"
            ))
        }
        Err(Ended::Elsewhere(_)) => {
            shown.finish().await;
            Err(format!(
                "{ELSEWHERE}, which may go on on {name}; what it changed stays there. Stop that server, or use \
                 its version of Bcode"
            ))
        }
        Err(Ended::Away(_)) => {
            shown.finish().await;
            Err(format!(
                "Bcode's server does not answer any more; the command may go on on {name}"
            ))
        }
    }
}

/// Seconds that a command waits for its machine, if there is a limit.
const fn waits(settings: &RunConfig) -> Option<u64> {
    match (settings.unreachable, settings.wait_minutes) {
        (Unreachable::Wait, 0) => None,
        (Unreachable::Wait, minutes) => Some(minutes.saturating_mul(60)),
        (Unreachable::Fail | Unreachable::Here, _) => Some(0),
    }
}

/// Have the server take the folder. Returns the name of its state, and where in it this is.
async fn send_from(server: &dyn Server, wants: &FromHere) -> Result<(String, String), String> {
    let failed = |error: std::io::Error| format!("{}: {error}", wants.directory.display());
    // Git tells the folder without links.
    let directory = std::fs::canonicalize(&wants.directory).map_err(failed)?;
    let folder = directory.to_str().ok_or("the folder's name is no text")?;
    let request = TakeRequest {
        folder: folder.to_owned(),
        also: wants.settings.also.clone(),
        large: wants.large,
    };
    let state = server.take(request).await.map_err(|error| {
        if is_unsupported_service_code(&error.code) {
            "Bcode's server is of an earlier version, which sends no folders; restart it".to_owned()
        } else {
            error.message
        }
    })?;
    for (files, why) in [
        (
            &state.held_back,
            "not sent, as they look like secrets or are repositories of their own; --also PATTERN sends them",
        ),
        (
            &state.committed,
            "sent with the last commit, though they look like secrets and are gone here",
        ),
    ] {
        if !files.is_empty() {
            eprintln!("{why}: {}", named(files.iter()));
        }
    }
    let below = directory
        .strip_prefix(&state.folder)
        .unwrap_or_else(|_| Path::new(""));
    let below = below.to_str().unwrap_or_default().to_owned();
    Ok((state.state, below))
}

/// The first names of a list, for a person.
fn named<'a>(files: impl ExactSizeIterator<Item = &'a String>) -> String {
    const NAMED: usize = 10;
    let more = files.len().saturating_sub(NAMED);
    let named: Vec<_> = files.take(NAMED).map(|file| printable(file)).collect();
    let named = named.join(", ");
    if more == 0 {
        named
    } else {
        format!("{named} and {more} more")
    }
}

async fn tell_changes(server: &dyn Server, id: &str, changed: u64, hears: &dyn Hears) {
    let files = server.changes(id).await.map(|changes| changes.files);
    let files: Vec<_> = files
        .unwrap_or_default()
        .into_iter()
        .map(|file| file.path)
        .collect();
    let s = if changed == 1 { "" } else { "s" };
    hears.note(&format!(
        "the command changed {changed} file{s} there: {}. With --bring, such changes come here",
        named(files.iter())
    ));
}

/// Have what a command changed here, and say what did not work.
async fn bring(
    server: &dyn Server,
    id: &str,
    large: bool,
    hears: &dyn Hears,
) -> Result<(), String> {
    let request = BringRequest {
        run: id.to_owned(),
        paths: None,
        large,
    };
    let brought = server
        .bring(request)
        .await
        .map_err(|error| format!("what the command changed is still there: {}", error.message))?;
    let written = brought.written.len() as u64 + brought.more;
    if written > 0 {
        hears.note(&format!(
            "{written} changed here: {}",
            named(brought.written.iter())
        ));
    }
    for conflict in &brought.conflicts {
        let path = printable(&conflict.path);
        let how = conflict.other.as_ref().map_or_else(
            || "changed here and stays; the command removed it there".to_owned(),
            |other| format!("changed here too and stays so; the machine's is {other}"),
        );
        hears.note(&format!("{path} {how}"));
    }
    for failure in &brought.failed {
        let path = printable(&failure.path);
        hears.note(&format!(
            "{path} is as it was: {}",
            printable(&failure.reason)
        ));
    }
    let left = brought.more_conflicts + brought.more_failed;
    if left > 0 {
        hears.note(&format!("{left} more files are as they were"));
    }
    Ok(())
}

/// Run the command on this computer after all.
async fn here(wants: &FromHere, input: Option<Input>) -> Result<u8, String> {
    let failed = |error: std::io::Error| format!("could not run the command here: {error}");
    let shell = std::env::var_os("SHELL").unwrap_or_else(|| "sh".into());
    let mut child = tokio::process::Command::new(shell)
        .arg("-lc")
        .arg(&wants.command)
        .current_dir(&wants.directory)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .kill_on_drop(true)
        .spawn()
        .map_err(failed)?;
    let to = child.stdin.take();
    let gives = async {
        if let (Some(Input(mut parts, mut next)), Some(mut to)) = (input, to) {
            while let Some(part) = match next.take() {
                Some(part) => Some(part),
                None => parts.recv().await,
            } {
                if to.write_all(&part).await.is_err() {
                    break;
                }
            }
        }
        // Its end is the end of the command's input.
        std::future::pending::<()>().await;
    };
    let limit = async {
        match wants.limit {
            Some(limit) => tokio::time::sleep(limit).await,
            None => std::future::pending().await,
        }
    };
    let status = tokio::select! {
        status = child.wait() => status.map_err(failed)?,
        () = gives => return Err("the input broke off".to_owned()),
        () = limit => return Err("the command took too long".to_owned()),
    };
    Ok(status
        .code()
        .and_then(|code| u8::try_from(code).ok())
        .unwrap_or(super::FAILED))
}

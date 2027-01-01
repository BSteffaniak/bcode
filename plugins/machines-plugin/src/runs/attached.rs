//! A command on a machine with the input and output of this process. Bcode's server has it, so that it is
//! known there. This process does the same itself where that server is of an earlier version, cannot reach
//! the machine without the user, or is gone.
use super::{
    Begins, CANCEL_LIMIT, FIRST_TRIES, Failed, Hears, Input, Part, Run, Shown, Stream, There,
    UNREAD, is_cut,
    listed::does,
    owned::{is_over, now_ms},
    pause,
    service::{READINESS_BLOCKED, READINESS_PENDING, RUN_ELSEWHERE},
};
use crate::{
    PLUGIN_ID,
    cli::{printable, until_its_end},
    config::{Changes, RunConfig, Unreachable},
    placement::{going::For, session},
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
        FollowRequest, InputRequest, InputTaken, Run as Seen, RunFolder, RunId, RunList, RunNews,
        RunPosition, RunRequest, RunState, RunStop, RunsRequest, client as api,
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
/// How long the machine may take to tell what a command printed so far.
const PEEK_LIMIT: Duration = Duration::from_secs(30);
/// How long to wait for more of that.
const PEEK_WAIT_MS: u32 = 1000;
/// Less than this at once is only printed now, and nothing from before is left.
const PEEK_REST: usize = 16 << 10;
pub(super) const FORGOTTEN: &str =
    "whoever ran the command has seen its end and forgot it, so nothing is known of it any more";
pub(super) const ELSEWHERE: &str = "another running version of Bcode's server has the command";
const WITHOUT_IT: &str = "the command goes on, and this terminal follows it by itself";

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
    fn list(&self, request: RunsRequest) -> Answer<'_, RunList>;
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

    fn list(&self, request: RunsRequest) -> Answer<'_, RunList> {
        let request = api::ListRunsRequest { request };
        Box::pin(async move { call::<api::ListRunsEndpoint>(self, PLUGIN_ID, &request).await })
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

    /// The same for somebody who did not begin it.
    fn why(self, name: &str) -> String {
        match self {
            Self::NotStarted { why, .. } => format!("it never began: {why}"),
            Self::Failed(why) | Self::Refused(why) | Self::Unanswered(why) => why,
            Self::Elsewhere(_) => format!("{ELSEWHERE}, which may go on on {name}"),
            Self::Away(_) | Self::Stopped(_) => {
                format!("{}; the command may go on on {name}", self.server())
            }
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
                    Err(Failed::Stopped(why)) if run.pending_server.is_none() => {
                        format!("{why}, which ended the command")
                    }
                    Err(Failed::Refused(why) | Failed::Lost(why) | Failed::Stopped(why)) => {
                        return Err(run.unknown(&why).await);
                    }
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
                None if *had_input && !run.there.has_input().await => {
                    Err("Bcode's server ended before it gave all of it".to_owned())
                }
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

    /// How to see what becomes of the command, when somebody knows of it after this process.
    fn shown_by(&self) -> String {
        match self {
            Self::Server(server) => format!("; {} shows it", does("read", server.id)),
            Self::Itself(..) => String::new(),
        }
    }

    async fn forget(&self) {
        match self {
            Self::Server(server) => drop(server.server.forget(server.id).await),
            // A late server start must still find the original ID.
            Self::Itself(run, ..) if run.pending_server.is_some() => {}
            Self::Itself(run, ..) => drop(run.there.does("forget_run").await),
        }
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
    /// None when it was begun before and is only followed again.
    begins: Option<RunRequest>,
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
    fn new(
        server: &'a dyn Server,
        id: &'a str,
        begins: Option<RunRequest>,
        hears: &'a dyn Hears,
    ) -> Self {
        Self {
            server,
            id,
            begins,
            hears,
            began: watch::Sender::new(false),
            changed: OnceLock::new(),
            is_cancelled: AtomicBool::new(false),
            is_cut: AtomicBool::new(false),
            is_whole: AtomicBool::new(false),
        }
    }

    /// Show the output in this news, which begins after so much of it. Returns false when nobody reads it.
    async fn show(&self, news: &mut RunNews, at: &mut [u64; 2], shown: &Shown) -> bool {
        let parts = [
            (Stream::Output, news.out.take()),
            (Stream::Errors, news.err.take()),
        ];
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
                return false;
            }
        }
        true
    }

    /// Show what it printed so far, and return how it is.
    async fn peek(&self, shown: &Shown) -> Result<RunNews, Ended> {
        let (began, since) = (Instant::now(), now_ms());
        let (mut at, mut rests) = ([0; 2], 0);
        loop {
            let mut news = self.news(at, PEEK_WAIT_MS).await?;
            let parts = [&news.out, &news.err].into_iter().flatten();
            let size: usize = parts.map(|part| part.bytes.len()).sum();
            if !self.show(&mut news, &mut at, shown).await {
                return Ok(news);
            }
            // Before the machine answered, it is not known whether there is more. What comes then in small parts
            // may still be from before once.
            let has_answered = news.run.seen_at_ms.is_some_and(|seen| seen >= since);
            rests = if has_answered && size < PEEK_REST {
                rests + 1
            } else {
                0
            };
            let has_begun = !matches!(news.run.state, RunState::Waiting | RunState::Preparing);
            let is_all = if is_over(news.run.state) {
                news.complete
            } else {
                !has_begun || rests == 2
            };
            if is_all || size == 0 && began.elapsed() >= PEEK_LIMIT {
                return Ok(news);
            }
        }
    }

    /// Have the server begin it, unless it did, and show what it prints until it ends.
    async fn follow(&self, shown: &Shown) -> Result<u8, Ended> {
        let mut news = match &self.begins {
            Some(begins) => self.start(begins).await?,
            None => self.news([0; 2], WAIT_MS).await?,
        };
        let (mut at, mut problem, mut waits, mut over) = ([0; 2], None, None, None);
        loop {
            let waiting = matches!(news.run.state, RunState::Waiting | RunState::Preparing);
            if !waiting {
                self.began.send_replace(true);
            } else if news.run.detail.is_some() && news.run.detail != waits {
                waits.clone_from(&news.run.detail);
                if let Some(why) = &waits {
                    let gives_up = does("end", self.id);
                    self.hears
                        .note(&format!("waiting: {why}; {gives_up} gives it up"));
                }
            }
            if news.problem != problem {
                if let Some(problem) = &news.problem {
                    self.hears.note(problem);
                }
                problem = news.problem.take();
            }
            let is_quiet = news.out.is_none() && news.err.is_none();
            if !self.show(&mut news, &mut at, shown).await {
                // One that was begun before is not this process's.
                if self.begins.is_some() {
                    self.cancel_after(self.leaves_unread(at)).await;
                }
                return Ok(UNREAD);
            }
            if !is_quiet || !is_over(news.run.state) {
                over = None;
            }
            let is_late = is_over(news.run.state)
                && over.get_or_insert_with(Instant::now).elapsed() >= REST_LIMIT;
            if news.complete || is_late {
                return self.ended(news.run, at);
            }
            news = match self.news(at, WAIT_MS).await {
                Err(ended @ (Ended::Away(_) | Ended::Elsewhere(_)))
                    if waiting
                        && self
                            .begins
                            .as_ref()
                            .is_some_and(|request| request.folder.is_none()) =>
                {
                    let why = format!(
                        "{}; the command was still waiting when last seen",
                        ended.server()
                    );
                    return Err(Ended::Failed(uncertain(self.id, &why)));
                }
                result => result?,
            };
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
    async fn start(&self, begins: &RunRequest) -> Result<RunNews, Ended> {
        let mut failures = 0;
        loop {
            let error = match self.server.start(begins.clone()).await {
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
        // Only a server can bring a folder back or follow a command again, so its next one is worth waiting for.
        match &self.begins {
            Some(begins) if begins.folder.is_none() => FIRST_TRIES,
            _ => PATIENT_TRIES,
        }
    }

    /// Wait until it is over, whatever it still prints.
    async fn leaves_unread(&self, mut at: [u64; 2]) {
        while let Ok(news) = self.news(at, WAIT_MS).await {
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

    async fn news(&self, at: [u64; 2], wait_ms: u32) -> Result<RunNews, Ended> {
        let mut failures = 0;
        loop {
            let position = RunPosition {
                id: self.id.to_owned(),
                out: at[0],
                err: at[1],
            };
            let request = FollowRequest {
                runs: vec![position],
                wait_ms,
                state_only: false,
            };
            match self.server.follow(request).await {
                Ok(mut runs) => {
                    failures = 0;
                    if let Some(news) = runs.pop() {
                        return Ok(news);
                    }
                }
                Err(error) if self.begins.is_none() && error.code == "run_unknown" => {
                    return Err(Ended::Failed(FORGOTTEN.to_owned()));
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
            let again = does("end", self.id);
            self.hears.note(&format!(
                "the command may still run there, as it could not be ended yet; {again} tries again"
            ));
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

/// Keep the same command and streams when responsibility moves between
/// the server and this process.
struct Attachment<'a> {
    provider: &'a Provider<'a>,
    machine: &'a Machine,
    begins: &'a Begins,
    shown: &'a Shown,
    hears: &'a dyn Hears,
    is_ending: &'a AtomicBool,
}

impl<'a> Attachment<'a> {
    fn direct(
        &self,
        id: &'a str,
        resume: Option<([u64; 2], bool)>,
        pending_server: Option<&'a dyn Server>,
    ) -> By<'a> {
        let there = There {
            provider: self.provider,
            machine: self.machine,
            id,
        };
        let run = Run {
            pending_server,
            there,
            begins: resume.is_none().then_some(self.begins),
            output: Some(&self.shown.0),
            hears: self.hears,
            asks: true,
            is_ending: self.is_ending,
        };
        let (at, had_input) = resume.unwrap_or_default();
        By::Itself(run, at, had_input)
    }

    fn on_server(&self, server: &'a dyn Server, id: &'a str, wait_seconds: Option<u64>) -> By<'a> {
        let request = RunRequest {
            machine: format!("{}/{}", self.provider.info.provider_id, self.machine.name),
            machine_id: Some(self.machine.id.clone()),
            wait_seconds,
            ..request(id, &self.begins.command, self.begins.input)
        };
        By::Server(Box::new(OnServer::new(
            server,
            id,
            Some(request),
            self.hears,
        )))
    }
}

pub(super) async fn run(
    server: Option<&dyn Server>,
    provider: &Provider<'_>,
    machine: &Machine,
    command: &str,
    input: impl std::io::Read + Send + 'static,
    shown: Shown,
) -> Result<u8, String> {
    run_with_interrupt(server, provider, machine, command, input, shown, stopped).await
}

pub(super) async fn run_with_interrupt<F: Future<Output = u8>>(
    server: Option<&dyn Server>,
    provider: &Provider<'_>,
    machine: &Machine,
    command: &str,
    input: impl std::io::Read + Send + 'static,
    shown: Shown,
    interrupt: impl FnOnce() -> F,
) -> Result<u8, String> {
    rest::start_if_stopping(provider, machine).await?;
    let (used, machine) = rest::keep_running(provider, machine, For::Moment).await?;
    let first = uuid::Uuid::new_v4().to_string();
    let mut id = first.as_str();
    let input = Input::of(input).await;
    let begins = Begins {
        command: command.to_owned(),
        input: input.is_some(),
        ..Begins::default()
    };
    let input = Mutex::new(input);
    let is_ending = AtomicBool::new(false);
    let hears = Tells(&machine.name);
    let attachment = Attachment {
        provider,
        machine: &machine,
        begins: &begins,
        shown: &shown,
        hears: &hears,
        is_ending: &is_ending,
    };
    let waiting_id = uuid::Uuid::new_v4().to_string();
    let mut by = server.map_or_else(
        || attachment.direct(id, None, None),
        |server| attachment.on_server(server, id, Some(0)),
    );
    // A confirmed non-start may still have a server record to forget.
    let mut is_recorded = false;
    // Keep the same registered listener across retries and changes of owner.
    let interrupt = interrupt();
    tokio::pin!(interrupt);
    let ended = loop {
        // It goes on when the machine does.
        let ends = until_its_end(provider, &machine, &used, false);
        let ended = see_to(&mut by, &shown, &input, &hears, ends, &mut interrupt).await;
        match ended {
            Ok(status) => {
                by.forget().await;
                if let Some(server) = server.filter(|_| is_recorded) {
                    let _ = server.forget(id).await;
                }
                break Ok(status);
            }
            Err(Ended::Stopped(status)) => {
                finish_soon(shown).await;
                return Ok(status);
            }
            Err(Ended::Failed(why)) => break Err(why),
            Err(Ended::NotStarted { why, stopped, .. }) => {
                let pending = why.starts_with(READINESS_PENDING);
                if !stopped
                    && pending
                    && id == first
                    && let By::Server(previous) = &by
                {
                    // The immediate attempt certainly never began. Keep waiting
                    // on the server, where cancellation can still reach it.
                    tokio::select! {
                        biased;
                        status = &mut interrupt => break Ok(status),
                        () = by.forget() => {}
                    }
                    id = &waiting_id;
                    by = attachment.on_server(previous.server, id, None);
                } else if !stopped && !pending && !why.starts_with(READINESS_BLOCKED) {
                    // The client can sign in or proceed without a server record.
                    // It still checks readiness before dispatch.
                    is_recorded = true;
                    by = attachment.direct(id, None, None);
                } else {
                    by.forget().await;
                    break Err(why);
                }
            }
            Err(Ended::Refused(_)) => by = attachment.direct(id, None, None),
            // The machine begins one with the same identifier only once, whoever asks for it.
            Err(ended @ (Ended::Unanswered(_) | Ended::Elsewhere(None))) => {
                hears.note(&format!(
                    "{}; checking whether the command began",
                    ended.server()
                ));
                by = attachment.direct(id, None, server);
            }
            Err(ended @ (Ended::Away(at) | Ended::Elsewhere(Some(at)))) => {
                let why = ended.server();
                let flags = match &by {
                    By::Server(server) => [&server.is_cut, &server.is_whole],
                    By::Itself(..) => break Err(why.to_owned()),
                };
                let [is_cut, had_input] = flags.map(|flag| flag.load(Ordering::Relaxed));
                by = attachment.direct(id, Some((at, had_input)), None);
                if is_cut {
                    // Nobody else can tell how much of it arrived.
                    by.cancel_after(std::future::ready(())).await;
                    let why = format!("the command was ended, as its input broke off: {why}");
                    break Err(why);
                }
                hears.note(&format!("{why}; {WITHOUT_IT}"));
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
        session: session(),
        group: None,
        wait_ms: WAIT_MS,
    }
}

/// Whoever reads what a command prints may have stopped as well as the command.
async fn finish_soon(shown: Shown) {
    let _ = tokio::time::timeout(Duration::from_secs(2), shown.finish()).await;
}

pub(super) fn uncertain(id: &str, why: &str) -> String {
    let read = does("read", id);
    let end = does("end", id);
    format!(
        "{why}. The command may still be running. Do not start it again. Check with {read} or cancel with {end}."
    )
}

/// Only a confirmed absence permits the normal, same-ID start. A command
/// that appeared during the probe can still be followed if that probe failed.
async fn prepare_direct(run: &mut Run<'_>) -> Result<(), String> {
    let uncertain_start = run.pending_server.is_some();
    let there = &run.there;
    if !crate::readiness::supported(there.provider) {
        return Ok(());
    }
    if uncertain_start {
        match there.does("locate_run").await.as_deref().map(str::trim) {
            Some("present") => {
                run.begins = None;
                return Ok(());
            }
            Some("absent") => {}
            _ => {
                return Err("Could not check the command on the machine".to_owned());
            }
        }
    }
    match crate::readiness::handoff(there.provider, there.machine, "before command dispatch").await
    {
        Ok(()) => Ok(()),
        Err(why) => {
            if uncertain_start
                && there
                    .does("locate_run")
                    .await
                    .is_some_and(|answer| answer.trim() == "present")
            {
                run.begins = None;
                Ok(())
            } else {
                Err(why)
            }
        }
    }
}

impl Run<'_> {
    /// Only failures without a known terminal result need reconciliation.
    async fn unknown(&self, why: &str) -> Ended {
        let Some(server) = self.pending_server else {
            return Ended::Failed(why.to_owned());
        };
        let confirmed = cancel_uncertain(server, &self.there, self.hears).await;
        self.after_cancel(why, confirmed)
    }

    fn after_cancel(&self, why: &str, confirmed: bool) -> Ended {
        if !confirmed {
            return Ended::Failed(uncertain(self.there.id, why));
        }
        Ended::Failed(format!(
            "{why}. Do not repeat the command without checking {}.",
            does("read", self.there.id)
        ))
    }

    /// The terminal signal can kill the probe connection before the runtime
    /// wakes its signal listener. Keep polling the original listener through
    /// cancellation. Only a subsequent signal may abandon that cancellation.
    async fn failed_probe(&self, why: String, interrupt: impl Future<Output = u8>) -> Ended {
        let cancel = async {
            // Even an immediate failure needs a turn of the I/O driver to
            // deliver a signal queued in the same poll as the disconnect.
            tokio::time::sleep(Duration::ZERO).await;
            match self.pending_server {
                Some(server) => cancel_both(server, &self.there, self.hears).await,
                None => true,
            }
        };
        tokio::pin!(cancel);
        tokio::select! {
            biased;
            status = interrupt => {
                if self.pending_server.is_some() && !until_interrupt(cancel).await {
                    self.hears.note(&uncertain(self.there.id, "Cancellation could not be confirmed"));
                }
                Ended::Stopped(status)
            }
            confirmed = &mut cancel => {
                if self.pending_server.is_some() {
                    self.after_cancel(&why, confirmed)
                } else {
                    Ended::Failed(why)
                }
            }
        }
    }
}

/// The server may still dispatch after a negative lookup. Ask both owners
/// to stop, retaining the machine's record so a late start cannot replay it.
async fn cancel_both(server: &dyn Server, there: &There<'_>, hears: &dyn Hears) -> bool {
    hears.note("ending the command on the server and machine; interrupt again to stop waiting");
    let cancel = async {
        let (server, machine) = tokio::join!(server.cancel(there.id), there.cancel_retaining_id());
        server.is_ok() && machine
    };
    matches!(tokio::time::timeout(CANCEL_LIMIT, cancel).await, Ok(true))
}

pub(super) async fn cancel_uncertain(
    server: &dyn Server,
    there: &There<'_>,
    hears: &dyn Hears,
) -> bool {
    until_interrupt(cancel_both(server, there, hears)).await
}

async fn until_interrupt(cancel: impl Future<Output = bool>) -> bool {
    tokio::select! {
        biased;
        _ = stopped() => false,
        confirmed = cancel => confirmed,
    }
}

/// See to a command until it ends, somebody stops this, its input breaks off, or `ends` returns why not to go
/// on.
async fn see_to(
    by: &mut By<'_>,
    shown: &Shown,
    input: &Mutex<Option<Input>>,
    hears: &dyn Hears,
    ends: impl Future<Output = String>,
    interrupt: impl Future<Output = u8>,
) -> Result<u8, Ended> {
    tokio::pin!(ends, interrupt);
    if let By::Itself(run, ..) = by
        && run.begins.is_some()
    {
        tokio::select! {
            biased;
            status = &mut interrupt => {
                if run.pending_server.is_some() {
                    run.cancel_after(std::future::ready(())).await;
                }
                return Err(Ended::Stopped(status));
            }
            why = &mut ends => return Err(run.unknown(&why).await),
            result = prepare_direct(run) => if let Err(why) = result {
                return Err(run.failed_probe(why, interrupt).await);
            },
        }
    }
    let by = &*by;
    let mut follows = Box::pin(by.follow(shown));
    tokio::select! {
        biased;
        status = &mut interrupt => {
            if let By::Itself(run, ..) = by && run.pending_server.is_some() {
                run.cancel_after(std::future::ready(())).await;
                return Err(Ended::Stopped(status));
            }
            hears.note("ending the command there");
            tokio::select! {
                () = by.cancel_after(async { drop((&mut follows).await) }) => {}
                _ = stopped() => {
                    let hint = by.shown_by();
                    hears.note(&format!("the command may still run there{hint}"));
                }
            }
            Err(Ended::Stopped(status))
        }
        ended = &mut follows => ended,
        problem = by.give(input) => {
            by.cancel_after(async { drop((&mut follows).await) }).await;
            let why = format!("requested cancellation because its input broke off: {problem}");
            Err(Ended::Failed(why))
        }
        why = ends => match by {
            By::Itself(run, ..) => Err(run.unknown(&why).await),
            By::Server(_) => Err(Ended::Failed(why)),
        },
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
    let on_server = OnServer::new(server, &id, Some(request), &hears);
    let input = Mutex::new(input);
    let mut by = By::Server(Box::new(on_server));
    let ends = std::future::pending();
    let ended = see_to(&mut by, &shown, &input, &hears, ends, stopped()).await;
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
                let request = BringRequest {
                    run: id.clone(),
                    paths: None,
                    large: wants.large,
                };
                let brought = bring(server, request, name).await?;
                // What could not be written is only there.
                if brought.failed.is_empty() {
                    by.forget().await;
                }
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
                "Bcode's server does not answer, and the command may have begun on {name}: {why}\n{} shows \
                 what became of it",
                does("read", &id)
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
                "Bcode's server does not answer any more; the command may go on on {name}. {} shows what \
                 became of it",
                does("read", &id)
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

/// Follow a command again that was begun before, from the beginning of what is kept of its output. It goes on
/// when this process ends. Returns its exit status.
pub(super) async fn follow_again(
    server: &dyn Server,
    run: &Seen,
    shown: Shown,
) -> Result<u8, String> {
    let name = run.on.as_ref().map_or(&run.machine, |on| &on.name);
    let hears = Tells(name);
    let on_server = OnServer::new(server, &run.id, None, &hears);
    let ended = tokio::select! {
        biased;
        status = stopped() => Err(Ended::Stopped(status)),
        ended = on_server.follow(&shown) => ended,
    };
    finish_soon(shown).await;
    match ended {
        Ok(status) => {
            let changed = on_server.changed.get().copied().flatten();
            if let Some(changed) = changed.filter(|changed| *changed > 0) {
                tell_changes(server, &run.id, changed, &hears).await;
            }
            Ok(status)
        }
        Err(Ended::Stopped(status)) => {
            let ends = does("end", &run.id);
            hears.note(&format!("the command goes on; {ends} ends it"));
            Ok(status)
        }
        Err(ended) => Err(ended.why(name)),
    }
}

/// Show what a command printed so far, and return how it is.
pub(super) async fn peek(server: &dyn Server, run: &Seen, shown: Shown) -> Result<RunNews, String> {
    let name = run.on.as_ref().map_or(&run.machine, |on| &on.name);
    let hears = Tells(name);
    let on_server = OnServer::new(server, &run.id, None, &hears);
    let news = on_server.peek(&shown).await;
    finish_soon(shown).await;
    news.map_err(|ended| ended.why(name))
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
        "the command changed {changed} file{s} there: {}. {} has them here, as --bring does at once",
        named(files.iter()),
        does("bring", id)
    ));
}

/// Have what a command changed here, and say what did not work. Returns what became of it.
pub(super) async fn bring(
    server: &dyn Server,
    request: BringRequest,
    name: &str,
) -> Result<Brought, String> {
    let hears = Tells(name);
    let again = does("bring", &request.run);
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
    if !brought.failed.is_empty() {
        hears.note(&format!("{again} tries that again"));
    }
    let left = brought.more_conflicts + brought.more_failed;
    if left > 0 {
        hears.note(&format!("{left} more files are as they were"));
    }
    if written == 0 && brought.conflicts.is_empty() && brought.failed.is_empty() {
        hears.note("nothing is different here");
    }
    Ok(brought)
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

//! A command on a machine with the input and output of this process. Bcode's server has it, so that it is
//! known there. This process does the same itself where that server is of an earlier version, cannot reach
//! the machine without the user, or is gone.
use super::{
    Begins, CANCEL_LIMIT, FIRST_TRIES, Failed, Hears, Input, Part, Run, Shown, Stream, There,
    UNREAD, pause, service,
};
use crate::{
    PLUGIN_ID,
    cli::until_its_end,
    placement::going::For,
    providers::{Host, Provider, call},
    rest,
};
use bcode_machine_models::{
    Machine,
    runs::{
        FollowRequest, InputRequest, InputTaken, RunId, RunNews, RunPosition, RunRequest, RunState,
        client as api,
    },
};
use bcode_plugin_sdk::ServiceError;
use futures_util::future::BoxFuture;
use std::{
    sync::{Mutex, PoisonError, atomic::AtomicBool},
    time::Duration,
};
use tokio::sync::watch;

/// How often the server hears that there is no input for now.
const NO_INPUT: Duration = Duration::from_secs(20);
/// How long to wait for news in one call.
const WAIT_MS: u32 = 10_000;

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
    /// The server could not begin it, so that it certainly did not begin.
    NotStarted,
    /// The server does not answer any more. This much was shown.
    Away([u64; 2]),
}

/// Who sees to the command.
enum By<'a> {
    Server(Box<OnServer<'a>>),
    /// This process, which has shown so much already.
    Itself(Run<'a>, [u64; 2]),
}

impl By<'_> {
    async fn follow(&self, shown: &Shown) -> Result<u8, Ended> {
        match self {
            Self::Server(server) => server.follow(shown).await,
            Self::Itself(run, at) => {
                let ended = run.follow(*at).await;
                ended.map(|end| end.status).map_err(|failed| {
                    let (Failed::Refused(why) | Failed::Lost(why)) = failed;
                    Ended::Failed(why)
                })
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
                    Some(input) => server.give(input).await,
                    None => Ok(()),
                }
            }
            Self::Itself(run, _) => match take() {
                Some(input) => input.give(&run.there).await,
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
            Self::Itself(run, _) => run.cancel_after(rest).await,
        }
    }

    async fn forget(&self) {
        match self {
            Self::Server(server) => drop(server.server.forget(server.id).await),
            Self::Itself(run, _) => drop(run.there.does("forget_run").await),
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
}

impl OnServer<'_> {
    /// Have the server begin it, and show what it prints until it ends.
    async fn follow(&self, shown: &Shown) -> Result<u8, Ended> {
        // The machine begins one with the same identifier only once, so this process may always go on.
        let first = self.server.start(self.request.clone()).await;
        let mut news = first.map_err(|_| Ended::NotStarted)?;
        let (mut at, mut problem) = ([0; 2], None);
        loop {
            if !matches!(news.run.state, RunState::Waiting | RunState::Preparing) {
                self.began.send_replace(true);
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
            let mut has_all = true;
            for (stream, part) in parts {
                let Some(part) = part else { continue };
                has_all = false;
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
            if has_all && service::is_over(news.run.state) {
                let why = news.run.detail.unwrap_or_default();
                return match (news.run.state, news.run.exit_code) {
                    (RunState::NotStarted, _) => Err(Ended::NotStarted),
                    (RunState::Ended, Some(status)) => Ok(status),
                    _ => Err(Ended::Failed(why)),
                };
            }
            news = self.news(at).await?;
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
            if service::is_over(news.run.state) && parts.iter().all(|part| part.is_none()) {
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
            if let Ok(mut runs) = self.server.follow(request).await {
                failures = 0;
                if let Some(news) = runs.pop() {
                    return Ok(news);
                }
            } else {
                failures += 1;
                if failures == FIRST_TRIES {
                    return Err(Ended::Away(at));
                }
                tokio::time::sleep(pause(failures)).await;
            }
        }
    }

    async fn give(&self, input: Input) -> Result<(), String> {
        let Input(mut parts, mut next) = input;
        let mut at = 0;
        loop {
            let part = match next.take() {
                Some(part) => Some(part),
                // The server would take silence for the end of this process.
                None => (tokio::time::timeout(NO_INPUT, parts.recv()).await)
                    .unwrap_or_else(|_| Some(Vec::new())),
            };
            let end = part.is_none();
            let part = part.unwrap_or_default();
            let after = at + part.len() as u64;
            let mut failures = 0;
            loop {
                let request = InputRequest {
                    id: self.id.to_owned(),
                    at,
                    bytes: part.clone(),
                    end,
                };
                match self.server.give_input(request).await {
                    Ok(taken) if taken.closed => return Ok(()),
                    Ok(taken) if taken.at >= after => break,
                    // There is no room yet.
                    Ok(_) => failures = 0,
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
                return Ok(());
            }
            at = after;
        }
    }

    async fn cancel_after(&self, rest: impl Future<Output = ()>) {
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
    let itself = |begins, at| {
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
        By::Itself(run, at)
    };
    let mut by = match server {
        Some(server) => By::Server(Box::new(OnServer {
            server,
            id: &id,
            request: RunRequest {
                id: id.clone(),
                machine: format!("{}/{}", provider.info.provider_id, machine.name),
                machine_id: Some(machine.id.clone()),
                command: command.to_owned(),
                folder: None,
                env: std::collections::BTreeMap::new(),
                input: begins.input,
                limit_seconds: None,
                wait_seconds: Some(0),
                unattended: false,
                session: None,
                group: None,
                wait_ms: WAIT_MS,
            },
            hears: &hears,
            began: watch::Sender::new(false),
        })),
        None => itself(Some(&begins), [0; 2]),
    };
    let (ended, is_stopped) = loop {
        let mut follows = Box::pin(by.follow(&shown));
        let ended = tokio::select! {
            biased;
            status = stopped() => {
                hears.note("ending the command there");
                tokio::select! {
                    () = by.cancel_after(async { drop((&mut follows).await) }) => {}
                    _ = stopped() => hears.note("the command may still run there"),
                }
                break (Ok(status), true);
            }
            ended = &mut follows => ended,
            problem = by.give(&input) => {
                by.cancel_after(async { drop((&mut follows).await) }).await;
                let why = format!("the command was ended, as its input broke off: {problem}");
                break (Err(why), false);
            }
            // It goes on when the machine does.
            why = until_its_end(provider, &machine, &used, false) => break (Err(why), false),
        };
        drop(follows);
        match ended {
            Ok(status) => {
                by.forget().await;
                break (Ok(status), false);
            }
            Err(Ended::Failed(why)) => break (Err(why), false),
            Err(Ended::NotStarted) => {
                by.forget().await;
                by = itself(Some(&begins), [0; 2]);
            }
            Err(Ended::Away(at)) => {
                hears.note("Bcode's server does not answer, so this goes on without it");
                by = itself(None, at);
            }
        }
    };
    drop(by);
    if is_stopped {
        // Whoever reads it may have stopped as well.
        let _ = tokio::time::timeout(Duration::from_secs(2), shown.finish()).await;
    } else {
        shown.finish().await;
    }
    ended
}

//! Commands on a machine that go on when the connection to it breaks.
//!
//! The machine keeps what a command prints and how it ended, see `runs.sh`. Whoever follows it reaches the
//! machine again and goes on where it was. A command has a name of its own, by which it starts only once.
//!
//! [`service`] has all commands of this computer, in Bcode's server. [`attached`] is one with the input and
//! output of this process.
mod attached;
mod folders;
mod listed;
mod owned;
pub mod service;

pub use attached::{FromHere, attached, from_here};
pub use listed::{Options, brief, is_like_id, is_on, machine, manage, named_like, unfinished};
#[cfg(feature = "tui")]
pub use listed::{one_line, short, word};

use crate::{
    again::WHICH_ONE,
    channel::{Channel, Line},
    cli::printable,
    providers::Provider,
    setup::quote,
};
use base64::Engine as _;
use bcode_machine_models::{Machine, MachineState};
use std::{
    io::Write,
    process::Stdio,
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{
        AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _,
        BufReader,
    },
    process::Child,
    sync::mpsc,
};

const SCRIPT: &str = include_str!("runs.sh");
/// The machine says every ten seconds that it is there, unless it sends something that is large.
const SILENCE: Duration = Duration::from_secs(40);
/// The same for a connection that only waits for the end, which says so every minute.
const LONG_SILENCE: Duration = Duration::from_mins(3);
/// How long it may take to reach it again. The first time has no limit, as somebody may have to sign in.
const REACHED: Duration = Duration::from_mins(3);
/// A connection that lasted so long was a good one.
const LASTED: Duration = Duration::from_mins(1);
/// How often a machine that did not answer yet is tried.
const FIRST_TRIES: u32 = 3;
/// Longest pause between attempts to reach it again.
const LONGEST_PAUSE: Duration = Duration::from_secs(30);
/// How long ending a command may take with a connection that begins for that. The command gets ten seconds
/// to end by itself.
const CANCEL_LIMIT: Duration = Duration::from_mins(1);
/// How long a machine may neither send nor take anything of something large.
const STALLED: Duration = Duration::from_mins(10);
/// How long the last output of a command that was ended may take.
const LAST_OUTPUT: Duration = Duration::from_secs(5);
const BROKE_OFF: &str = "the connection broke, and nobody knows how much of it arrived";
/// The exit status when Bcode fails, and not the command. OpenSSH has the same.
pub const FAILED: u8 = 255;
/// The exit status when nobody reads what a command prints any more, as if that signal had ended it.
const UNREAD: u8 = 128 + 13;

/// What defines the functions of `runs.sh`. A command is seen to by a copy of it.
fn script(does: &str) -> String {
    let script = format!("{WHICH_ONE}which_one={}\n{SCRIPT}", quote(WHICH_ONE));
    format!("{script}keeper={}\n{does}", quote(&script))
}

/// Which of the two streams of a command something is of.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Stream {
    Output,
    Errors,
}

/// A part of what a command printed.
struct Part {
    stream: Stream,
    /// How much of the stream came before.
    at: u64,
    bytes: Vec<u8>,
}

/// Where what a command prints goes. Writing may take as long as its reader wants, so that is done apart.
struct Shown(mpsc::Sender<Part>, std::thread::JoinHandle<()>);

impl Shown {
    fn to(
        mut output: impl Write + Send + 'static,
        mut errors: impl Write + Send + 'static,
    ) -> Self {
        let (sender, mut parts) = mpsc::channel::<Part>(4);
        let writes = std::thread::spawn(move || {
            while let Some(part) = parts.blocking_recv() {
                let to: &mut dyn Write = match part.stream {
                    Stream::Output => &mut output,
                    Stream::Errors => &mut errors,
                };
                if to.write_all(&part.bytes).and_then(|()| to.flush()).is_err() {
                    // Nobody reads any more, which whoever sends notices.
                    return;
                }
            }
        });
        Self(sender, writes)
    }

    /// Wait until all is written.
    async fn finish(self) {
        let Self(sender, writes) = self;
        drop(sender);
        let _ = tokio::task::spawn_blocking(|| writes.join()).await;
    }
}

/// Input as it comes, and what came of it already.
struct Input(mpsc::Receiver<Vec<u8>>, Option<Vec<u8>>);

impl Input {
    /// Returns nothing when there is none.
    async fn of(mut from: impl std::io::Read + Send + 'static) -> Option<Self> {
        /// A file or `/dev/null` answers at once.
        const MOMENT: Duration = Duration::from_millis(20);
        let (sender, mut parts) = mpsc::channel(4);
        // Reading may never end, and must not keep this process.
        std::thread::spawn(move || {
            let mut part = vec![0; 64 * 1024];
            while let Ok(size @ 1..) = from.read(&mut part) {
                if sender.blocking_send(part[..size].to_vec()).is_err() {
                    return;
                }
            }
        });
        match tokio::time::timeout(MOMENT, parts.recv()).await {
            Ok(None) => None,
            Ok(first) => Some(Self(parts, first)),
            Err(_) => Some(Self(parts, None)),
        }
    }

    /// Give it to the command, over a connection of its own once there is any or its end. Fails when nobody
    /// knows how much arrived. Until the first of it was sent, another connection does as well.
    /// With `is_told`, the machine hears over a further connection that all of it came, and ends the command when
    /// this one breaks before. Otherwise the command may take a break for the end of its input.
    async fn give(mut self, run: &There<'_>, is_told: bool) -> Result<(), String> {
        let mut next = match self.1.take() {
            Some(first) => Some(first),
            None => self.0.recv().await,
        };
        let mut failures = 0;
        let mut feeder = loop {
            match run.feeder(is_told).await {
                Ok(Some(feeder)) => break feeder,
                // It ended, or reads nothing.
                Ok(None) => return Ok(()),
                Err(Unfed::Broke) => return Err(BROKE_OFF.to_owned()),
                Err(Unfed::Again) => {
                    failures += 1;
                    tokio::time::sleep(pause(failures)).await;
                }
            }
        };
        let mut to = feeder.stdin.take();
        while let (Some(part), Some(to)) = (&next, &mut to) {
            if to.write_all(part).await.is_err() {
                break;
            }
            next = tokio::select! {
                next = self.0.recv() => next,
                // The command would take what it has for all of it.
                _ = feeder.wait() => break,
            };
        }
        let mut failures = 0;
        while is_told && next.is_none() && run.does("whole_input").await.is_none() {
            failures += 1;
            tokio::select! {
                _ = feeder.wait() => break,
                () = tokio::time::sleep(pause(failures)) => {}
            }
        }
        drop(to);
        match feeder.wait().await {
            // It succeeds also when the command does not want all of it.
            Ok(status) if status.success() => Ok(()),
            Ok(_) => Err(BROKE_OFF.to_owned()),
            Err(error) => Err(error.to_string()),
        }
    }
}

/// How long to wait after so many failures.
fn pause(failures: u32) -> Duration {
    LONGEST_PAUSE.min(Duration::from_secs(1 << failures.min(6)) / 2)
}

/// What a machine tells of a command.
#[derive(Debug, Eq, PartialEq)]
enum Told {
    Printed(Stream, Vec<u8>),
    /// So many bytes are not there any more.
    Skipped(Stream, u64),
    Ended(u8),
    /// How much it printed in all.
    Sizes([u64; 2]),
    /// Its time was over.
    Limit,
    /// It is not there, and nobody can tell how it ended.
    Lost,
    /// It was not started.
    Refused(String),
    /// Only that it is there.
    Nothing,
}

fn read(line: &[u8]) -> Option<Told> {
    let line = std::str::from_utf8(line).ok()?.trim_end();
    let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
    let stream = |word| match word {
        "o" => Some(Stream::Output),
        "e" => Some(Stream::Errors),
        _ => None,
    };
    Some(match word {
        "o" | "e" => {
            let part = base64::engine::general_purpose::STANDARD.decode(rest);
            Told::Printed(stream(word)?, part.ok()?)
        }
        "skipped" => {
            let (of, bytes) = rest.split_once(' ')?;
            Told::Skipped(stream(of)?, bytes.parse().ok()?)
        }
        "status" => Told::Ended(rest.parse().ok()?),
        "sizes" => {
            let (output, errors) = rest.split_once(' ')?;
            Told::Sizes([output.parse().ok()?, errors.parse().ok()?])
        }
        "limit" => Told::Limit,
        "lost" => Told::Lost,
        "refused" => Told::Refused(printable(rest)),
        _ => Told::Nothing,
    })
}

/// One command on one machine.
struct There<'a> {
    provider: &'a Provider<'a>,
    machine: &'a Machine,
    id: &'a str,
}

/// What a command begins with.
#[derive(Clone, Debug, Default)]
struct Begins {
    command: String,
    /// Sets what its environment has besides, as a shell reads it. It is written nowhere.
    environment: String,
    input: bool,
    /// Seconds that it may take.
    limit: Option<u64>,
    /// The directory there, if not the user's own.
    directory: Option<String>,
}

impl Begins {
    /// What begins it under this name, and the input of that.
    fn told(&self, id: &str) -> (String, String) {
        let input = if self.input { "1" } else { "" };
        let limit = self
            .limit
            .map_or_else(String::new, |limit| limit.to_string());
        let words = [id, input, &limit, self.directory.as_deref().unwrap_or("")];
        let begins = format!("begin_run {} && ", words.map(quote).join(" "));
        let environment = base64::engine::general_purpose::STANDARD.encode(&self.environment);
        // The last line tells that all of it arrived.
        (begins, format!("{environment}\n{}\nend", self.command))
    }
}

/// What something on a machine gets as input.
#[derive(Default)]
struct Gives {
    first: Vec<u8>,
    /// From where it is read next.
    then: Option<std::fs::File>,
}

/// Pass all of something on, and tell of every part.
async fn pass(
    mut from: impl AsyncRead + Unpin,
    to: &mut (impl AsyncWrite + Unpin),
    moves: impl Fn(),
) -> std::io::Result<()> {
    let mut part = vec![0; 64 << 10];
    loop {
        let size = from.read(&mut part).await?;
        if size == 0 {
            return Ok(());
        }
        to.write_all(&part[..size]).await?;
        moves();
    }
}

/// Following a command.
struct Run<'a> {
    /// A server that may still start this same ID after losing its reply.
    pending_server: Option<&'a dyn attached::Server>,
    there: There<'a>,
    /// Nothing when it began before.
    begins: Option<&'a Begins>,
    /// Where its output goes. Without that, it is only told how it ended.
    output: Option<&'a mpsc::Sender<Part>>,
    /// Told what is of interest beside that.
    hears: &'a dyn Hears,
    /// Whether somebody may have to sign in, so that the first answer can take as long as it wants.
    asks: bool,
    /// Set once Bcode ends it. Following it goes on then, for the last output.
    is_ending: &'a AtomicBool,
}

/// Whoever wants to know more of a command than its output.
trait Hears: Sync {
    fn note(&self, text: &str);
    /// The machine has it, and is reached now.
    fn is_there(&self) {}
    /// So much was printed until now.
    fn has(&self, _sizes: [u64; 2]) {}
    /// So many bytes of the output are not kept any more.
    fn skipped(&self, bytes: u64) {
        self.note(&format!(
            "{bytes} bytes that the command printed meanwhile are not kept any more"
        ));
    }
}

/// How a command ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct End {
    status: u8,
    /// As its time was over.
    is_limit: bool,
    /// How much it printed in all.
    sizes: [u64; 2],
    /// How much of that the machine does not have.
    missing: u64,
}

/// Why a command that ended with this status fails all the same: whoever reads its output would take it for
/// all.
fn is_cut(missing: u64, status: u8) -> String {
    format!(
        "at least {missing} bytes at the end of what the command printed are missing, as its machine does not \
         have them or cannot be reached; it ended with status {status}"
    )
}

/// Why nobody can tell how a command ended.
#[derive(Debug, Eq, PartialEq)]
enum Failed {
    /// The machine refused it, so it never began.
    Refused(String),
    /// It may have begun.
    Lost(String),
    /// Its machine does not run, which ended the command unless it was over. What it printed is still there.
    Stopped(String),
}

/// How following a command ended, other than with its end.
enum Broke {
    /// The output reader closed, even if the command has gone quiet.
    Unread,
    /// The connection did, with what it said.
    Connection(Option<String>),
    /// Going on is of no use.
    ForGood(Failed),
    /// The machine does not know how it ended.
    Lost,
}

/// Why a command got no input over a connection.
enum Unfed {
    /// Nothing was sent, so another one does as well.
    Again,
    /// An earlier one began to, and nobody knows how much arrived.
    Broke,
}

impl There<'_> {
    async fn channel(&self) -> Result<Channel, String> {
        let channels = &self.provider.channels;
        match channels.take(&self.machine.id) {
            Some(channel) => Ok(channel),
            None => channels.open(&self.provider.reach(&self.machine.id, false).await?),
        }
    }

    /// Have a connection to the machine that works. What begins after this has not begun before it.
    async fn reach(&self) -> Result<(), String> {
        /// One that was open may have ended without anybody noticing.
        const SOON: Duration = Duration::from_secs(10);
        let channels = &self.provider.channels;
        while let Some(mut channel) = channels.take(&self.machine.id) {
            if let Ok(Some(_)) = tokio::time::timeout(SOON, channel.run(":", b"")).await {
                channels.put(&self.machine.id, channel);
                return Ok(());
            }
        }
        let mut channel = self.channel().await?;
        let works = tokio::time::timeout(REACHED, channel.run(":", b"")).await;
        if let Ok(Some(_)) = works {
            channels.put(&self.machine.id, channel);
            return Ok(());
        }
        let why = channel.last_words().await;
        let why = why.map_or_else(String::new, |why| format!(": {why}"));
        Err(format!("{} cannot be reached{why}", self.machine.name))
    }

    /// A connection whose input the command gets. None when it does not want any.
    async fn feeder(&self, is_told: bool) -> Result<Option<Child>, Unfed> {
        let reach = self.provider.reach(&self.machine.id, false).await;
        let reach = reach.map_err(|_| Unfed::Again)?;
        let told = if is_told { " told" } else { "" };
        let feeds = script(&format!("feed_run {}{told}", self.id));
        let mut child = tokio::process::Command::new(&reach.program)
            .args(&reach.args)
            .arg(format!("sh -c {}", quote(&feeds)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| Unfed::Again)?;
        if let (Some(output), Some(input)) = (child.stdout.take(), &mut child.stdin) {
            let mut output = BufReader::new(output);
            // Whoever signs in may say something before.
            let is_open = async {
                let mut told = String::new();
                while output.read_line(&mut told).await.is_ok_and(|size| size > 0) {
                    if told.ends_with("begun\n") {
                        return Err(Unfed::Broke);
                    } else if told.ends_with("open\n") {
                        return Ok(true);
                    } else if told.ends_with("ready\n") && input.write_all(b"go\n").await.is_err() {
                        break;
                    }
                    told.clear();
                }
                Ok(false)
            };
            let is_open = tokio::time::timeout(REACHED, is_open).await;
            if is_open.map_err(|_| Unfed::Again)?? {
                // The machine tries whether this is still there.
                child.stdout = Some(output.into_inner());
                return Ok(Some(child));
            }
        }
        match child.wait().await {
            Ok(status) if status.success() => Ok(None),
            _ => Err(Unfed::Again),
        }
    }

    /// Have the machine do something, over a connection of its own. Returns whether that succeeded, and what it
    /// printed, which may not be more than `most` bytes.
    async fn talk(&self, does: &str, most: u64) -> Result<(bool, Vec<u8>), String> {
        let mut told = Vec::new();
        let done = self.exchange(does, Gives::default(), &mut told, most);
        Ok((done.await?, told))
    }

    /// The same with an input, and with somewhere to put what it prints. Neither has to fit into the memory.
    async fn exchange(
        &self,
        does: &str,
        gives: Gives,
        into: &mut (impl AsyncWrite + Unpin + Send),
        most: u64,
    ) -> Result<bool, String> {
        /// The last line has at most so many bytes, with the line break before it.
        const LAST: usize = 5;
        let name = &self.machine.name;
        let reach = self.provider.reach(&self.machine.id, false).await?;
        let failed = |error: std::io::Error| format!("could not run {}: {error}", reach.program);
        // The last line says that the connection held until then.
        let does = format!("({does}\n); printf '\\n%s\\n' \"$?\"\n");
        let mut child = tokio::process::Command::new(&reach.program)
            .args(&reach.args)
            .arg(format!("sh -c {}", quote(&does)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(failed)?;
        let (Some(mut to), Some(mut output), Some(errors)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(format!("could not run {}", reach.program));
        };
        let last_move = Mutex::new(Instant::now());
        let moves = || *last_move.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
        let gives = async {
            let Gives { first, then } = gives;
            // It may not want all of it.
            if pass(&*first, &mut to, moves).await.is_ok()
                && let Some(then) = then
            {
                let _ = pass(tokio::fs::File::from_std(then), &mut to, moves).await;
            }
            drop(to);
            Ok(())
        };
        let reads = async {
            let (mut size, mut last, mut part) = (0, Vec::new(), vec![0; 64 << 10]);
            loop {
                let read = output.read(&mut part).await.map_err(failed)?;
                if read == 0 {
                    return Ok((size, last));
                }
                moves();
                size += read as u64;
                if size > most.saturating_add(LAST as u64) {
                    return Err(format!("{name} sent more than {} MB", most >> 20));
                }
                last.extend_from_slice(&part[..read]);
                let whole = last.len().saturating_sub(LAST);
                let kept = |error| format!("could not keep what {name} sent: {error}");
                into.write_all(&last[..whole]).await.map_err(kept)?;
                last.drain(..whole);
            }
        };
        let mut said = Vec::new();
        let mut errors = errors.take(64 << 10);
        let complains = async {
            let _ = errors.read_to_end(&mut said).await;
            let _ = tokio::io::copy(errors.get_mut(), &mut tokio::io::sink()).await;
            Ok(())
        };
        let stalls = async {
            loop {
                let until = *last_move.lock().unwrap_or_else(PoisonError::into_inner) + STALLED;
                if until <= Instant::now() {
                    return;
                }
                tokio::time::sleep_until(until.into()).await;
            }
        };
        let (size, last) = tokio::select! {
            done = async { tokio::try_join!(reads, gives, complains) } => done?.0,
            () = stalls => {
                let minutes = STALLED.as_secs() / 60;
                return Err(format!("{name} did not answer for {minutes} minutes"));
            }
        };
        let ended = last.strip_suffix(b"\n").and_then(|told| {
            let at = told.iter().rposition(|byte| *byte == b'\n')?;
            let status = std::str::from_utf8(&told[at + 1..]).ok()?;
            Some((status.parse::<u8>().ok()?, at))
        });
        let said = String::from_utf8_lossy(&said);
        let said = said.lines().rev().find(|line| !line.trim().is_empty());
        let why = said.map_or_else(String::new, |said| format!(": {}", printable(said.trim())));
        let Some((status, at)) = ended else {
            return Err(format!("the connection to {name} ended{why}"));
        };
        let has_told = size > (last.len() - at) as u64;
        if status != 0 && !has_told {
            return Err(format!("{name} failed{why}"));
        }
        let ends = async {
            into.write_all(&last[..at]).await?;
            into.flush().await
        };
        ends.await
            .map_err(|error| format!("could not keep what {name} sent: {error}"))?;
        Ok(status == 0)
    }

    /// Whether its machine can still be reached some time, as far as its provider knows.
    async fn is_worth_it(&self) -> Result<(), Failed> {
        let name = &self.machine.name;
        // A provider that does not answer now may do so later.
        let Ok(now) = self.provider.look_up(&self.machine.id).await else {
            return Ok(());
        };
        let Some(now) = now else {
            let why = format!("{name} is gone, and the command with it");
            return Err(Failed::Lost(why));
        };
        let is_off = matches!(now.state, MachineState::Stopped | MachineState::Failed);
        if is_off && !self.provider.is_asleep(&now) {
            let status = self.provider.status(&now);
            return Err(Failed::Stopped(format!("{name} is {status}")));
        }
        Ok(())
    }

    /// Whether the machine heard that all of the input came, when whoever gave it is gone. A command that lacks
    /// some would wait for it for ever. Asks until the machine answers.
    async fn has_input(&self) -> bool {
        let mut failures = 0;
        loop {
            match self.does("tell_input").await.as_deref().map(str::trim) {
                Some("whole") => return true,
                Some("lacks") => return false,
                _ => failures += 1,
            }
            tokio::time::sleep(pause(failures)).await;
        }
    }

    /// End it with all that it started. Returns whether that is certain.
    async fn ends(&self) -> bool {
        let ended = self.does("end_run").await;
        ended.is_some_and(|told| told.contains("ended"))
    }

    /// Have the machine do something with it. Returns what it printed.
    async fn does(&self, what: &str) -> Option<String> {
        self.request(what, false, CANCEL_LIMIT).await
    }

    /// A terminal signal can kill every idle connection in the pool.
    /// Retry only the idempotent cancellation, bypassing the pool once.
    async fn cancel_retaining_id(&self) -> bool {
        for fresh in [false, true] {
            if self
                .request("cancel_run", fresh, CANCEL_LIMIT / 2)
                .await
                .is_some_and(|reply| reply.trim() == "ended")
            {
                return true;
            }
        }
        false
    }

    async fn request(&self, what: &str, fresh: bool, limit: Duration) -> Option<String> {
        let does = async {
            let mut channel = if fresh {
                let reach = self.provider.reach(&self.machine.id, false).await.ok()?;
                self.provider.channels.open(&reach).ok()?
            } else {
                self.channel().await.ok()?
            };
            let script = script(&format!("{what} {}", self.id));
            let (_, output) = channel.run(&script, b"").await?;
            self.provider.channels.put(&self.machine.id, channel);
            Some(String::from_utf8_lossy(&output).into_owned())
        };
        tokio::time::timeout(limit, does).await.ok()?
    }
}

impl Run<'_> {
    /// Start it unless it was, and pass on what it prints, from these bytes on, until it ends.
    async fn follow(&self, mut at: [u64; 2]) -> Result<End, Failed> {
        let machine = self.there.machine;
        let (mut failures, mut was_there) = (0, self.begins.is_none());
        loop {
            let mut is_there = false;
            let (before, began) = (at, Instant::now());
            let attempt = self.follow_once(was_there, &mut at, &mut is_there);
            let followed = match (self.pending_server, self.output) {
                (Some(_), Some(output)) => tokio::select! {
                    biased;
                    () = output.closed() => Err(Broke::Unread),
                    result = attempt => result,
                },
                _ => attempt.await,
            };
            let broke = match followed {
                Ok(end) => return Ok(end),
                Err(Broke::Unread) => {
                    self.cancel_after(std::future::ready(())).await;
                    return Ok(End {
                        status: UNREAD,
                        is_limit: false,
                        sizes: at,
                        missing: 0,
                    });
                }
                Err(Broke::ForGood(problem)) => return Err(problem),
                Err(Broke::Lost) => {
                    return Err(Failed::Lost(format!(
                        "{}: the command is not there any more, as after a restart, and nobody knows how it \
                         ended",
                        machine.name
                    )));
                }
                Err(Broke::Connection(why)) => why,
            };
            if at != before || is_there && began.elapsed() >= LASTED {
                failures = 0;
            }
            was_there |= is_there;
            failures += 1;
            let why = broke.map_or_else(String::new, |why| format!(": {why}"));
            // Without anybody who waits for an answer, it is tried for as long as there is a machine.
            if !was_there && self.asks && failures == FIRST_TRIES {
                return Err(Failed::Lost(format!(
                    "the connection to {} ended{why}",
                    machine.name
                )));
            }
            // Ctrl-C in a terminal ends the connection as well.
            if was_there && failures == 1 && !self.is_ending.load(Ordering::Relaxed) {
                self.hears.note(&format!(
                    "the connection broke{why}. The command goes on there; trying to reach it again"
                ));
            }
            tokio::time::sleep(pause(failures)).await;
            self.there.is_worth_it().await?;
        }
    }

    async fn follow_once(
        &self,
        has_begun: bool,
        at: &mut [u64; 2],
        is_there: &mut bool,
    ) -> Result<End, Broke> {
        let There { id, machine, .. } = self.there;
        let mut channel =
            (self.there.channel().await).map_err(|error| Broke::Connection(Some(error)))?;
        // One that was there begins no second time, whatever became of it.
        let begins = self.begins.filter(|_| !has_begun);
        let (begins, input) = begins.map_or_default(|begins| begins.told(id));
        let follows = match self.output {
            Some(_) => format!("follow_run {id} {} {}", at[0], at[1]),
            None => format!("watch_run {id}"),
        };
        let does = script(&format!("{begins}{follows}"));
        let (mut found, mut is_limit, mut sizes) = (None, false, None);
        if channel.begin(&does, input.as_bytes()).await.is_some() {
            loop {
                let silence = match (*is_there, has_begun || !self.asks) {
                    (true, _) if self.output.is_none() => Some(LONG_SILENCE),
                    (true, _) => Some(SILENCE),
                    (false, true) => Some(REACHED),
                    (false, false) => None,
                };
                let line = match channel.line_within(silence).await {
                    Some(Line::Printed(line)) => line,
                    Some(Line::Ended(_)) if found.is_some() => {
                        self.there.provider.channels.put(&machine.id, channel);
                        return found.unwrap_or(Err(Broke::Connection(None)));
                    }
                    _ => break,
                };
                let Some(told) = read(&line) else { continue };
                if !matches!(told, Told::Refused(_) | Told::Lost) && !*is_there {
                    *is_there = true;
                    self.hears.is_there();
                }
                let (stream, part) = match told {
                    Told::Printed(stream, part) => (stream, part),
                    Told::Skipped(stream, bytes) => {
                        at[stream as usize] += bytes;
                        self.hears.skipped(bytes);
                        continue;
                    }
                    Told::Ended(status) => {
                        let sizes = sizes.unwrap_or(*at);
                        let parts = sizes.into_iter().zip(*at);
                        found = Some(Ok(End {
                            status,
                            is_limit,
                            sizes,
                            missing: parts.map(|(size, at)| size.saturating_sub(at)).sum(),
                        }));
                        continue;
                    }
                    Told::Sizes(all) => {
                        sizes = Some(all);
                        self.hears.has(all);
                        continue;
                    }
                    Told::Limit => {
                        is_limit = true;
                        continue;
                    }
                    Told::Lost => {
                        found = Some(Err(Broke::Lost));
                        continue;
                    }
                    Told::Refused(why) => {
                        found = Some(Err(Broke::ForGood(Failed::Refused(format!(
                            "{}: {why}",
                            machine.name
                        )))));
                        continue;
                    }
                    Told::Nothing => continue,
                };
                let begin = at[stream as usize];
                at[stream as usize] += part.len() as u64;
                let part = Part {
                    stream,
                    at: begin,
                    bytes: part,
                };
                let Some(output) = self.output else { continue };
                output.send(part).await.map_err(|_| Broke::Unread)?;
            }
        }
        // What ended before the connection did has ended.
        match found {
            Some(found) => found,
            None => Err(Broke::Connection(channel.last_words().await)),
        }
    }

    /// End it with all that it started, and say so when it may still run. `rest` shows what it prints until
    /// then.
    async fn cancel_after(&self, rest: impl Future<Output = ()>) {
        self.is_ending.store(true, Ordering::Relaxed);
        if let Some(server) = self.pending_server {
            if !attached::cancel_uncertain(server, &self.there, self.hears).await {
                self.hears.note(&attached::uncertain(
                    self.there.id,
                    "Cancellation could not be confirmed",
                ));
            }
            return;
        }
        let ends = self.there.ends();
        let mut rest = std::pin::pin!(rest);
        let mut is_shown = false;
        let mut ends = std::pin::pin!(ends);
        let ended = loop {
            tokio::select! {
                ended = &mut ends => break ended,
                () = &mut rest, if !is_shown => is_shown = true,
            }
        };
        if ended {
            if !is_shown {
                let _ = tokio::time::timeout(LAST_OUTPUT, rest).await;
            }
            self.there.does("forget_run").await;
        } else {
            self.hears
                .note("the command may still run there, as it could not be ended");
        }
    }
}

#[cfg(all(test, unix))]
#[path = "runs_tests.rs"]
mod tests;

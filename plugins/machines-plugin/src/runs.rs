//! Commands on a machine that go on when the connection to it breaks.
//!
//! The machine keeps what a command prints and how it ended, see `runs.sh`. Whoever follows it reaches the
//! machine again and goes on where it was. A command has a name of its own, by which it starts only once.
use crate::{
    again::WHICH_ONE,
    channel::{Channel, Line},
    cli::{printable, until_its_end},
    placement::going::For,
    providers::Provider,
    rest,
    setup::quote,
};
use base64::Engine as _;
use bcode_machine_models::{Machine, MachineState};
use std::{io::Write, process::Stdio, time::Duration};
use tokio::{io::AsyncWriteExt as _, sync::mpsc};

const SCRIPT: &str = include_str!("runs.sh");
/// The machine says every ten seconds that it is there.
const SILENCE: Duration = Duration::from_secs(40);
/// How often a machine that did not answer yet is tried.
const FIRST_TRIES: u32 = 3;
/// Longest pause between attempts to reach it again.
const LONGEST_PAUSE: Duration = Duration::from_secs(30);
/// How long ending a command may take with a connection that begins for that.
const CANCEL_LIMIT: Duration = Duration::from_secs(30);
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

/// Where what a command prints goes. Writing may take as long as its reader wants, so that is done apart.
struct Shown(mpsc::Sender<(Stream, Vec<u8>)>, std::thread::JoinHandle<()>);

impl Shown {
    fn to(
        mut output: impl Write + Send + 'static,
        mut errors: impl Write + Send + 'static,
    ) -> Self {
        let (sender, mut parts) = mpsc::channel::<(Stream, Vec<u8>)>(4);
        let writes = std::thread::spawn(move || {
            while let Some((stream, part)) = parts.blocking_recv() {
                let to: &mut dyn Write = match stream {
                    Stream::Output => &mut output,
                    Stream::Errors => &mut errors,
                };
                if to.write_all(&part).and_then(|()| to.flush()).is_err() {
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

/// This process's input, as it comes.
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

    /// Give it to the command, over a connection of its own once there is any or its end. Goes on for ever
    /// when that went well.
    async fn give(mut self, run: &Run<'_>) -> String {
        let first = match self.1.take() {
            Some(first) => Some(first),
            None => self.0.recv().await,
        };
        let given = async {
            let reach = run.provider.reach(&run.machine.id, false).await?;
            let mut child = tokio::process::Command::new(&reach.program)
                .args(&reach.args)
                .arg(format!(
                    "sh -c {}",
                    quote(&script(&format!("feed_run {}", run.id)))
                ))
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .map_err(|error| format!("could not run {}: {error}", reach.program))?;
            let mut to = child.stdin.take();
            let mut next = first;
            while let (Some(part), Some(to)) = (&next, &mut to) {
                if to.write_all(part).await.is_err() {
                    break;
                }
                next = self.0.recv().await;
            }
            drop(to);
            let status = child.wait().await.map_err(|error| error.to_string())?;
            // It succeeds also when the command does not want all of it.
            (status.success().then_some(())).ok_or_else(|| "the connection broke".to_owned())
        };
        match given.await {
            Ok(()) => std::future::pending().await,
            Err(problem) => problem,
        }
    }
}

/// What a machine tells of a command.
#[derive(Debug, Eq, PartialEq)]
enum Told {
    Printed(Stream, Vec<u8>),
    /// So many bytes are not there any more.
    Skipped(Stream, u64),
    Ended(u8),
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
        "lost" => Told::Lost,
        "refused" => Told::Refused(printable(rest)),
        _ => Told::Nothing,
    })
}

/// One command on one machine.
struct Run<'a> {
    provider: &'a Provider<'a>,
    machine: &'a Machine,
    id: String,
    command: &'a str,
}

/// How following a command ended, other than with its end.
enum Broke {
    /// The connection did, with what it said.
    Connection(Option<String>),
    /// Going on is of no use.
    ForGood(String),
}

impl Run<'_> {
    fn note(&self, text: &str) {
        eprintln!("{}: {text}", self.machine.name);
    }

    async fn channel(&self) -> Result<Channel, String> {
        let channels = &self.provider.channels;
        match channels.take(&self.machine.id) {
            Some(channel) => Ok(channel),
            None => channels.open(&self.provider.reach(&self.machine.id, false).await?),
        }
    }

    /// Start it unless it was, and show what it prints until it ends. Returns its exit status.
    async fn follow(&self, has_input: bool, shown: &Shown) -> Result<u8, String> {
        let mut at = [0, 0];
        let (mut failures, mut was_there) = (0, false);
        loop {
            let mut is_there = false;
            let broke = match self
                .follow_once((has_input, was_there), shown, &mut at, &mut is_there)
                .await
            {
                Ok(status) => return Ok(status),
                Err(Broke::ForGood(problem)) => return Err(problem),
                Err(Broke::Connection(why)) => why,
            };
            if is_there {
                failures = 0;
            }
            was_there |= is_there;
            failures += 1;
            let why = broke.map_or_else(String::new, |why| format!(": {why}"));
            if !was_there && failures == FIRST_TRIES {
                return Err(format!(
                    "the connection to {} ended{why}",
                    self.machine.name
                ));
            }
            if was_there && failures == 1 {
                self.note(&format!(
                    "the connection broke{why}. The command goes on there; trying to reach it again"
                ));
            }
            tokio::time::sleep(LONGEST_PAUSE.min(Duration::from_secs(1 << failures.min(6)) / 2))
                .await;
            self.is_worth_it().await?;
        }
    }

    /// Whether its machine can still be reached some time, as far as its provider knows.
    async fn is_worth_it(&self) -> Result<(), String> {
        let name = &self.machine.name;
        // A provider that does not answer now may do so later.
        let Ok(now) = self.provider.look_up(&self.machine.id).await else {
            return Ok(());
        };
        let Some(now) = now else {
            return Err(format!("{name} is gone, and the command with it"));
        };
        let is_off = matches!(now.state, MachineState::Stopped | MachineState::Failed);
        if is_off && !self.provider.is_asleep(&now) {
            let status = self.provider.status(&now);
            return Err(format!("{name} is {status}, which ended the command"));
        }
        Ok(())
    }

    async fn follow_once(
        &self,
        (has_input, has_begun): (bool, bool),
        shown: &Shown,
        at: &mut [u64; 2],
        is_there: &mut bool,
    ) -> Result<u8, Broke> {
        let id = &self.id;
        let mut channel = (self.channel().await).map_err(|error| Broke::Connection(Some(error)))?;
        // One that was there begins no second time, whatever became of it.
        let begins = if has_begun {
            String::new()
        } else {
            let input = if has_input { "1" } else { "''" };
            format!("begin_run {id} {input} && ")
        };
        let does = script(&format!("{begins}follow_run {id} {} {}", at[0], at[1]));
        // The last line tells that all of it arrived.
        let command = format!("{}\nend", self.command);
        let mut found = None;
        if channel.begin(&does, command.as_bytes()).await.is_some() {
            loop {
                let line = tokio::time::timeout(SILENCE, channel.line()).await;
                let line = match line {
                    Ok(Some(Line::Printed(line))) => line,
                    Ok(Some(Line::Ended(_))) if found.is_some() => {
                        self.provider.channels.put(&self.machine.id, channel);
                        return found.unwrap_or(Err(Broke::Connection(None)));
                    }
                    _ => break,
                };
                let Some(told) = read(&line) else { continue };
                *is_there = true;
                let (stream, part) = match told {
                    Told::Printed(stream, part) => (stream, part),
                    Told::Skipped(stream, bytes) => {
                        at[stream as usize] += bytes;
                        self.note(&format!(
                            "{bytes} bytes that the command printed meanwhile are not kept any more"
                        ));
                        continue;
                    }
                    Told::Ended(status) => {
                        found = Some(Ok(status));
                        continue;
                    }
                    Told::Lost => {
                        found = Some(Err(Broke::ForGood(format!(
                            "{}: the command is not there any more, as after a restart, and nobody \
                             knows how it ended",
                            self.machine.name
                        ))));
                        continue;
                    }
                    Told::Refused(why) => {
                        found = Some(Err(Broke::ForGood(format!("{}: {why}", self.machine.name))));
                        continue;
                    }
                    Told::Nothing => continue,
                };
                at[stream as usize] += part.len() as u64;
                if shown.0.send((stream, part)).await.is_err() {
                    self.cancel().await;
                    return Ok(UNREAD);
                }
            }
        }
        // What ended before the connection did has ended.
        match found {
            Some(found) => found,
            None => Err(Broke::Connection(channel.last_words().await)),
        }
    }

    /// Have the machine do something with it. Returns what it printed.
    async fn does(&self, what: &str) -> Option<String> {
        let does = async {
            let mut channel = self.channel().await.ok()?;
            let script = script(&format!("{what} {}", self.id));
            let (_, output) = channel.run(&script, b"").await?;
            self.provider.channels.put(&self.machine.id, channel);
            Some(String::from_utf8_lossy(&output).into_owned())
        };
        tokio::time::timeout(CANCEL_LIMIT, does).await.ok()?
    }

    /// End it with all that it started, and say so when it may still run.
    async fn cancel(&self) {
        let ended = self.does("end_run").await;
        if ended.is_some_and(|told| told.contains("ended")) {
            self.does("forget_run").await;
        } else {
            self.note("the command may still run there, as it could not be ended");
        }
    }
}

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

/// Run a command line with this process's input and output, and return its exit status. When the connection
/// breaks, it is found again. When this process is interrupted or terminated, it ends there too.
///
/// # Errors
/// When it did not run to its end, as far as is known.
pub async fn attached(
    provider: &Provider<'_>,
    machine: &Machine,
    command: &str,
) -> Result<u8, String> {
    let shown = Shown::to(std::io::stdout(), std::io::stderr());
    run(provider, machine, command, std::io::stdin(), shown).await
}

async fn run(
    provider: &Provider<'_>,
    machine: &Machine,
    command: &str,
    input: impl std::io::Read + Send + 'static,
    shown: Shown,
) -> Result<u8, String> {
    rest::start_if_stopping(provider, machine).await?;
    let (used, machine) = rest::keep_running(provider, machine, For::Moment).await?;
    let run = Run {
        provider,
        machine: &machine,
        id: uuid::Uuid::new_v4().to_string(),
        command,
    };
    let input = Input::of(input).await;
    let has_input = input.is_some();
    let gives = async {
        match input {
            Some(input) => input.give(&run).await,
            None => std::future::pending().await,
        }
    };
    let ended = tokio::select! {
        biased;
        status = stopped() => {
            run.note("ending the command there");
            tokio::select! {
                () = run.cancel() => {}
                _ = stopped() => run.note("the command may still run there"),
            }
            return Ok(status);
        }
        ended = run.follow(has_input, &shown) => ended,
        problem = gives => {
            run.cancel().await;
            Err(format!("the command was ended, as its input broke off: {problem}"))
        }
        // It goes on when the machine does.
        why = until_its_end(provider, &machine, &used, false) => return Err(why),
    };
    if ended.is_ok() {
        shown.finish().await;
        run.does("forget_run").await;
    }
    ended
}

#[cfg(all(test, unix))]
#[path = "runs_tests.rs"]
mod tests;

//! One shell on a machine that runs command after command.
//!
//! Reaching a machine can take seconds, however short the command. A channel is reached once.
use crate::setup::quote;
use base64::Engine as _;
use bcode_machine_models::MachineCommand;
use std::{
    collections::BTreeMap,
    fmt::Write as _,
    process::Stdio,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWriteExt as _, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::watch,
    task::JoinHandle,
};

/// Larger input gets its own connection. The shell holds what it reads here in memory.
pub const MOST_INPUT: usize = 1 << 20;

/// Ends the input of a command, and with its status the output. The first is no base64.
const END: &str = "--bcode-end--";

/// Follows what a command prints as errors. No program prints this by itself.
const ERRORS_END: &[u8] = b"\x1ebcode-end\x1e";
/// Prints it.
pub const MARK_ERRORS: &str = r"printf '\036bcode-end\036' >&2";

/// Most bytes kept of what a connection complains about.
const MOST_WORDS: usize = 4096;

/// Where the errors of a command end in what was printed, if they do, and where the rest begins.
pub fn errors_end(printed: &[u8]) -> Option<(usize, usize)> {
    let mut places = printed.windows(ERRORS_END.len());
    let at = places.position(|place| place == ERRORS_END)?;
    Some((at, at + ERRORS_END.len()))
}

/// What shows errors, as they come.
type Shows = Box<dyn FnMut(&[u8]) + Send>;

/// Shows them to the user.
pub fn shows() -> Shows {
    Box::new(|part| {
        use std::io::Write as _;
        let mut stderr = std::io::stderr().lock();
        let _ = stderr.write_all(part).and_then(|()| stderr.flush());
    })
}

/// What a connection prints as errors: those of the commands, each of which ends with a mark, and
/// between them its own. While a command runs, all is shown. What the connection says when none does
/// is kept: it is only of interest when the next command fails for it.
pub struct Errors {
    state: Arc<Mutex<Heard>>,
    /// Counts the marks.
    ended: watch::Receiver<u64>,
    reader: JoinHandle<()>,
}

struct Heard {
    /// Nothing for a quiet connection, which keeps the last of everything.
    shows: Option<Shows>,
    in_command: bool,
    kept: Vec<u8>,
    /// May be the beginning of a mark.
    pending: Vec<u8>,
}

impl Heard {
    fn give(&mut self, part: &[u8]) {
        match &mut self.shows {
            Some(shows) if self.in_command => shows(part),
            _ => {
                self.kept.extend_from_slice(part);
                let more = self.kept.len().saturating_sub(MOST_WORDS);
                self.kept.drain(..more);
            }
        }
    }

    /// Returns how many commands ended with this.
    fn hear(&mut self, part: &[u8]) -> u64 {
        let mut ended = 0;
        self.pending.extend_from_slice(part);
        while let Some((at, next)) = errors_end(&self.pending) {
            let rest = self.pending.split_off(next);
            let before = std::mem::replace(&mut self.pending, rest);
            self.give(&before[..at]);
            self.in_command = false;
            ended += 1;
        }
        let begun = (1..ERRORS_END.len())
            .rev()
            .find(|size| self.pending.ends_with(&ERRORS_END[..*size]));
        let rest = (self.pending).split_off(self.pending.len() - begun.unwrap_or(0));
        let whole = std::mem::replace(&mut self.pending, rest);
        self.give(&whole);
        ended
    }
}

impl Errors {
    pub fn read(mut from: impl AsyncRead + Send + Unpin + 'static, shows: Option<Shows>) -> Self {
        let state = Arc::new(Mutex::new(Heard {
            shows,
            in_command: false,
            kept: Vec::new(),
            pending: Vec::new(),
        }));
        let (ends, ended) = watch::channel(0);
        let heard = Arc::clone(&state);
        let reader = tokio::spawn(async move {
            let mut part = [0; 4096];
            while let Ok(read @ 1..) = from.read(&mut part).await {
                let ended = lock(&heard).hear(&part[..read]);
                ends.send_modify(|count| *count += ended);
            }
            let mut heard = lock(&heard);
            let rest = std::mem::take(&mut heard.pending);
            heard.give(&rest);
        });
        Self {
            state,
            ended,
            reader,
        }
    }

    /// A command begins. If the connection ended before it, this shows what it said.
    pub fn begin(&self) {
        let mut heard = lock(&self.state);
        heard.in_command = true;
        if heard.shows.is_some() {
            let kept = std::mem::take(&mut heard.kept);
            heard.give(&kept);
        }
    }

    /// Wait until all that the command printed is shown.
    async fn command_ended(&mut self, before: u64) {
        let ended = self.ended.wait_for(|count| *count > before);
        let _ = tokio::time::timeout(LAST_WORDS, ended).await;
    }

    /// Wait for the rest after the connection ended. Something else may still hold it open. Returns
    /// the end of what was not shown.
    pub async fn finish(self) -> Vec<u8> {
        let _ = tokio::time::timeout(LAST_WORDS, self.reader).await;
        std::mem::take(&mut lock(&self.state).kept)
    }
}

/// How long the last words of a command or a connection may take.
const LAST_WORDS: Duration = Duration::from_secs(1);

fn lock(state: &Mutex<Heard>) -> MutexGuard<'_, Heard> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

pub struct Channel {
    /// Ends with the channel.
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    errors: Option<Errors>,
    /// How many commands had ended before the present one.
    before: u64,
}

/// What a command on a channel does next.
#[derive(Debug, Eq, PartialEq)]
pub enum Line {
    Printed(Vec<u8>),
    /// Whether it succeeded.
    Ended(bool),
}

/// A connection whose input and output somebody else has. It ends with this.
pub struct Held {
    child: Child,
    errors: Option<Errors>,
}

impl Held {
    /// The last line that a connection complained with before it ended, unless it was shown.
    pub async fn last_words(self) -> Option<String> {
        let Self { child, errors } = self;
        let words = errors?.finish().await;
        drop(child);
        let words = String::from_utf8_lossy(&words);
        let line = words.lines().rev().find(|line| !line.trim().is_empty())?;
        // Text from a machine must not control this terminal.
        Some(line.trim().replace(char::is_control, " "))
    }
}

impl Channel {
    pub fn open(reach: &MachineCommand) -> Result<Self, String> {
        Self::start(reach, "exec sh", Some(shows()))
    }

    /// One that leaves the terminal alone: it prints nothing there and asks nothing.
    pub fn open_quietly(reach: &MachineCommand) -> Result<Self, String> {
        Self::start(reach, "exec sh", None)
    }

    /// The input and output of one command that goes on, with what holds its connection. It leaves
    /// the terminal alone too.
    #[cfg(feature = "tui")]
    pub fn stream(
        reach: &MachineCommand,
        command: &str,
    ) -> Result<(ChildStdin, BufReader<ChildStdout>, Held), String> {
        let Self {
            child,
            stdin,
            stdout,
            errors,
            ..
        } = Self::start(reach, command, None)?;
        Ok((stdin, stdout, Held { child, errors }))
    }

    fn start(reach: &MachineCommand, run: &str, shows: Option<Shows>) -> Result<Self, String> {
        let failed = |error| format!("could not run {}: {error}", reach.program);
        let mut command = Command::new(&reach.program);
        command
            .args(&reach.args)
            .arg(run)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if shows.is_none() {
            command
                .env("SSH_ASKPASS_REQUIRE", "force")
                .env("SSH_ASKPASS", "false");
        }
        let mut child = command.spawn().map_err(failed)?;
        let errors = (child.stderr.take()).map(|stderr| Errors::read(stderr, shows));
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(format!("could not run {}", reach.program));
        };
        Ok(Self {
            child,
            stdin,
            stdout: BufReader::new(stdout),
            errors,
            before: 0,
        })
    }

    /// The last line that a connection complained with before it ended, unless it was shown.
    pub async fn last_words(self) -> Option<String> {
        let Self {
            child,
            stdin,
            stdout,
            errors,
            ..
        } = self;
        drop((stdin, stdout));
        Held { child, errors }.last_words().await
    }

    /// Run a command line with this input. Returns whether it succeeded and what it printed, or
    /// nothing when the connection ended. The channel is of no use then.
    pub async fn run(&mut self, command: &str, input: &[u8]) -> Option<(bool, Vec<u8>)> {
        let mut output = Vec::new();
        let succeeded = self.run_into(command, input, &mut output).await?;
        Some((succeeded, output))
    }

    /// The same, with what it printed so far in `output` for whoever stops waiting. The channel is of
    /// no use then either.
    pub async fn run_into(
        &mut self,
        command: &str,
        input: &[u8],
        output: &mut Vec<u8>,
    ) -> Option<bool> {
        self.begin(command, input).await?;
        loop {
            match self.line().await? {
                Line::Printed(line) => output.extend(line),
                Line::Ended(succeeded) => {
                    // Without the line break before the end mark.
                    output.pop();
                    return Some(succeeded);
                }
            }
        }
    }

    /// Begin a command line, for whoever wants what it prints as it comes.
    pub async fn begin(&mut self, command: &str, input: &[u8]) -> Option<()> {
        let script = script(command, input);
        self.before = self.errors.as_ref().map_or(0, |errors| {
            errors.begin();
            *errors.ended.borrow()
        });
        self.stdin.write_all(script.as_bytes()).await.ok()?;
        self.stdin.flush().await.ok()
    }

    /// The next line that the command printed, or its end, before which comes an additional line break.
    pub async fn line(&mut self) -> Option<Line> {
        self.line_within(None).await
    }

    /// The same, unless nothing at all arrives for so long. A long line may take longer.
    pub async fn line_within(&mut self, silence: Option<Duration>) -> Option<Line> {
        let mut line = Vec::new();
        while line.last() != Some(&b'\n') {
            let arrives = self.stdout.fill_buf();
            let part = match silence {
                Some(limit) => tokio::time::timeout(limit, arrives).await.ok()?,
                None => arrives.await,
            }
            .ok()?;
            if part.is_empty() {
                // What is not a whole line may be a part of one.
                return None;
            }
            let end = part.iter().position(|byte| *byte == b'\n');
            let size = end.map_or(part.len(), |end| end + 1);
            line.extend_from_slice(&part[..size]);
            self.stdout.consume(size);
        }
        let Some(status) = line.strip_prefix(END.as_bytes()) else {
            return Some(Line::Printed(line));
        };
        let succeeded = status.trim_ascii() == b"0";
        if let Some(errors) = &mut self.errors {
            errors.command_ended(self.before).await;
        }
        Some(Line::Ended(succeeded))
    }
}

fn script(command: &str, input: &[u8]) -> String {
    let command = quote(command);
    let mut script = if input.is_empty() {
        format!("sh -c {command} </dev/null\n")
    } else {
        // Without it the command would run on empty input, and might succeed.
        let mut script = format!(
            "if command -v base64 >/dev/null; then base64 -d 2>/dev/null <<'{END}' | sh -c {command}\n"
        );
        let input = base64::engine::general_purpose::STANDARD.encode(input);
        for start in (0..input.len()).step_by(76) {
            script.push_str(&input[start..input.len().min(start + 76)]);
            script.push('\n');
        }
        let _ = writeln!(
            script,
            "{END}\nelse echo 'this machine has no base64' >&2; (exit 127); fi"
        );
        script
    };
    let _ = writeln!(
        script,
        "s=$?; {MARK_ERRORS}; printf '\\n%s %s\\n' '{END}' \"$s\""
    );
    script
}

/// The idle channels to a provider's machines.
#[derive(Default)]
pub struct Channels {
    idle: Mutex<BTreeMap<String, Vec<Channel>>>,
    quiet: bool,
}

impl Channels {
    /// With channels that leave the terminal alone.
    #[cfg(feature = "tui")]
    pub fn quiet() -> Self {
        Self {
            quiet: true,
            ..Self::default()
        }
    }

    pub const fn are_quiet(&self) -> bool {
        self.quiet
    }

    pub fn open(&self, reach: &MachineCommand) -> Result<Channel, String> {
        if self.quiet {
            Channel::open_quietly(reach)
        } else {
            Channel::open(reach)
        }
    }

    /// Take a channel to this machine. Whoever does not finish with it does not put it back.
    pub fn take(&self, id: &str) -> Option<Channel> {
        self.idle.lock().ok()?.get_mut(id)?.pop()
    }

    pub fn put(&self, id: &str, channel: Channel) {
        if let Ok(mut channels) = self.idle.lock() {
            channels.entry(id.to_owned()).or_default().push(channel);
        }
    }

    /// End all that are idle, as the machine is about to.
    pub fn end(&self, id: &str) {
        if let Ok(mut channels) = self.idle.lock() {
            channels.remove(id);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn commands_follow_each_other_and_keep_their_input_and_output() {
        let reach = MachineCommand {
            program: "sh".to_owned(),
            args: vec!["-c".to_owned()],
        };
        let mut channel = Channel::open(&reach).expect("channel");
        let bytes: Vec<u8> = (0..200_000_u32).map(|n| n.to_le_bytes()[0]).collect();
        let mut run = async |command: &str, input: &[u8]| channel.run(command, input).await;
        assert_eq!(run("cat", &bytes).await, Some((true, bytes.clone())));
        // Neither ends the channel, nor does what is left of the input reach the next command.
        assert_eq!(
            run("printf 'a\\n'; exit 3", &bytes).await,
            Some((false, b"a\n".to_vec()))
        );
        assert_eq!(
            run("cat; echo \"it's\"", b"").await,
            Some((true, b"it's\n".to_vec()))
        );
        assert_eq!(run("exec true", b"x").await, Some((true, Vec::new())));
        assert_eq!(run("kill -9 $PPID", b"").await, None);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn errors_of_commands_are_shown_and_those_of_a_connection_only_when_it_failed() {
        let reach = MachineCommand {
            program: "sh".to_owned(),
            args: vec!["-c".to_owned()],
        };
        let shown = Arc::<Mutex<Vec<u8>>>::default();
        let to_test = || -> Shows {
            let shown = Arc::clone(&shown);
            Box::new(move |part| shown.lock().expect("shown").extend_from_slice(part))
        };
        let seen = || String::from_utf8(std::mem::take(&mut *shown.lock().expect("shown")));
        let mut channel = Channel::start(&reach, "exec sh", Some(to_test())).expect("channel");
        let ran = channel.run("printf 'no line break' >&2; exit 3", b"").await;
        assert_eq!(ran, Some((false, Vec::new())));
        assert_eq!(seen().as_deref(), Ok("no line break"));
        // It is stopped while nobody uses it. The next one that tries fails for that.
        let later = "(sleep 0.2; echo 'Broken pipe' >&2; kill -9 $PPID) >/dev/null &";
        assert!(channel.run(later, b"").await.expect("ran").0);
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(seen().as_deref(), Ok(""));
        assert_eq!(channel.run("true", b"").await, None);
        assert_eq!(channel.last_words().await, None);
        assert_eq!(seen().as_deref(), Ok("Broken pipe\n"));
        // One that ends with its command tells all, and a quiet one tells it to whoever asks.
        for shows in [Some(to_test()), None] {
            let is_quiet = shows.is_none();
            let mut channel = Channel::start(&reach, "exec sh", shows).expect("channel");
            assert!(channel.run("echo before >&2", b"").await.expect("ran").0);
            assert_eq!(channel.run("echo why >&2; kill -9 $PPID", b"").await, None);
            let words = channel.last_words().await;
            assert_eq!(words.as_deref(), is_quiet.then_some("why"));
            let all = if is_quiet { "" } else { "before\nwhy\n" };
            assert_eq!(seen().as_deref(), Ok(all));
        }
    }

    #[test]
    fn a_mark_is_found_however_it_arrives() {
        let shown = Arc::<Mutex<Vec<u8>>>::default();
        let sink = Arc::clone(&shown);
        let mut heard = Heard {
            shows: Some(Box::new(move |part| {
                sink.lock().expect("shown").extend(part);
            })),
            in_command: true,
            kept: Vec::new(),
            pending: Vec::new(),
        };
        let printed = [b"a\x1eb\x1ebcode", ERRORS_END, b"after"].concat();
        let ended: u64 = printed.iter().map(|byte| heard.hear(&[*byte])).sum();
        assert_eq!(ended, 1);
        assert_eq!(*shown.lock().expect("shown"), b"a\x1eb\x1ebcode");
        assert_eq!(heard.kept, b"after");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_command_does_not_run_without_its_input() {
        let directory = tempfile::tempdir().expect("directory");
        std::os::unix::fs::symlink("/bin/sh", directory.path().join("sh")).expect("shell");
        let reach = MachineCommand {
            program: "/bin/sh".to_owned(),
            args: vec![
                "-c".to_owned(),
                format!("PATH='{}'; eval \"$0\"", directory.path().display()),
            ],
        };
        let mut channel = Channel::open(&reach).expect("channel");
        let answer = channel.run("sh -s", b"exit 0").await;
        assert_eq!(answer, Some((false, Vec::new())));
        assert_eq!(channel.run("exit 0", b"").await, Some((true, Vec::new())));
    }
}

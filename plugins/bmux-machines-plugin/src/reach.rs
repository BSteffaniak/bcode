//! One command on a computer, by `bmux remote exec`.
//!
//! Each command has an identifier of its own, which `bmux` runs at most once. When the connection is
//! lost, the computer is asked by it what became of the command. Nothing is ever started again here.
//!
//! A terminal ends with its connection, so that nobody waits in front of one for that answer.
use crate::{bmux::Place, program::Program};
use serde::Deserialize;
use std::{process::Stdio, time::Duration};
use tokio::{
    process::Command,
    time::{Instant, sleep, timeout_at},
};

/// What `ssh` returns when it failed itself, rather than the command, and `bmux` too.
const OWN_FAILURE: u8 = 255;
/// Added to the signal that ended a command, as shells do.
const SIGNALLED: u8 = 128;
/// A shell there, for whoever gives no command.
const SHELL: &str = r#"exec "${SHELL:-sh}" -l"#;

/// How a command is, as `bmux` tells it.
#[derive(Debug, Deserialize, PartialEq)]
#[serde(tag = "state", rename_all = "kebab-case")]
enum State {
    Exited {
        code: i32,
    },
    Signalled {
        signal: i32,
    },
    Running,
    /// Nothing ran by that identifier.
    None,
    Lost,
    /// Also what a later `bmux` may say: whatever it is, nobody knows that the command ended well.
    #[serde(other)]
    Other,
}

/// What `bmux` writes when a command has ended, or did not run.
#[derive(Debug, Deserialize)]
struct Told {
    #[serde(flatten)]
    state: State,
    /// Why it did not run.
    #[serde(default)]
    why: Option<String>,
}

/// For what reasons a computer that runs no command may still show its panes.
const STILL_CONNECTS: [&str; 3] = ["too-old", "not-allowed", "turned-off"];

/// A computer, with the `bmux` that reaches it.
pub struct Reach {
    program: Program,
    place: Place,
    /// Whether a command has the terminal of this process.
    terminal: bool,
    /// How long the computer is asked what became of a command. It ends one within a minute after the
    /// connection is lost.
    pub asks_for: Duration,
    /// Between two questions.
    pub pause: Duration,
}

impl Reach {
    pub fn new(program: impl Into<Program>, place: Place, terminal: bool) -> Self {
        Self {
            program: program.into(),
            place,
            terminal,
            asks_for: Duration::from_secs(90),
            pause: Duration::from_secs(2),
        }
    }

    /// Run a command line there with this process's input and output, and return its exit code.
    pub async fn run(&self, command: Option<&str>) -> u8 {
        self.go(command).await.unwrap_or_else(|error| {
            eprintln!("bcode: {error}");
            OWN_FAILURE
        })
    }

    async fn go(&self, command: Option<&str>) -> Result<u8, String> {
        let private = tempfile::Builder::new().prefix("bcode-bmux-").tempdir();
        let private = private.map_err(|error| format!("could not make a directory: {error}"))?;
        let result = private.path().join("result.json");
        let id = format!("bcode-{}", uuid::Uuid::new_v4());
        // Before there is a command that they could miss.
        let mut asked_to_end = signals::Signals::new();
        let mut bmux = Command::from(self.program.command());
        bmux.args(["remote", "exec"])
            .args(self.terminal.then_some("--terminal"))
            .args(["--id", &id, "--result"])
            .arg(&result)
            .args(self.place.words())
            .args(["--", "sh", "-c", command.unwrap_or(SHELL)]);
        asked_to_end.set_apart(&mut bmux);
        let mut child = bmux
            .spawn()
            .map_err(|error| format!("could not run bmux: {error}"))?;
        let guard = signals::Guard::of(&child, private.path());
        let mut is_ended = false;
        let status = loop {
            tokio::select! {
                status = child.wait() => break status,
                pass_on = asked_to_end.next() => {
                    is_ended = true;
                    if let Some(signal) = pass_on {
                        signals::pass_on(signal, &child);
                    }
                }
            }
        };
        guard.dismiss();
        let status = status.map_err(|error| format!("could not wait for bmux: {error}"))?;
        let code = status.code().and_then(|code| u8::try_from(code).ok());
        let told = std::fs::read(&result).ok();
        let told = told.and_then(|text| serde_json::from_slice::<Told>(&text).ok());
        let host = &self.place.name;
        if let Some(told) = told.filter(|told| told.state != State::Lost) {
            // `bmux` said on standard error what there is to say.
            let why = told.why.filter(|_| self.terminal);
            if why.is_some_and(|why| STILL_CONNECTS.contains(&&*why)) {
                eprintln!("bcode: `bmux connect {host}` still works");
            }
            return Ok(code.unwrap_or(OWN_FAILURE));
        }
        if is_ended {
            return Err(format!(
                "the connection to {host} was lost while the command was to end; it is ended there \
                 within a minute"
            ));
        }
        if self.terminal {
            return Err(format!(
                "the connection to {host} was lost; what had this terminal there ends within a \
                 minute, and agents work on"
            ));
        }
        eprintln!("bcode: the connection to {host} was lost; asking what became of the command");
        tokio::select! {
            became = self.ask(&id) => self.after_a_loss(became.as_ref(), &id),
            _ = asked_to_end.next() => Err("nobody waits for the answer any more".to_owned()),
        }
    }

    /// What became of the command, once that is certain.
    async fn ask(&self, id: &str) -> Option<State> {
        let until = Instant::now() + self.asks_for;
        loop {
            let state = timeout_at(until, result(&self.program, &self.place, id)).await;
            match state.ok().flatten() {
                None | Some(State::Running | State::Lost) => {}
                state => return state,
            }
            if Instant::now() + self.pause >= until {
                return None;
            }
            sleep(self.pause).await;
        }
    }

    fn after_a_loss(&self, became: Option<&State>, id: &str) -> Result<u8, String> {
        let host = &self.place.name;
        match became {
            // The end of its output may be missing, which must not pass for all of it.
            Some(State::Exited { code: 0 }) => Err(format!(
                "the command succeeded on {host}, but the end of its output may be missing here"
            )),
            Some(State::Exited { code }) => {
                eprintln!("bcode: the command ended on {host} with {code}");
                Ok(u8::try_from(*code).unwrap_or(OWN_FAILURE))
            }
            Some(State::Signalled { signal }) => {
                eprintln!("bcode: the command was ended on {host} by signal {signal}");
                Ok(u8::try_from(*signal).map_or(OWN_FAILURE, |it| SIGNALLED.saturating_add(it)))
            }
            Some(State::None) => Err(format!("the command never ran on {host}")),
            _ => Err(format!(
                "nobody knows what became of the command, which may still run on {host}; \
                 `bmux remote result {host} {id}` asks again"
            )),
        }
    }
}

/// How the computer says that a command is, if it answers.
async fn result(program: &Program, place: &Place, id: &str) -> Option<State> {
    let output = Command::from(program.command())
        .args(["remote", "result"])
        .args(place.words())
        .args([id, "--json"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .ok()?;
    serde_json::from_slice(&output.stdout).ok()
}

/// How this process is asked to end, and what sees to `bmux` when it is killed instead.
#[cfg(unix)]
mod signals {
    use rustix::process::Signal as Kind;
    use signal_hook::{consts::SIGINT, iterator::SignalsInfo, iterator::exfiltrator::WithOrigin};
    use std::{
        path::Path,
        process::{Child as Guarding, Command, Stdio},
    };
    use tokio::{
        process::Child,
        signal::unix::{Signal, SignalKind, signal},
        sync::mpsc::{UnboundedReceiver, unbounded_channel},
    };

    /// Waits until nobody holds its input any more, which is when `bcode` was killed.
    /// `bmux` still writes how the command ended, for which it waits a few seconds.
    const GUARD: &str = r#"cat >/dev/null; kill -TERM "$1"
for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15; do kill -0 "$1" 2>/dev/null || break; sleep 1; done
rm -rf "$2""#;

    /// What asks this process to end is passed on to `bmux` once. The second time, that kills the
    /// command.
    pub struct Signals {
        /// Whether another process sent it to this one, rather than the terminal to all in front of it.
        interrupt: Option<UnboundedReceiver<bool>>,
        hangup: Option<Signal>,
        terminate: Option<Signal>,
        /// Whether `bmux` is with this process in the foreground of a terminal, which sends the first
        /// two to both. Apart from it, `bmux` could not read from there.
        shares_terminal: bool,
    }

    impl Signals {
        pub fn new() -> Self {
            let listen = |kind| signal(kind).ok();
            Self {
                interrupt: interrupts(),
                hangup: listen(SignalKind::hangup()),
                terminate: listen(SignalKind::terminate()),
                shares_terminal: is_in_foreground(),
            }
        }

        /// Have what is sent to all processes of this one's group reach `bmux` from here alone.
        pub fn set_apart(&self, bmux: &mut tokio::process::Command) {
            if !self.shares_terminal {
                bmux.process_group(0);
            }
        }

        /// Returns when this process is to end, with what `bmux` has to be sent.
        pub async fn next(&mut self) -> Option<Kind> {
            let by_terminal = |kind| (!self.shares_terminal).then_some(kind);
            tokio::select! {
                was_sent = interrupted(&mut self.interrupt) => {
                    if was_sent { Some(Kind::INT) } else { by_terminal(Kind::INT) }
                }
                () = come(&mut self.hangup) => by_terminal(Kind::HUP),
                () = come(&mut self.terminate) => Some(Kind::TERM),
            }
        }
    }

    /// Every interrupt, with whether a process sent it. Only Linux tells: macOS names a sender for the
    /// key too, so there each counts as the terminal's, and none reaches `bmux` twice.
    fn interrupts() -> Option<UnboundedReceiver<bool>> {
        let mut signals = SignalsInfo::<WithOrigin>::new([SIGINT]).ok()?;
        let (sender, interrupts) = unbounded_channel();
        std::thread::spawn(move || {
            for origin in signals.forever() {
                let was_sent = cfg!(target_os = "linux")
                    && origin.process.is_some_and(|sender| sender.pid > 0);
                if sender.send(was_sent).is_err() {
                    return;
                }
            }
        });
        Some(interrupts)
    }

    async fn interrupted(interrupts: &mut Option<UnboundedReceiver<bool>>) -> bool {
        if let Some(interrupts) = interrupts
            && let Some(was_sent) = interrupts.recv().await
        {
            return was_sent;
        }
        std::future::pending().await
    }

    fn is_in_foreground() -> bool {
        let terminal = std::fs::File::open("/dev/tty").ok();
        let group = terminal.and_then(|it| rustix::termios::tcgetpgrp(it).ok());
        group == Some(rustix::process::getpgrp())
    }

    async fn come(signal: &mut Option<Signal>) {
        if let Some(signal) = signal
            && signal.recv().await.is_some()
        {
            return;
        }
        std::future::pending::<()>().await;
    }

    /// Have `bmux` end the command there.
    pub fn pass_on(signal: Kind, child: &Child) {
        let id = child.id().and_then(|id| i32::try_from(id).ok());
        if let Some(id) = id.and_then(rustix::process::Pid::from_raw) {
            let _ = rustix::process::kill_process(id, signal);
        }
    }

    /// Whoever stops waiting kills this process, which it cannot pass on itself.
    pub struct Guard(Option<Guarding>);

    impl Guard {
        pub fn of(child: &Child, private: &Path) -> Self {
            use std::os::unix::process::CommandExt as _;
            let guard = child.id().and_then(|id| {
                Command::new("sh")
                    .args(["-c", GUARD, "sh", &id.to_string()])
                    .arg(private)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    // Ctrl-C is not for it.
                    .process_group(0)
                    .spawn()
                    .ok()
            });
            Self(guard)
        }

        /// Nothing is left to guard.
        pub fn dismiss(self) {
            if let Some(mut guard) = self.0 {
                // Its input is still open, so that it has done nothing.
                let _ = guard.kill();
                let _ = guard.wait();
            }
        }
    }
}

#[cfg(not(unix))]
mod signals {
    use std::path::Path;
    use tokio::process::Child;

    pub struct Signals;

    impl Signals {
        pub const fn new() -> Self {
            Self
        }

        pub const fn set_apart(&self, _bmux: &mut tokio::process::Command) {}

        /// The console tells `bmux` itself.
        pub async fn next(&mut self) -> Option<()> {
            if tokio::signal::ctrl_c().await.is_err() {
                std::future::pending::<()>().await;
            }
            None
        }
    }

    pub const fn pass_on(_signal: (), _child: &Child) {}

    pub struct Guard;

    impl Guard {
        pub const fn of(_child: &Child, _private: &Path) -> Self {
            Self
        }

        pub fn dismiss(self) {}
    }
}

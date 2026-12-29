//! One command on a computer, by `bmux remote exec`.
//!
//! Each command has an identifier of its own, which `bmux` runs at most once. When the connection is
//! lost, the computer is asked by it what became of the command. Nothing is ever started again here.
use serde::Deserialize;
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    process::Command,
    time::{Instant, sleep, timeout},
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

/// A computer, with the `bmux` that reaches it.
pub struct Reach {
    program: PathBuf,
    host: String,
    /// How long the computer is asked what became of a command. It ends one within a minute after the
    /// connection is lost.
    pub asks_for: Duration,
    /// Between two questions.
    pub pause: Duration,
}

impl Reach {
    pub fn new(program: impl Into<PathBuf>, host: &str) -> Self {
        Self {
            program: program.into(),
            host: host.to_owned(),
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
        let mut child = Command::new(&self.program)
            .args(["remote", "exec", "--id", &id, "--result"])
            .arg(&result)
            .args([&self.host, "--", "sh", "-c", command.unwrap_or(SHELL)])
            .spawn()
            .map_err(|error| format!("could not run bmux: {error}"))?;
        let guard = signals::Guard::of(&child, private.path());
        let mut is_ended = false;
        let status = loop {
            tokio::select! {
                status = child.wait() => break status,
                pass_on = asked_to_end.next() => {
                    is_ended = true;
                    if pass_on {
                        signals::end(&child);
                    }
                }
            }
        };
        guard.dismiss();
        let status = status.map_err(|error| format!("could not wait for bmux: {error}"))?;
        let code = status.code().and_then(|code| u8::try_from(code).ok());
        let told = std::fs::read(&result).ok();
        let told = told.and_then(|text| serde_json::from_slice(&text).ok());
        if !matches!(told, None | Some(State::Lost)) {
            // `bmux` said on standard error what there is to say.
            return Ok(code.unwrap_or(OWN_FAILURE));
        }
        if is_ended {
            return Err(format!(
                "the connection to {} was lost while the command was to end; it is ended there \
                 within a minute",
                self.host
            ));
        }
        eprintln!(
            "bcode: the connection to {} was lost; asking what became of the command",
            self.host
        );
        tokio::select! {
            became = self.ask(&id) => self.after_a_loss(became.as_ref(), &id),
            _ = asked_to_end.next() => Err("nobody waits for the answer any more".to_owned()),
        }
    }

    /// What became of the command, once that is certain.
    async fn ask(&self, id: &str) -> Option<State> {
        let until = Instant::now() + self.asks_for;
        loop {
            let state = timeout(self.asks_for, result(&self.program, &self.host, id)).await;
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
        let host = &self.host;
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
async fn result(program: &Path, host: &str, id: &str) -> Option<State> {
    let output = Command::new(program)
        .args(["remote", "result", host, id, "--json"])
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
    use std::{
        path::Path,
        process::{Child as Guarding, Command, Stdio},
    };
    use tokio::{
        process::Child,
        signal::unix::{Signal, SignalKind, signal},
    };

    /// Waits until nobody holds its input any more, which is when `bcode` was killed.
    /// `bmux` still writes how the command ended, for which it waits a few seconds.
    const GUARD: &str = r#"cat >/dev/null; kill -TERM "$1"
for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15; do kill -0 "$1" 2>/dev/null || break; sleep 1; done
rm -rf "$2""#;

    pub struct Signals {
        /// The terminal sends these to `bmux` too.
        both: [Option<Signal>; 2],
        only_here: Option<Signal>,
    }

    impl Signals {
        pub fn new() -> Self {
            let listen = |kind| signal(kind).ok();
            Self {
                both: [
                    listen(SignalKind::interrupt()),
                    listen(SignalKind::hangup()),
                ],
                only_here: listen(SignalKind::terminate()),
            }
        }

        /// Returns when this process is to end, and whether `bmux` has to be told.
        pub async fn next(&mut self) -> bool {
            let [interrupt, hangup] = &mut self.both;
            tokio::select! {
                () = come(interrupt) => false,
                () = come(hangup) => false,
                () = come(&mut self.only_here) => true,
            }
        }
    }

    async fn come(signal: &mut Option<Signal>) {
        if let Some(signal) = signal
            && signal.recv().await.is_some()
        {
            return;
        }
        std::future::pending::<()>().await;
    }

    /// Ask `bmux` to end the command there.
    pub fn end(child: &Child) {
        let id = child.id().and_then(|id| i32::try_from(id).ok());
        if let Some(id) = id.and_then(rustix::process::Pid::from_raw) {
            let _ = rustix::process::kill_process(id, rustix::process::Signal::TERM);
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

        /// The console tells `bmux` itself.
        pub async fn next(&mut self) -> bool {
            if tokio::signal::ctrl_c().await.is_err() {
                std::future::pending::<()>().await;
            }
            false
        }
    }

    pub const fn end(_child: &Child) {}

    pub struct Guard;

    impl Guard {
        pub const fn of(_child: &Child, _private: &Path) -> Self {
            Self
        }

        pub fn dismiss(self) {}
    }
}

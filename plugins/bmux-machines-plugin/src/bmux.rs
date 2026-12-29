//! The installed `bmux`, the computers that it knows, and what they are as machines.
//!
//! Everything goes through the program and its `--json` output.
use bcode_machine_models::{
    Ability, AccountCheck, Machine, MachineCommand, MachineProviderInfo, MachineState, Offers,
    existing_offers,
};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use std::{
    fmt::Write as _,
    io::Read as _,
    path::PathBuf,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// How long `bmux` may take for what it has at hand. It waits for its own plugins for 5 seconds.
const AT_HAND: Duration = Duration::from_secs(7);
/// How long it may take to ask computers, for which it gives them 8 seconds.
const ASKING: Duration = Duration::from_secs(12);
/// How long one computer has to answer.
const ANSWER: Duration = Duration::from_secs(8);
/// How often a program that runs is looked at.
const PAUSE: Duration = Duration::from_millis(10);

/// The source of the computers that were paired.
const PAIRED: &str = "saved";
/// The source of those that `ssh` reaches. Bcode's own provider for these reads the same list.
const SSH: &str = "ssh";
/// Never the identifier of a command, so that asking for it only tells whether a computer answers.
const NO_COMMAND: &str = "bcode-asks-whether-you-answer";

/// Why an operation failed.
#[derive(Debug)]
pub struct Failure {
    /// Stable identifier.
    pub code: &'static str,
    /// What happened, for the user.
    pub message: String,
}

impl Failure {
    fn new(message: impl Into<String>) -> Self {
        Self {
            code: "bmux_failed",
            message: message.into(),
        }
    }
}

/// Why `bmux` did not tell which computers it knows.
#[derive(Debug, Eq, PartialEq)]
enum Silent {
    Missing,
    TooOld,
    Failed(String),
}

impl Silent {
    fn told(self) -> String {
        match self {
            Self::Missing => "install bmux to use the computers that it connects to: \
                              https://github.com/BSteffaniak/bmux"
                .to_owned(),
            Self::TooOld => {
                "the bmux here is too old to run commands on other computers; update it".to_owned()
            }
            Self::Failed(why) => format!("bmux does not work: {why}"),
        }
    }
}

impl From<Silent> for Failure {
    fn from(silent: Silent) -> Self {
        Self::new(silent.told())
    }
}

/// A computer, as `bmux remote hosts --json` tells of it. What is absent is not known.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(default)]
pub struct Host {
    /// What `bmux` takes for it. It is passed on as it is.
    pub name: String,
    source: String,
    #[serde(rename = "host_key")]
    key: Option<String>,
    online: Option<bool>,
    system: Option<String>,
    may_run: Option<bool>,
    role: Option<String>,
    problem: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Hosts {
    hosts: Vec<Host>,
    problems: Vec<String>,
}

impl Host {
    /// What stays when it gets another name: made of the key by which `bmux` recognises it, wherever
    /// it is and whatever the way there. One without a key is told apart by who knows it, and its name.
    pub fn id(&self) -> String {
        let parts = self.key.as_deref().map_or_else(
            || {
                let prefix = format!("{}:", self.source);
                let name = self.name.strip_prefix(&prefix).unwrap_or(&self.name);
                ["name", &self.source, name]
            },
            |key| ["key", key, ""],
        );
        let digest = Sha256::digest(parts.join("\0"));
        let mut id = "bmux-".to_owned();
        for byte in digest.iter().take(16) {
            let _ = write!(id, "{byte:02x}");
        }
        id
    }

    /// Why it cannot be used however well it answers.
    fn refusal(&self) -> Option<String> {
        if self.may_run == Some(false) {
            return Some(if self.role.as_deref() == Some("view-only") {
                "this device may only look there; on it, `bmux remote role DEVICE full` changes that"
                    .to_owned()
            } else {
                "it lets this device run no commands (`remote.commands` or the role of the device \
                 there)"
                    .to_owned()
            });
        }
        (self.system.as_deref() == Some("windows"))
            .then(|| "it has Windows, on which Bcode cannot be a machine's".to_owned())
    }

    fn machine(&self) -> Machine {
        let refusal = self.refusal();
        let (state, detail) = if self.online == Some(false) {
            let why = self.problem.clone();
            (
                MachineState::Stopped,
                Some(why.unwrap_or_else(|| "it does not answer".to_owned())),
            )
        } else if let Some(why) = refusal.or_else(|| self.problem.clone()) {
            // It is there. Turning it on would change nothing.
            (MachineState::Failed, Some(why))
        } else {
            (MachineState::Running, None)
        };
        Machine {
            id: self.id(),
            name: self.name.clone(),
            state,
            detail,
            stops_at: None,
            size: None,
        }
    }
}

/// What a program came to.
struct Ran {
    code: Option<i32>,
    output: Vec<u8>,
    errors: Vec<u8>,
}

impl Ran {
    /// The last line that it said, without its own name.
    fn last_words(&self) -> Option<String> {
        let errors = String::from_utf8_lossy(&self.errors);
        let line = errors.lines().map(str::trim).rfind(|it| !it.is_empty())?;
        let line = line.strip_prefix("bmux: ").unwrap_or(line);
        Some(line.replace(char::is_control, " "))
    }
}

/// The installed `bmux`.
pub struct Bmux {
    pub program: PathBuf,
    /// This program, which runs commands there.
    pub bcode: Option<PathBuf>,
}

impl Default for Bmux {
    fn default() -> Self {
        Self {
            program: "bmux".into(),
            bcode: std::env::current_exe().ok(),
        }
    }
}

impl Bmux {
    /// Run it with these words, for so long at most.
    fn run(&self, words: &[&str], limit: Duration) -> std::io::Result<Option<Ran>> {
        let mut child = Command::new(&self.program)
            .args(words)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let read = |from: Option<Box<dyn std::io::Read + Send>>| {
            std::thread::spawn(move || {
                let mut all = Vec::new();
                if let Some(mut from) = from {
                    let _ = from.read_to_end(&mut all);
                }
                all
            })
        };
        let output = read(child.stdout.take().map(|it| Box::new(it) as _));
        let errors = read(child.stderr.take().map(|it| Box::new(it) as _));
        let began = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if began.elapsed() >= limit {
                let _ = child.kill();
                let _ = child.wait();
                return Ok(None);
            }
            std::thread::sleep(PAUSE);
        };
        Ok(Some(Ran {
            code: status.code(),
            output: output.join().unwrap_or_default(),
            errors: errors.join().unwrap_or_default(),
        }))
    }

    /// The computers that are this provider's. With `asks`, each is asked how it is.
    fn hosts(&self, asks: bool) -> Result<Hosts, Silent> {
        let words = ["remote", "hosts", "--json", "--check"];
        let (words, limit) = if asks {
            (&words[..], ASKING)
        } else {
            (&words[..3], AT_HAND)
        };
        let ran = self.run(words, limit).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                Silent::Missing
            } else {
                Silent::Failed(error.to_string())
            }
        })?;
        let ran = ran.ok_or_else(|| Silent::Failed("it did not answer in time".to_owned()))?;
        if ran.code != Some(0) {
            let words = String::from_utf8_lossy(&ran.errors).to_lowercase();
            // What it says to a word that it does not know. The list came with the commands.
            let unknown = ["unexpected argument", "unrecognized subcommand", "unknown"];
            if unknown.iter().any(|it| words.contains(it)) {
                return Err(Silent::TooOld);
            }
            let why = ran.last_words();
            return Err(Silent::Failed(
                why.unwrap_or_else(|| "it failed without a word".to_owned()),
            ));
        }
        let mut all: Hosts = serde_json::from_slice(&ran.output).map_err(|_| Silent::TooOld)?;
        // One that was paired under two names is one computer.
        let mut seen = std::collections::BTreeSet::new();
        all.hosts.retain(|host| {
            let is_name = !host.name.is_empty() && !host.name.starts_with('-');
            host.source != SSH && is_name && seen.insert(host.id())
        });
        Ok(all)
    }

    pub fn describe(&self) -> MachineProviderInfo {
        let (problem, not_set_up) = match self.hosts(false) {
            Ok(all) if all.hosts.is_empty() => (
                Some("bmux is paired with no computer; `bmux connect --pair` does that".to_owned()),
                true,
            ),
            Ok(_) => (None, false),
            // Whoever does not use it for this need not hear of it.
            Err(silent) => {
                let is_unused = matches!(silent, Silent::Missing | Silent::TooOld);
                (Some(silent.told()), is_unused)
            }
        };
        MachineProviderInfo {
            provider_id: "bmux".to_owned(),
            display_name: "BMUX".to_owned(),
            problem,
            not_set_up,
            existing: true,
            no_copies: true,
            disposable: false,
        }
    }

    /// All of them, asked only when it is not known already how each one is.
    pub fn list(&self) -> Result<Vec<Machine>, Failure> {
        let mut all = self.hosts(false)?;
        if all.hosts.iter().any(|host| host.online != Some(true)) {
            all = self.hosts(true)?;
        }
        Ok(all.hosts.iter().map(Host::machine).collect())
    }

    fn find(&self, id: &str) -> Result<Host, Failure> {
        let hosts = self.hosts(false)?.hosts;
        let host = hosts.into_iter().find(|host| host.id() == id);
        host.ok_or_else(|| Failure {
            code: "machine_not_found",
            message: "bmux does not know that computer any more".to_owned(),
        })
    }

    /// One of them, without waiting for any other.
    pub fn get(&self, id: &str) -> Result<Machine, Failure> {
        let mut host = self.find(id)?;
        if host.online != Some(true) {
            let words = ["remote", "result", &host.name, NO_COMMAND, "--json"];
            let ran = self.run(&words, ANSWER);
            let ran = ran.map_err(|error| Failure::new(format!("could not run bmux: {error}")))?;
            // It says 1 for a command that it does not know, which is an answer.
            let answers = ran
                .as_ref()
                .is_some_and(|it| matches!(it.code, Some(0 | 1)));
            host.online = Some(answers);
            host.problem = if answers {
                None
            } else {
                ran.and_then(|ran| ran.last_words())
            };
        }
        Ok(host.machine())
    }

    pub fn rename(&self, id: &str, name: &str) -> Result<Machine, Failure> {
        let host = self.find(id)?;
        if host.source != PAIRED {
            return Err(Failure::new(format!(
                "{} is no paired computer of bmux, which cannot call it otherwise",
                host.name
            )));
        }
        if name.starts_with('-') {
            return Err(Failure::new("no computer can be called that"));
        }
        let ran = self.run(&["remote", "rename", &host.name, name], AT_HAND);
        let ran = ran.map_err(|error| Failure::new(format!("could not run bmux: {error}")))?;
        match ran {
            Some(ran) if ran.code == Some(0) => self.get(id),
            ran => {
                let why = ran.and_then(|ran| ran.last_words());
                Err(Failure::new(
                    why.unwrap_or_else(|| "bmux did not rename it".to_owned()),
                ))
            }
        }
    }

    /// Whether each of them can be used.
    pub fn check(&self) -> Result<AccountCheck, Failure> {
        let all = self.hosts(true)?;
        let machines = all.hosts.iter().map(Host::machine);
        let unusable = machines.filter_map(|machine| {
            let detail = machine.detail?;
            Some(format!("{}: {detail}", machine.name))
        });
        let mut problems: Vec<_> = unusable.collect();
        problems.extend(all.problems);
        Ok(AccountCheck {
            account: None,
            problems,
        })
    }

    /// Nobody deletes a computer here, and its list is that of `bmux`.
    pub fn delete(&self, id: &str) -> Result<(), Failure> {
        match self.find(id) {
            Err(failure) if failure.code == "machine_not_found" => Ok(()),
            Err(failure) => Err(failure),
            Ok(host) => Err(Failure::new(format!(
                "{0} is listed for as long as bmux knows it; `bmux remote forget {0}` ends that",
                host.name
            ))),
        }
    }

    pub fn reach(&self, id: &str, terminal: bool) -> Result<MachineCommand, Failure> {
        let host = self.find(id)?;
        if terminal {
            return Err(Failure::new(NO_TERMINAL));
        }
        let program = self.bcode.as_ref();
        let program = program.ok_or_else(|| Failure::new("could not find bcode"))?;
        Ok(MachineCommand {
            program: program.display().to_string(),
            args: crate::cli::reach(&host.name),
        })
    }
}

const NO_TERMINAL: &str = "bmux gives a command there no terminal yet; the panel `bcode machine` \
                           shows what agents there do, and `bmux connect NAME` opens a terminal";

pub fn offers() -> Offers {
    existing_offers(&[
        (Ability::Check, None),
        (Ability::Rename, None),
        (
            Ability::Add,
            Some(
                "the list is that of bmux: `bmux connect --pair` adds a computer and \
                 `bmux remote forget NAME` takes one off",
            ),
        ),
        (Ability::Terminal, Some(NO_TERMINAL)),
        (
            Ability::SignIn,
            Some("bmux signs in to its computers itself; `bmux connect --pair` adds one"),
        ),
        (
            Ability::SignOut,
            Some("there is no sign-in; `bmux remote forget NAME` forgets a computer"),
        ),
    ])
}

//! The installed `bmux`, the computers that it knows, and what they are as machines.
//!
//! Everything goes through the program and its `--json` output.
use crate::{known::Known, program::Program};
use bcode_machine_models::{
    Ability, AccountCheck, Machine, MachineCommand, MachineList, MachineProviderInfo, MachineState,
    Offers, existing_offers,
};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use std::{
    fmt::Write as _,
    io::Read as _,
    path::PathBuf,
    process::Stdio,
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

/// How long one computer has to answer.
const ANSWER: Duration = Duration::from_secs(8);
/// How long what a program wrote may take to arrive once it has ended. One that it started may keep the
/// other end open.
const REST: Duration = Duration::from_secs(1);
/// How often a program that runs is looked at.
const PAUSE: Duration = Duration::from_millis(10);

/// The source of the computers that were paired.
const PAIRED: &str = "saved";
/// The source of those that `ssh` reaches. Bcode's own provider for these reads the same list.
const SSH: &str = "ssh";
/// Never the identifier of a command, so that asking for it only tells whether a computer answers.
const NO_COMMAND: &str = "bcode-asks-whether-you-answer";

/// For what reasons a computer that runs no command is there all the same.
const IS_THERE: [&str; 3] = ["too-old", "not-allowed", "turned-off"];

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
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Silent {
    Missing,
    TooOld,
    /// The user chose something that cannot be.
    Settings(String),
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
            Self::Settings(why) => why,
            Self::Failed(why) => format!("bmux does not work: {why}"),
        }
    }
}

impl From<Silent> for Failure {
    fn from(silent: Silent) -> Self {
        Self::new(silent.told())
    }
}

/// Which computer `bmux` is to use.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Place {
    /// What `bmux` calls it.
    pub name: String,
    /// The key that it must have, where `bmux` knows one: it then asks and tells no other computer
    /// anything, whoever has the name by now.
    pub key: Option<String>,
}

impl Place {
    /// The same for `bmux remote exec` and `bmux remote result`.
    pub fn words(&self) -> Vec<&str> {
        let key = self.key.as_deref().into_iter();
        let key = key.flat_map(|key| ["--key", key]);
        key.chain([&*self.name]).collect()
    }
}

/// Whether a command on a computer can have a terminal.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Terminal {
    /// The `bmux` here says nothing of it, as it is older than that. Nor does it know `--key`, which
    /// came with it.
    #[default]
    Unheard,
    /// The computer has not said yet.
    Unknown,
    Said(bool),
}

impl<'de> Deserialize<'de> for Terminal {
    fn deserialize<D: serde::Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        let said = Option::<bool>::deserialize(from)?;
        Ok(said.map_or(Self::Unknown, Self::Said))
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
    terminal: Terminal,
    role: Option<String>,
    problem: Option<String>,
    /// The same for programs.
    why: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Hosts {
    #[serde(rename = "hosts")]
    pub computers: Vec<Host>,
    /// Whether these are all. Without `bmux` running, those that its plugins know are missing.
    pub complete: bool,
    pub problems: Vec<String>,
}

impl Hosts {
    /// The same list, of which `why` says that it may not be all of it.
    pub fn with_doubt(mut self, why: &str) -> Self {
        self.complete = false;
        self.problems.push(why.to_owned());
        self
    }

    /// Why computers may be missing from it. Nothing when it is whole.
    fn doubts(&self) -> Vec<String> {
        if self.complete {
            return Vec::new();
        }
        if self.problems.is_empty() {
            return vec!["bmux could not tell of all its computers".to_owned()];
        }
        self.problems.clone()
    }
}

impl Host {
    /// Whether it is known to answer.
    pub fn is_online(&self) -> bool {
        self.online == Some(true)
    }

    /// Nobody knows any more whether it answers.
    pub fn forget_state(&mut self) {
        self.online = None;
        self.problem = None;
        self.why = None;
    }

    /// Whether it answered, though not to a command.
    fn is_there(&self) -> bool {
        let why = self.why.as_deref();
        why.is_some_and(|why| IS_THERE.contains(&why))
    }

    /// The same one with what it `said` the last time that it was asked.
    pub fn with(self, said: &Self) -> Self {
        Self {
            name: self.name,
            source: self.source,
            key: self.key,
            ..said.clone()
        }
    }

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

    fn place(&self) -> Place {
        Place {
            name: self.name.clone(),
            key: self.key.clone(),
        }
    }

    /// Whether it has a key that the `bmux` here cannot be told to look for.
    fn cannot_be_made_sure_of(&self) -> bool {
        self.key.is_some() && self.terminal == Terminal::Unheard
    }

    /// Why it cannot be used however well it answers.
    fn refusal(&self) -> Option<String> {
        let name = &self.name;
        if self.cannot_be_made_sure_of() {
            return Some(format!(
                "the bmux here is too old to make sure that this is still the same computer; \
                 update it here (`bmux connect {name}` still works)"
            ));
        }
        if self.may_run == Some(false) {
            return Some(if self.role.as_deref() == Some("view-only") {
                format!(
                    "this device may only look there, with `bmux connect {name}`; on it, `bmux \
                     remote role DEVICE full` changes that"
                )
            } else {
                format!(
                    "it lets this device run no commands (`remote.commands` or the role of the \
                     device there); `bmux connect {name}` still works"
                )
            });
        }
        (self.system.as_deref() == Some("windows"))
            .then(|| "it has Windows, on which Bcode cannot be a machine's".to_owned())
    }

    /// Why no command on it gets a terminal, as far as it said.
    fn no_terminal(&self) -> Option<String> {
        let name = &self.name;
        let too_old = |whose: &str, there: &str| {
            format!(
                "{whose} is too old to give commands a terminal; update it {there} (`bmux connect \
                 {name}` still works)"
            )
        };
        self.refusal().or_else(|| match self.terminal {
            Terminal::Unheard => Some(too_old("the bmux here", "here")),
            Terminal::Said(false) => Some(too_old(&format!("the bmux on {name}"), "there")),
            Terminal::Unknown | Terminal::Said(true) => None,
        })
    }

    fn machine(&self) -> Machine {
        let refusal = self.refusal();
        let (state, detail) = if self.online == Some(false) && !self.is_there() {
            let why = self.problem.clone();
            (
                MachineState::Stopped,
                Some(why.unwrap_or_else(|| "it does not answer".to_owned())),
            )
        } else if let Some(why) = refusal.or_else(|| self.problem.clone()) {
            // It is there. Turning it on would change nothing.
            (MachineState::Failed, Some(why))
        } else if self.online.is_none() {
            // Whoever uses it has it asked first, however it is listed.
            let why = "not known yet, as it is asked now whether it answers";
            (MachineState::Stopped, Some(why.to_owned()))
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

    /// The reason for programs, if it told one.
    fn why(&self) -> Option<String> {
        #[derive(Deserialize)]
        struct Told {
            why: Option<String>,
        }
        serde_json::from_slice::<Told>(&self.output).ok()?.why
    }
}

/// The installed `bmux`.
pub struct Bmux {
    /// The one to run. None for the one that the user chose.
    pub program: Option<Program>,
    /// This program, which runs commands there.
    pub bcode: Option<PathBuf>,
    /// What it said before, and what it is asked now.
    pub known: Arc<Known>,
}

impl Default for Bmux {
    fn default() -> Self {
        Self {
            program: None,
            bcode: std::env::current_exe().ok(),
            known: Arc::new(Known::kept_in(
                bcode_config::default_state_dir().join("machines/bmux-computers.json"),
            )),
        }
    }
}

/// Run `bmux` with these words, for so long at most.
fn run(program: &Program, words: &[&str], limit: Duration) -> std::io::Result<Option<Ran>> {
    let mut child = program
        .command()
        .args(words)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let read = |from: Option<Box<dyn std::io::Read + Send>>| {
        let (sender, all) = mpsc::channel();
        std::thread::spawn(move || {
            let mut all = Vec::new();
            if let Some(mut from) = from {
                let _ = from.read_to_end(&mut all);
            }
            let _ = sender.send(all);
        });
        all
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
        output: output.recv_timeout(REST).unwrap_or_default(),
        errors: errors.recv_timeout(REST).unwrap_or_default(),
    }))
}

/// Whether these are the words of a `bmux` that does not know the question. The list came with the
/// commands. Any other failure may have the same words in it, and is told as it is.
fn is_unknown(errors: &str) -> bool {
    let unknown = [
        "error: unexpected argument '--json'",
        "error: unrecognized subcommand 'hosts'",
        "error: unrecognized subcommand 'remote'",
    ];
    let mut lines = errors.lines().map(str::trim);
    lines.any(|line| unknown.iter().any(|it| line.starts_with(it)))
}

/// The computers that are this provider's, and the text that tells them, unless that takes longer than
/// `limit`. With `asks`, each is asked how it is.
pub fn hosts(program: &Program, asks: bool, limit: Duration) -> Result<(Hosts, Vec<u8>), Silent> {
    let words = ["remote", "hosts", "--json", "--check"];
    let words = if asks { &words[..] } else { &words[..3] };
    let ran = run(program, words, limit).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            Silent::Missing
        } else {
            Silent::Failed(error.to_string())
        }
    })?;
    let ran = ran.ok_or_else(late)?;
    if ran.code != Some(0) {
        if is_unknown(&String::from_utf8_lossy(&ran.errors)) {
            return Err(Silent::TooOld);
        }
        let why = ran.last_words();
        return Err(Silent::Failed(
            why.unwrap_or_else(|| "it failed without a word".to_owned()),
        ));
    }
    Ok((listed(&ran.output)?, ran.output))
}

/// The computers of such a text.
pub fn listed(text: &[u8]) -> Result<Hosts, Silent> {
    let mut all: Hosts = serde_json::from_slice(text)
        .map_err(|_| Silent::Failed("its list of computers cannot be read".to_owned()))?;
    // One that was paired under two names is one computer.
    let mut seen = std::collections::BTreeSet::new();
    all.computers.retain(|host| {
        let is_name = !host.name.is_empty() && !host.name.starts_with('-');
        host.source != SSH && is_name && seen.insert(host.id())
    });
    Ok(all)
}

/// Why nothing is known of a `bmux` that has not answered yet.
pub fn late() -> Silent {
    Silent::Failed("it did not answer in time".to_owned())
}

impl Bmux {
    fn program(&self) -> Result<Program, Silent> {
        let chosen = self.program.clone().map_or_else(Program::chosen, Ok);
        chosen.map_err(Silent::Settings)
    }

    fn run(&self, words: &[&str]) -> Result<Option<Ran>, Failure> {
        let ran = run(&self.program()?, words, ANSWER);
        ran.map_err(|error| Failure::new(format!("could not run bmux: {error}")))
    }

    pub fn describe(&self) -> MachineProviderInfo {
        let (problem, not_set_up) = match self.program().and_then(|it| self.known.hosts(&it)) {
            // Nobody knows that there is none. Whoever lists or names one hears why.
            Ok(all) if all.computers.is_empty() && !all.complete => (None, true),
            Ok(all) if all.computers.is_empty() => (
                Some("bmux is paired with no computer; `bmux connect --pair` does that".to_owned()),
                true,
            ),
            Ok(_) => (None, false),
            // It may answer whoever names a computer, for which it is waited longer.
            Err(silent) if silent == late() => (None, false),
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

    /// All of them as far as that is known now. Those that may not answer are asked meanwhile, for the
    /// next time.
    pub fn list(&self) -> Result<MachineList, Failure> {
        let all = self.known.checked(&self.program()?)?;
        Ok(MachineList {
            machines: all.computers.iter().map(Host::machine).collect(),
            problems: all.doubts(),
        })
    }

    /// The computer with this identifier, by the name that it has now.
    fn find(&self, id: &str) -> Result<Host, Failure> {
        let all = self.known.fresh(&self.program()?)?;
        let doubts = all.doubts();
        let host = all.computers.into_iter().find(|host| host.id() == id);
        host.ok_or_else(|| {
            if doubts.is_empty() {
                Failure {
                    code: "machine_not_found",
                    message: "bmux does not know that computer any more".to_owned(),
                }
            } else {
                Failure::new(format!(
                    "bmux cannot tell now whether it still knows that computer: {}",
                    doubts.join("; ")
                ))
            }
        })
    }

    /// One of them, without waiting for any other.
    pub fn get(&self, id: &str) -> Result<Machine, Failure> {
        let mut host = self.find(id)?;
        if let Some(said) = self.known.answered_just_now(id) {
            // One command wants to know several times, and each time may take a new connection.
            host = host.with(&said);
        }
        if !host.is_online() && !host.cannot_be_made_sure_of() {
            let place = host.place();
            let words = [
                &["remote", "result"],
                &*place.words(),
                &[NO_COMMAND, "--json"],
            ];
            let ran = self.run(&words.concat())?;
            // It says 1 for a command that it does not know, which is an answer.
            let answers = ran
                .as_ref()
                .is_some_and(|it| matches!(it.code, Some(0 | 1)));
            host.online = Some(answers);
            (host.problem, host.why) = if answers {
                (None, None)
            } else {
                let why = ran.as_ref().and_then(Ran::why);
                (ran.and_then(|ran| ran.last_words()), why)
            };
            self.known.heard(&host);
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
        let ran = self.run(&["remote", "rename", &host.name, name]);
        self.known.changed();
        match ran? {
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
        let all = self.known.check(&self.program()?)?;
        let machines = all.computers.iter().map(Host::machine);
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
        let mut host = self.find(id)?;
        let is_told = host.terminal != Terminal::Unheard;
        if terminal && is_told && host.no_terminal().is_some() {
            // It said so the last time that it was asked, and may have a newer `bmux` by now. Without
            // an answer, that is still what is known.
            let _ = self.known.check(&self.program()?);
            host = self.find(id)?;
        }
        let refusal = if terminal {
            host.no_terminal()
        } else {
            host.refusal().filter(|_| host.cannot_be_made_sure_of())
        };
        if let Some(why) = refusal {
            return Err(Failure::new(why));
        }
        let program = self.bcode.as_ref();
        let program = program.ok_or_else(|| Failure::new("could not find bcode"))?;
        Ok(MachineCommand {
            program: program.display().to_string(),
            args: crate::cli::reach(&self.program()?, &host.place(), terminal),
        })
    }
}

pub fn offers() -> Offers {
    let mut offers = existing_offers(&[
        (Ability::Check, None),
        (Ability::Rename, None),
        (
            Ability::Add,
            Some(
                "the list is that of bmux: `bmux connect --pair` adds a computer and \
                 `bmux remote forget NAME` takes one off",
            ),
        ),
        (Ability::Terminal, None),
        (
            Ability::SignIn,
            Some("bmux signs in to its computers itself; `bmux connect --pair` adds one"),
        ),
        (
            Ability::SignOut,
            Some("there is no sign-in; `bmux remote forget NAME` forgets a computer"),
        ),
    ]);
    if let Some(told) = offers.abilities.get_mut(Ability::Terminal.id()) {
        told.limit = Some(
            "it takes a bmux that knows `bmux remote exec --terminal`, here and there".to_owned(),
        );
    }
    offers
}

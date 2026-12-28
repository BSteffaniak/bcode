//! `bcode broker at`: what is done where the broker runs, by the Bcode there.
//!
//! Every place is used through these commands, whether they are run here, on a machine or at a
//! service. Those that answer print [`MARK`] first, as a login shell may print greetings.
use crate::{
    record::{absent, private, read, write, write_bytes},
    serve,
    service::{Manager, Service, State},
    settings::{Source, Wanted},
};
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read as _,
    path::{Path, PathBuf},
    process::Command,
};

/// Comes before an answer, on a line of its own.
pub const MARK: &str = "--- bcode broker ---";
/// The name of the service that runs the broker.
const SERVICE: &str = "bcode-broker";
const MOST_INPUT: u64 = 16 * 1024 * 1024;
/// A broker that cannot use its settings ends sooner than this.
const STEADY: std::time::Duration = std::time::Duration::from_secs(3);
/// Keys are short, and one with several lines is a few thousand bytes.
const MOST_KEY: usize = 64 * 1024;

#[derive(Debug, Args)]
pub struct At {
    /// Where the broker keeps its files [default: in Bcode's state directory].
    #[arg(long, global = true)]
    directory: Option<PathBuf>,
    #[command(subcommand)]
    operation: Operation,
}

#[derive(Debug, Subcommand)]
enum Operation {
    /// Keep a broker running as described on standard input.
    Install {
        /// Only prepare it, so that somebody can sign in first.
        #[arg(long)]
        later: bool,
    },
    /// Serve until ended. `--wanted` is a new description.
    Serve {
        #[arg(long)]
        wanted: Option<PathBuf>,
    },
    /// Tell how the broker is.
    State,
    /// End it until `start`.
    Stop,
    Start,
    /// End it and delete its files.
    Remove,
    Log,
    /// Save the key on standard input.
    Key {
        name: String,
    },
    /// Sign in to a service, in a terminal.
    SignIn {
        name: String,
    },
    /// Delete a key or a sign-in.
    SignOut {
        name: String,
    },
    /// Use the settings of the user's own on standard input, beside what is wanted.
    Settings,
    /// Print what another broker needs to take the place of this one, with its keys.
    HandOver,
    /// Take over what `hand-over` printed.
    TakeOver,
    /// Lead the link on standard input and output to the broker.
    Dial {
        port: u16,
    },
    /// Hold the broker's port for the link on standard input and output.
    #[cfg(unix)]
    Attach {
        port: u16,
    },
    #[cfg(unix)]
    End {
        #[arg(long)]
        port: u16,
    },
    /// Give up the port that `attach` holds.
    #[cfg(unix)]
    Detach,
}

impl Operation {
    /// The usual directory. What only leads to a broker is apart from one that runs here.
    const fn usual_directory(&self) -> &'static str {
        match self {
            #[cfg(unix)]
            Self::Attach { .. } | Self::End { .. } | Self::Detach => LINK_DIRECTORY,
            _ => "place",
        }
    }
}

/// Where a machine keeps what leads it to the broker, in this plugin's state directory.
pub const LINK_DIRECTORY: &str = "link";

/// How a broker is.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Told {
    pub installed: bool,
    pub running: bool,
    /// The Bcode that runs it.
    pub version: Option<String>,
    /// What to know about it.
    pub detail: Option<String>,
    /// What it can use for machines now.
    pub signed_in: BTreeSet<String>,
    /// Everything that it could offer.
    #[serde(default)]
    pub offers: BTreeSet<String>,
}

/// What one broker gives to the next. It holds keys, so it is only piped from one to the other.
#[derive(Deserialize, Serialize)]
struct Handed {
    machines: Option<Value>,
    usage: Option<Value>,
    keys: BTreeMap<String, String>,
}

/// The files of a broker, where it runs.
#[derive(Clone, Debug)]
pub struct Files {
    pub directory: PathBuf,
}

impl Files {
    pub fn wanted(&self) -> PathBuf {
        self.directory.join("wanted.json")
    }

    pub fn settings(&self) -> PathBuf {
        self.directory.join("broker.toml")
    }

    /// The state of the broker's own Bcode, apart from the user's.
    pub fn state(&self) -> PathBuf {
        self.directory.join("state")
    }

    fn signed_in(&self) -> PathBuf {
        self.directory.join("signed-in.json")
    }

    /// What runs, as `serve` notes it.
    pub fn running(&self) -> PathBuf {
        self.directory.join("running.json")
    }

    fn log(&self) -> PathBuf {
        self.directory.join("broker.log")
    }

    fn relay(&self, name: &str) -> PathBuf {
        self.state().join("auth-broker").join(name)
    }

    /// The user's own settings, where the description is given to a service and must not hold them.
    fn extra(&self) -> PathBuf {
        self.directory.join("extra.toml")
    }

    /// New ones, until the broker is seen to run with them.
    pub fn untried_extra(&self) -> PathBuf {
        self.directory.join("extra-untried.toml")
    }

    /// Make the settings that are wanted. Returns where each thing on offer comes from.
    pub fn prepare(&self) -> Result<BTreeMap<String, Source>, String> {
        let mut wanted: Wanted = read(&self.wanted())?.ok_or("there is no broker here")?;
        if wanted.extra.is_none() {
            wanted.extra = std::fs::read_to_string(self.untried_extra())
                .or_else(|_| std::fs::read_to_string(self.extra()))
                .ok();
        }
        let (settings, sources) = wanted.settings(&self.directory)?;
        private(&self.directory.join("keys"))?;
        private(&self.state())?;
        write_bytes(&self.settings(), settings.as_bytes())?;
        Ok(sources)
    }

    /// This Bcode with the settings and the state of the broker.
    pub fn bcode(&self) -> Result<Command, String> {
        let mut command = Command::new(program()?);
        command
            .arg("--config-only")
            .arg(self.settings())
            .arg("--state-root")
            .arg(self.state())
            // These would lead it to the user's own.
            .env_remove("BCODE_AUTH_VAULT")
            .env_remove("BCODE_CONFIG");
        Ok(command)
    }

    /// Has a running broker start again, and is deleted by it.
    pub fn again(&self) -> PathBuf {
        self.directory.join("start-again")
    }

    fn handed(&self) -> PathBuf {
        self.directory.join("handed.json")
    }

    /// Use what another broker handed over, before this one starts.
    pub fn adopt(&self, sources: &BTreeMap<String, Source>) -> Result<(), String> {
        let Some(handed) = read::<Handed>(&self.handed())? else {
            return Ok(());
        };
        for (name, value) in [
            ("machines.json", handed.machines),
            ("usage.json", handed.usage),
        ] {
            if let Some(value) = value {
                write(&self.relay(name), &value)?;
            }
        }
        for (name, key) in handed.keys {
            if let Some(Source::Key(file)) = sources.get(&name)
                // One that was given here is newer.
                && !file.exists()
            {
                write_bytes(file, key.as_bytes())?;
            }
        }
        absent(std::fs::remove_file(self.handed())).map_err(|error| error.to_string())
    }

    fn sign_ins(&self) -> Result<BTreeSet<String>, String> {
        read(&self.signed_in()).map(Option::unwrap_or_default)
    }

    /// What can be used of these.
    fn ready(&self, sources: &BTreeMap<String, Source>) -> Result<BTreeSet<String>, String> {
        let sign_ins = self.sign_ins()?;
        let ready = sources.iter().filter(|(name, source)| match source {
            Source::Key(file) => file.is_file(),
            Source::SignIn(..) => sign_ins.contains(*name),
            Source::Own => true,
        });
        Ok(ready.map(|(name, _)| name.clone()).collect())
    }

    fn service(&self) -> Result<Service, String> {
        let directory = self.directory.to_str().ok_or("unsupported path")?;
        Ok(Service {
            name: service_name(SERVICE, &self.directory),
            about: "Bcode auth broker for your machines".to_owned(),
            program: program()?,
            arguments: ["broker", "at", "serve", "--directory", directory]
                .map(str::to_owned)
                .to_vec(),
            log: self.log(),
        })
    }
}

/// This Bcode, by its installed name when it has one, since an update moves the file behind it.
pub fn program() -> Result<PathBuf, String> {
    bcode_auth_broker_provider_plugin::connect::program().map_err(str::to_owned)
}

/// The usual name, and another one for each other directory.
pub fn service_name(usual: &str, directory: &Path) -> String {
    use sha2::Digest as _;
    let at_home = std::env::home_dir().map(|home| home.join(".local/state/bcode/broker"));
    if at_home.is_some_and(|usual| directory.starts_with(usual)) {
        return usual.to_owned();
    }
    let hash = sha2::Sha256::digest(directory.as_os_str().as_encoded_bytes());
    let number = u32::from_be_bytes([hash[0], hash[1], hash[2], hash[3]]);
    format!("{usual}-{number:08x}")
}

fn input() -> Result<String, String> {
    let mut text = String::new();
    std::io::stdin()
        .take(MOST_INPUT)
        .read_to_string(&mut text)
        .map_err(|error| error.to_string())?;
    Ok(text)
}

fn answer(value: &impl Serialize) -> Result<(), String> {
    let text = serde_json::to_string(value).map_err(|error| error.to_string())?;
    println!("\n{MARK}\n{text}");
    Ok(())
}

pub async fn run(at: At) -> Result<(), String> {
    let directory = at.directory.unwrap_or_else(|| {
        let usual = at.operation.usual_directory();
        crate::record::Store::usual().directory.join(usual)
    });
    let directory = std::path::absolute(directory).map_err(|error| error.to_string())?;
    let files = Files { directory };
    match at.operation {
        Operation::Install { later } => {
            let manager = Manager::here()?;
            let wanted: Wanted =
                serde_json::from_str(&input()?).map_err(|error| error.to_string())?;
            // What cannot be used must not take the place of what runs.
            wanted.settings(&files.directory)?;
            write(&files.wanted(), &wanted)?;
            files.prepare()?;
            let note = if later {
                None
            } else {
                manager.install(&files.service()?)?
            };
            answer(&json!({ "note": note }))
        }
        Operation::Serve { wanted } => {
            if let Some(wanted) = wanted {
                let wanted: Wanted = read(&wanted)?.ok_or("there is no such description")?;
                write(&files.wanted(), &wanted)?;
            }
            serve::run(&files).await
        }
        Operation::State => answer(&state(&files)?),
        Operation::Stop => {
            Manager::here()?.stop(&files.service()?.name)?;
            answer(&json!({}))
        }
        Operation::Start => {
            files.prepare()?;
            answer(&json!({ "note": Manager::here()?.install(&files.service()?)? }))
        }
        Operation::Remove => {
            Manager::here()?.remove(&files.service()?.name)?;
            absent(std::fs::remove_dir_all(&files.directory)).map_err(|error| {
                format!("could not delete {}: {error}", files.directory.display())
            })?;
            answer(&json!({}))
        }
        Operation::Log => {
            let log = Manager::here()?.log(&files.service()?.name, &files.log())?;
            answer(&json!({ "log": log }))
        }
        Operation::Key { name } => {
            let sources = files.prepare()?;
            let Some(Source::Key(file)) = sources.get(&name) else {
                return Err(format!("the broker takes no key called {name}"));
            };
            let key = input()?;
            let key = key.trim();
            if key.is_empty() || key.len() > MOST_KEY {
                return Err("that is no key".to_owned());
            }
            write_bytes(file, key.as_bytes())?;
            answer(&json!({}))
        }
        Operation::SignIn { name } => sign_in(&files, &name),
        Operation::SignOut { name } => sign_out(&files, &name),
        Operation::Settings => {
            use_extra(&files, &input()?).await?;
            answer(&json!({}))
        }
        Operation::HandOver => answer(&handed(&files)?),
        Operation::TakeOver => {
            let text = input()?;
            let (_, text) = text.rsplit_once(MARK).ok_or("nothing was handed over")?;
            let handed: Handed =
                serde_json::from_str(text).map_err(|_| "nothing was handed over")?;
            write(&files.handed(), &handed)?;
            answer(&json!({}))
        }
        Operation::Dial { port } => {
            println!("\n{MARK}");
            let pipe = tokio::io::join(tokio::io::stdin(), tokio::io::stdout());
            let ended = crate::link::dial(pipe, ([127, 0, 0, 1], port).into()).await;
            done(&ended)
        }
        #[cfg(unix)]
        Operation::Attach { port } => done(&crate::end::attach(&files.directory, port).await),
        #[cfg(unix)]
        Operation::End { port } => crate::end::end(&files.directory, port).await,
        #[cfg(unix)]
        Operation::Detach => {
            crate::end::leave(&files.directory).await;
            answer(&json!({}))
        }
    }
}

/// Have a broker that runs use these settings of the user's. Returns once it does.
async fn use_extra(files: &Files, text: &str) -> Result<(), String> {
    let file = files.extra();
    if std::fs::read_to_string(&file).unwrap_or_default() == text {
        return Ok(());
    }
    let mut wanted: Wanted = read(&files.wanted())?.ok_or("there is no broker here")?;
    wanted.extra = Some(text.to_owned());
    wanted.settings(&files.directory)?;
    // With settings that it does not start with, the broker ends. The next start forgets them.
    write_bytes(&files.untried_extra(), text.as_bytes())?;
    write_bytes(&files.again(), &[])?;
    let begun = std::time::Instant::now();
    let mut runs_since = None;
    loop {
        if files.again().exists() || serve::running(files).is_none() {
            runs_since = None;
        } else if runs_since
            .get_or_insert_with(std::time::Instant::now)
            .elapsed()
            > STEADY
        {
            break;
        }
        if !files.untried_extra().exists() || begun.elapsed() > serve::START_LIMIT * 2 {
            absent(std::fs::remove_file(files.untried_extra()))
                .map_err(|error| error.to_string())?;
            return Err("the broker does not start with your settings for it".to_owned());
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    std::fs::rename(files.untried_extra(), &file).map_err(|error| error.to_string())
}

/// What the broker in another place needs to go on with the same machines.
fn handed(files: &Files) -> Result<Handed, String> {
    let mut keys = BTreeMap::new();
    for (name, source) in files.prepare()? {
        if let Source::Key(file) = source
            && let Ok(key) = std::fs::read_to_string(file)
        {
            keys.insert(name, key);
        }
    }
    Ok(Handed {
        machines: read(&files.relay("machines.json"))?,
        usage: read(&files.relay("usage.json"))?,
        keys,
    })
}

/// End the process at once: a read of standard input that goes on would keep it.
fn done(ended: &Result<(), String>) -> ! {
    if let Err(error) = ended {
        eprintln!("{error}");
    }
    std::process::exit(i32::from(ended.is_err()))
}

/// The latest failure in a log, without what Bcode puts before each.
fn reason(log: &str) -> Option<&str> {
    log.lines().rev().find_map(|line| {
        let (_, why) = line.split_once("error: ")?;
        let why = why
            .strip_prefix("plugin CLI command failed: ")
            .unwrap_or(why);
        // An error of a plugin's service begins with its code.
        let why = why
            .strip_prefix("plugin service error ")
            .and_then(|why| why.split_once(": "))
            .map_or(why, |(_, why)| why);
        (why != serve::ENDED).then_some(why)
    })
}

/// Why the broker does not run. None when it may only be starting.
fn why_not(manager: Manager, files: &Files) -> Result<Option<String>, String> {
    let name = files.service()?.name;
    // It is started again and again, so whether it is there at this moment tells little.
    let said = manager.log(&name, &files.log()).unwrap_or_default();
    Ok(match reason(&said) {
        Some(why) => Some(format!("it does not start: {why}")),
        None if manager.state(&name) == Ok(State::Running) => None,
        None => Some("it does not run now".to_owned()),
    })
}

fn state(files: &Files) -> Result<Told, String> {
    if !files.wanted().exists() {
        return Ok(Told::default());
    }
    let sources = files.prepare()?;
    let running = serve::running(files);
    // At a service that has its own way to keep it running there is no manager.
    let detail = match Manager::here() {
        Ok(manager) if running.is_none() => why_not(manager, files)?,
        _ => None,
    };
    Ok(Told {
        installed: true,
        running: running.is_some(),
        version: running,
        detail,
        signed_in: files.ready(&sources)?,
        offers: sources.into_keys().collect(),
    })
}

fn sign_in(files: &Files, name: &str) -> Result<(), String> {
    let sources = files.prepare()?;
    let Some(Source::SignIn(provider, profile)) = sources.get(name) else {
        return Err(format!("the broker has no sign-in called {name}"));
    };
    let status = files
        .bcode()?
        .args(["auth", "login", provider, "--profile", profile])
        .status()
        .map_err(|error| error.to_string())?;
    if !status.success() {
        return Err("nobody was signed in".to_owned());
    }
    let mut sign_ins = files.sign_ins()?;
    sign_ins.insert(name.to_owned());
    write(&files.signed_in(), &sign_ins)
}

fn sign_out(files: &Files, name: &str) -> Result<(), String> {
    match files.prepare()?.get(name) {
        Some(Source::Key(file)) => {
            absent(std::fs::remove_file(file)).map_err(|error| error.to_string())?;
        }
        Some(Source::SignIn(provider, profile)) => {
            let output = files
                .bcode()?
                .args(["auth", "remove", provider, "--profile", profile, "--yes"])
                .stdin(std::process::Stdio::null())
                .output()
                .map_err(|error| error.to_string())?;
            if !output.status.success() {
                let words = String::from_utf8_lossy(&output.stderr);
                return Err(format!("it could not be signed out: {}", words.trim()));
            }
            let mut sign_ins = files.sign_ins()?;
            sign_ins.remove(name);
            write(&files.signed_in(), &sign_ins)?;
        }
        Some(Source::Own) => {
            return Err("your own settings for the broker give it; change them there".to_owned());
        }
        None => return Err(format!("the broker offers nothing called {name}")),
    }
    // The broker has it in memory, and starts without it.
    write_bytes(&files.again(), &[])?;
    answer(&json!({}))
}

#[cfg(test)]
mod tests {
    use super::reason;

    #[test]
    fn the_reason_of_a_failure_is_found_behind_what_only_follows_from_it() {
        let ended = format!(
            "error: plugin CLI command failed: {}\n",
            crate::serve::ENDED
        );
        let log = format!(
            "started\nerror: plugin service error broker_failed: broker bind failed\n{ended}"
        );
        assert_eq!(reason(&log), Some("broker bind failed"));
        let own = "error: plugin CLI command failed: this broker is running already\n";
        assert_eq!(reason(own), Some("this broker is running already"));
        assert_eq!(reason(&ended), None);
        assert_eq!(reason("started\n"), None);
    }
}

//! `bcode broker at`: what is done where the broker runs, by the Bcode there.
//!
//! Every place is used through these commands, whether they are run here, on a machine or at a
//! service. Those that answer print [`MARK`] first, as a login shell may print greetings.
use crate::{
    keys::{self, DEFAULT, Held},
    record::{absent, private, read, write, write_bytes},
    serve,
    service::{Manager, Service, State},
    settings::{Source, Wanted, is_name},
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
        /// Its own name, beside other keys for the same.
        #[arg(long = "as", default_value = DEFAULT)]
        key: String,
    },
    /// Use the keys for one service in this order.
    Order {
        name: String,
        #[arg(required = true)]
        keys: Vec<String>,
    },
    /// Sign in to a service, in a terminal.
    SignIn {
        name: String,
    },
    /// Delete a key or a sign-in.
    SignOut {
        name: String,
        /// Only the key of this name.
        #[arg(long = "as")]
        key: Option<String>,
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
    /// The names of the keys that it has, by service, the preferred one first.
    #[serde(default)]
    pub keys: BTreeMap<String, Vec<String>>,
    /// The services of which it knows how they say that a key is used up.
    #[serde(default)]
    pub refusals: BTreeSet<String>,
}

impl Told {
    /// Which of the keys that another broker had this one lacks, as `SERVICE/KEY`.
    pub fn lacks(&self, had: &BTreeMap<String, Vec<String>>) -> Vec<String> {
        let has = |service: &str, key: &String| {
            // An older Bcode tells no names, and knows only the usual one.
            self.keys.get(service).map_or_else(
                || key == DEFAULT && self.signed_in.contains(service),
                |keys| keys.contains(key),
            )
        };
        (had.iter())
            .flat_map(|(service, keys)| keys.iter().map(move |key| (service, key)))
            .filter(|(service, key)| !has(service, key))
            .map(|(service, key)| format!("{service}/{key}"))
            .collect()
    }
}

/// What one broker gives to the next. It holds keys, so it is only piped from one to the other.
#[derive(Deserialize, Serialize)]
struct Handed {
    machines: Option<Value>,
    usage: Option<Value>,
    /// Which keys are used up.
    rests: Option<Value>,
    /// By file.
    keys: BTreeMap<String, String>,
    #[serde(default)]
    order: BTreeMap<String, Vec<String>>,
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

    fn keys(&self) -> PathBuf {
        self.directory.join("keys")
    }

    /// The order that the user gave the keys.
    fn order(&self) -> PathBuf {
        self.directory.join("key-order.json")
    }

    fn held(&self) -> Result<Held, String> {
        Held::look(&self.keys(), &self.order())
    }

    /// Make the settings that are wanted. Returns where each thing on offer comes from.
    pub fn prepare(&self) -> Result<BTreeMap<String, Source>, String> {
        let mut wanted: Wanted = read(&self.wanted())?.ok_or("there is no broker here")?;
        if wanted.extra.is_none() {
            wanted.extra = std::fs::read_to_string(self.untried_extra())
                .or_else(|_| std::fs::read_to_string(self.extra()))
                .ok();
        }
        let (settings, sources) = wanted.settings(&self.directory, &self.held()?)?;
        private(&self.keys())?;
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

    /// Has a running broker start again, and is deleted by it. It names the services whose keys are
    /// all tried again then.
    pub fn again(&self) -> PathBuf {
        self.directory.join("start-again")
    }

    /// Whoever changes keys has the broker to itself, so nobody else adds to it now.
    fn try_again(&self, service: &str) -> Result<(), String> {
        let mut services = self.to_try_again();
        services.push(service.to_owned());
        write(&self.again(), &services)
    }

    fn to_try_again(&self) -> Vec<String> {
        // It is empty when no key was changed.
        read(&self.again()).ok().flatten().unwrap_or_default()
    }

    /// Before the broker starts: do what [`Self::again`] asks for.
    pub fn begin_again(&self) -> Result<(), String> {
        keys::forget_rests(&self.relay("keys.json"), &self.to_try_again())?;
        absent(std::fs::remove_file(self.again())).map_err(|error| error.to_string())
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
            ("keys.json", handed.rests),
        ] {
            if let Some(value) = value {
                write(&self.relay(name), &value)?;
            }
        }
        for (file, key) in handed.keys {
            let Some((service, name)) = keys::of_file(&file) else {
                continue;
            };
            let is_taken = match sources.get(service) {
                Some(Source::Keys(_)) => true,
                Some(Source::Key(_)) => name == DEFAULT,
                _ => false,
            };
            let file = self.keys().join(&file);
            // One that was given here is newer.
            if is_taken && !file.exists() {
                write_bytes(&file, key.as_bytes())?;
            }
        }
        if !handed.order.is_empty() && !self.order().exists() {
            write(&self.order(), &handed.order)?;
        }
        absent(std::fs::remove_file(self.handed())).map_err(|error| error.to_string())
    }

    fn sign_ins(&self) -> Result<BTreeSet<String>, String> {
        read(&self.signed_in()).map(Option::unwrap_or_default)
    }

    /// What can be used of these.
    fn ready(&self, sources: &BTreeMap<String, Source>) -> Result<BTreeSet<String>, String> {
        let sign_ins = self.sign_ins()?;
        let held = self.held()?;
        let ready = sources.iter().filter(|(name, source)| match source {
            Source::Key(file) => file.is_file(),
            Source::Keys(_) => !held.of(name).is_empty(),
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

pub async fn run(at: At) -> Result<u8, String> {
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
            wanted.settings(&files.directory, &files.held()?)?;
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
        Operation::Key { name, key } => {
            save_key(&files, &name, &key, &input()?)?;
            answer(&json!({}))
        }
        Operation::Order { name, keys } => {
            order_keys(&files, &name, keys)?;
            answer(&json!({}))
        }
        Operation::SignIn { name } => sign_in(&files, &name),
        Operation::SignOut { name, key } => sign_out(&files, &name, key.as_deref()),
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
            let pipe = tokio::io::join(piped_input(), tokio::io::stdout());
            let link = crate::link::dial(pipe, ([127, 0, 0, 1], port).into()).await;
            return Ok(ended(&link));
        }
        #[cfg(unix)]
        Operation::Attach { port } => {
            return Ok(ended(&crate::end::attach(&files.directory, port).await));
        }
        #[cfg(unix)]
        Operation::End { port } => crate::end::end(&files.directory, port).await,
        #[cfg(unix)]
        Operation::Detach => {
            crate::end::leave(&files.directory).await;
            answer(&json!({}))
        }
    }?;
    Ok(0)
}

/// Have a broker that runs use these settings of the user's. Returns once it does.
async fn use_extra(files: &Files, text: &str) -> Result<(), String> {
    let file = files.extra();
    if std::fs::read_to_string(&file).unwrap_or_default() == text {
        return Ok(());
    }
    let mut wanted: Wanted = read(&files.wanted())?.ok_or("there is no broker here")?;
    wanted.extra = Some(text.to_owned());
    wanted.settings(&files.directory, &files.held()?)?;
    // With settings that it does not start with, the broker ends. The next start forgets them.
    write_bytes(&files.untried_extra(), text.as_bytes())?;
    write(&files.again(), &files.to_try_again())?;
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
    let held = files.held()?;
    for (name, source) in files.prepare()? {
        if !matches!(source, Source::Key(_) | Source::Keys(_)) {
            continue;
        }
        for key in held.of(&name) {
            let file = keys::file_name(&name, key);
            if let Ok(key) = std::fs::read_to_string(files.keys().join(&file)) {
                keys.insert(file, key);
            }
        }
    }
    Ok(Handed {
        machines: read(&files.relay("machines.json"))?,
        usage: read(&files.relay("usage.json"))?,
        // Without it, every key is only tried again.
        rests: read(&files.relay("keys.json")).ok().flatten(),
        keys,
        order: read(&files.order())?.unwrap_or_default(),
    })
}

/// The exit code of a link that ended, with why on standard error: the other end reads that.
fn ended(link: &Result<(), String>) -> u8 {
    if let Err(error) = link {
        eprintln!("{error}");
    }
    u8::from(link.is_err())
}

/// Standard input, as long as a link needs it. Tokio's own would keep the process after the link
/// ended, until a read of it that goes on gets something.
pub fn piped_input() -> tokio::io::DuplexStream {
    use tokio::io::AsyncWriteExt as _;
    let (mut near, far) = tokio::io::duplex(64 * 1024);
    let runtime = tokio::runtime::Handle::current();
    std::thread::spawn(move || {
        let mut buffer = vec![0; 64 * 1024];
        while let Ok(read) = std::io::stdin().read(&mut buffer) {
            if read == 0 || runtime.block_on(near.write_all(&buffer[..read])).is_err() {
                return;
            }
        }
    });
    far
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
        keys: key_names(&sources, &files.held()?),
        refusals: (read::<Wanted>(&files.wanted())?.into_iter())
            .flat_map(|wanted| wanted.refusals.into_keys())
            .collect(),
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

/// What is told of the keys that are there.
fn key_names(sources: &BTreeMap<String, Source>, held: &Held) -> BTreeMap<String, Vec<String>> {
    (sources.iter())
        .filter(|(name, source)| matches!(source, Source::Keys(_)) && !held.of(name).is_empty())
        .map(|(name, _)| (name.clone(), held.of(name).to_vec()))
        .collect()
}

/// Save a key under a name of its own. A new one comes after those that are there.
fn save_key(files: &Files, name: &str, key: &str, value: &str) -> Result<(), String> {
    if !is_name(key) {
        return Err(format!(
            "a key cannot be called `{key}`; use letters, digits, `-` and `_`"
        ));
    }
    match files.prepare()?.get(name) {
        Some(Source::Keys(_)) => {}
        Some(Source::Key(_)) if key == DEFAULT => {}
        Some(Source::Key(_)) => return Err(format!("the broker takes only one key for {name}")),
        _ => return Err(format!("the broker takes no key called {name}")),
    }
    let value = value.trim();
    if value.is_empty() || value.len() > MOST_KEY {
        return Err("that is no key".to_owned());
    }
    let held = files.held()?;
    let mut keys = held.of(name).to_vec();
    // Where file names do not tell cases apart, one key would silently take the place of the other.
    let usual = [DEFAULT.to_owned()];
    if let Some(like) =
        (keys.iter().chain(&usual)).find(|one| *one != key && one.eq_ignore_ascii_case(key))
    {
        return Err(format!(
            "`{key}` differs from the key `{like}` only by case; choose another name"
        ));
    }
    let is_first = keys.is_empty();
    write_bytes(
        &files.keys().join(keys::file_name(name, key)),
        value.as_bytes(),
    )?;
    if !keys.iter().any(|one| one == key) {
        keys.push(key.to_owned());
        held.save(&files.order(), name, keys)?;
    }
    // The first one is read when a machine needs it. Others are in the broker's settings, and one
    // that is replaced may be in its memory or rest.
    if is_first && key == DEFAULT {
        return Ok(());
    }
    files.prepare()?;
    files.try_again(name)
}

fn order_keys(files: &Files, name: &str, keys: Vec<String>) -> Result<(), String> {
    let held = files.held()?;
    let (has, wants): (BTreeSet<_>, BTreeSet<_>) =
        (held.of(name).iter().collect(), keys.iter().collect());
    if has != wants || wants.len() != keys.len() {
        return Err(format!(
            "name every key for {name} once: {}",
            held.of(name).join(", ")
        ));
    }
    held.save(&files.order(), name, keys)?;
    files.prepare()?;
    files.try_again(name)
}

/// Delete one key of these, or all of them.
fn delete_keys(files: &Files, name: &str, key: Option<&str>) -> Result<(), String> {
    let held = files.held()?;
    let (gone, kept): (Vec<_>, Vec<_>) =
        (held.of(name).iter().cloned()).partition(|one| key.is_none_or(|key| one == key));
    if let Some(key) = key.filter(|_| gone.is_empty()) {
        return Err(format!("the broker has no key called {key} for {name}"));
    }
    for key in gone {
        let file = files.keys().join(keys::file_name(name, &key));
        absent(std::fs::remove_file(file)).map_err(|error| error.to_string())?;
    }
    held.save(&files.order(), name, kept)?;
    files.prepare().map(drop)
}

fn sign_out(files: &Files, name: &str, key: Option<&str>) -> Result<(), String> {
    match files.prepare()?.get(name) {
        Some(Source::Keys(_)) => delete_keys(files, name, key)?,
        Some(_) if key.is_some() => return Err(format!("{name} has no keys of their own names")),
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
    files.try_again(name)?;
    answer(&json!({}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_broker_models::{BrokerOffer, OfferHeader};

    /// A broker that takes keys for `ai`, and one for a GitHub App.
    fn files() -> (tempfile::TempDir, Files) {
        let directory = tempfile::tempdir().expect("directory");
        let files = Files {
            directory: directory.path().to_owned(),
        };
        let app = "[[plugins.config.\"bcode.auth-broker\".serve.relay.github_apps]]\n\
                   name = \"app\"\nclient_id = \"x\"\ninstallation_id = 1";
        let wanted = Wanted {
            version: crate::settings::VERSION,
            origin: "http://127.0.0.1:4000".to_owned(),
            listen: "127.0.0.1:4000".to_owned(),
            owners: BTreeMap::new(),
            offers: vec![BrokerOffer {
                name: "ai".to_owned(),
                title: "AI".to_owned(),
                used_by: "ai".to_owned(),
                base_url: "https://api.example".to_owned(),
                header: OfferHeader::ApiKey,
                routes: Vec::new(),
                sign_in: None,
                note: None,
            }],
            extra: Some(app.to_owned()),
            refusals: BTreeMap::new(),
            pools: BTreeMap::new(),
        };
        write(&files.wanted(), &wanted).expect("wanted");
        (directory, files)
    }

    fn names(files: &Files) -> Vec<String> {
        files.held().expect("held").of("ai").to_vec()
    }

    #[test]
    fn keys_are_added_ordered_and_deleted_by_name() {
        let (_directory, files) = files();
        save_key(&files, "ai", DEFAULT, "one\n").expect("saved");
        // As with one key ever since, it is read when a machine needs it.
        assert!(!files.again().exists());
        for key in ["work", "home"] {
            save_key(&files, "ai", key, key).expect("saved");
        }
        assert!(files.again().exists());
        assert_eq!(names(&files), ["default", "work", "home"]);
        assert!(
            save_key(&files, "app", "work", "x").is_err(),
            "an app has one"
        );
        for wrong in ["", "../x", "a b", "a+b"] {
            assert!(save_key(&files, "ai", wrong, "x").is_err(), "{wrong}");
        }
        for like in ["Work", "DEFAULT"] {
            assert!(save_key(&files, "ai", like, "x").is_err(), "{like}");
        }
        assert_eq!(names(&files), ["default", "work", "home"]);

        let order = |keys: &[&str]| {
            order_keys(
                &files,
                "ai",
                keys.iter().map(|&key| key.to_owned()).collect(),
            )
        };
        assert!(order(&["home", "work"]).is_err(), "one is missing");
        assert!(order(&["home", "work", "work"]).is_err());
        order(&["home", "work", "default"]).expect("ordered");
        // One that is replaced keeps its place.
        save_key(&files, "ai", "work", "another").expect("replaced");
        assert_eq!(names(&files), ["home", "work", "default"]);

        assert!(delete_keys(&files, "ai", Some("gone")).is_err());
        delete_keys(&files, "ai", Some("home")).expect("deleted");
        assert_eq!(names(&files), ["work", "default"]);
        delete_keys(&files, "ai", None).expect("deleted");
        assert_eq!(names(&files), Vec::<String>::new());
    }

    #[test]
    fn keys_that_a_move_would_lose_are_named() {
        let keys = |names: &[&str]| {
            let names = names.iter().map(|&name| name.to_owned()).collect();
            BTreeMap::from([("ai".to_owned(), names)])
        };
        let mut told = Told::default();
        assert_eq!(told.lacks(&keys(&["default"])), ["ai/default"]);
        // As an older Bcode tells it.
        told.signed_in.insert("ai".to_owned());
        assert_eq!(told.lacks(&keys(&["default", "work"])), ["ai/work"]);
        assert_eq!(told.lacks(&BTreeMap::new()), Vec::<String>::new());
        told.keys = keys(&["work"]);
        assert_eq!(told.lacks(&keys(&["default", "work"])), ["ai/default"]);
    }

    #[test]
    fn a_changed_key_is_tried_again_once_the_broker_starts() {
        let (_directory, files) = files();
        for key in [DEFAULT, "work"] {
            save_key(&files, "ai", key, key).expect("saved");
        }
        let rests = files.relay("keys.json");
        write(&rests, &json!({ "ai": { "work": 1 }, "app": {} })).expect("rests");
        files.begin_again().expect("begins");
        assert!(!files.again().exists());
        let left: Value = read(&rests).expect("read").expect("there");
        assert_eq!(left, json!({ "app": {} }));
        // Other reasons to start again forget nothing.
        write_bytes(&files.again(), &[]).expect("asked");
        files.begin_again().expect("begins");
        let same: Value = read(&rests).expect("read").expect("there");
        assert_eq!(same, left);
    }

    #[test]
    fn a_move_takes_every_key_its_order_and_what_rests_along() {
        let (_from, old) = files();
        for key in [DEFAULT, "work"] {
            save_key(&old, "ai", key, key).expect("saved");
        }
        order_keys(&old, "ai", vec!["work".into(), DEFAULT.into()]).expect("ordered");
        let rests = json!({ "ai": { "work": 1 } });
        write(&old.relay("keys.json"), &rests).expect("rests");
        let mut handed = serde_json::to_value(handed(&old).expect("handed")).expect("json");
        handed["keys"]["ai+../x"] = json!("not a name");
        handed["keys"]["app+work"] = json!("an app has one");

        let (_to, new) = files();
        write(&new.handed(), &handed).expect("handed");
        new.adopt(&new.prepare().expect("sources"))
            .expect("adopted");
        assert_eq!(names(&new), ["work", "default"]);
        let key = std::fs::read_to_string(new.keys().join("ai+work"));
        assert_eq!(key.expect("key"), "work");
        assert_eq!(new.held().expect("held").of("app"), Vec::<String>::new());
        let kept: Value = read(&new.relay("keys.json")).expect("read").expect("there");
        assert_eq!(kept, rests);

        // An older Bcode hands over less.
        let (_third, third) = files();
        let less = json!({ "machines": null, "usage": null, "keys": { "ai": "one" } });
        write(&third.handed(), &less).expect("handed");
        third
            .adopt(&third.prepare().expect("sources"))
            .expect("adopted");
        assert_eq!(names(&third), [DEFAULT]);
    }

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

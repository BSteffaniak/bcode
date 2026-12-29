//! What this computer knows of the user's broker. It holds no secret but the key of this computer,
//! which has a file of its own.
use bcode_auth_broker_provider_plugin::device::Device;
use bcode_broker_models::{BrokerRenamedRequest, BrokerRoute};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{Read as _, Write as _},
    path::{Path, PathBuf},
    time::Duration,
};

const VERSION: u32 = 1;
const MOST_BYTES: u64 = 4 * 1024 * 1024;

/// Where it runs.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Placed {
    /// On this computer.
    Here,
    /// On a machine of `bcode machine`.
    Machine {
        plugin_id: String,
        /// The provider's short name.
        provider: String,
        id: String,
        name: String,
    },
    /// At a service that a plugin knows.
    Service {
        plugin_id: String,
        place_id: String,
        display_name: String,
        /// The service's own name for it.
        name: String,
        /// The account that it is in, in the service's own words.
        #[serde(default)]
        account: Option<String>,
        choice: Option<String>,
    },
}

impl Placed {
    /// For the user.
    pub fn shown(&self) -> String {
        match self {
            Self::Here => "this computer".to_owned(),
            Self::Machine { provider, name, .. } => format!("the machine {provider}/{name}"),
            Self::Service {
                display_name, name, ..
            } => format!("{display_name} ({name})"),
        }
    }

    /// Whether it is this machine, whose name or identifier changed.
    pub fn is_before(&self, renamed: &BrokerRenamedRequest) -> bool {
        matches!(self, Self::Machine { plugin_id, id, .. }
            if *plugin_id == renamed.plugin_id && *id == renamed.machine)
    }

    fn follow(&mut self, renamed: &BrokerRenamedRequest) {
        if self.is_before(renamed)
            && let Self::Machine { id, name, .. } = self
        {
            id.clone_from(&renamed.now);
            name.clone_from(&renamed.name);
        }
    }

    /// What failed there, with the way out when the place itself is lost.
    pub fn or_forget(&self, error: &str) -> String {
        match self {
            Self::Here => error.to_owned(),
            _ => format!(
                "{error}. If {} is gone for good, `bcode broker down` forgets it, and `bcode broker up` \
                 then sets up a new broker.",
                self.shown()
            ),
        }
    }
}

/// Something that machines can be granted.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Known {
    pub title: String,
    pub used_by: String,
    /// How it gets there.
    pub given: Given,
    pub note: Option<String>,
    /// The first one is preferred.
    #[serde(default)]
    pub order: usize,
}

/// How the broker gets a credential.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Given {
    /// The user gives a key.
    Key,
    /// The user signs in.
    SignIn,
    /// The user's own settings for it say how.
    Settings,
}

/// The user's broker.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Broker {
    pub version: u32,
    pub placed: Placed,
    /// Its address, as every machine has it.
    pub origin: String,
    /// The port on this computer and on machines that lead to it, unless it has a public address.
    pub port: Option<u16>,
    /// What it serves on, where it runs.
    pub listen: String,
    /// What it can offer, by name.
    pub offers: BTreeMap<String, Known>,
    /// Which of these are signed in there.
    pub signed_in: BTreeSet<String>,
    /// A place that is still to be cleaned up, after a move or one that failed.
    #[serde(default)]
    pub left: Option<Placed>,
}

/// What this computer keeps, in one directory of its state.
#[derive(Clone, Debug)]
pub struct Store {
    pub directory: PathBuf,
}

/// The machines that the broker is taken to, by the name of their access.
pub type Routes = BTreeMap<String, Route>;

/// How a machine is reached.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Route {
    pub plugin_id: String,
    pub machine: String,
    /// A lasting connection would keep it awake, so it gets none.
    #[serde(default)]
    pub sleeps: bool,
    #[serde(default)]
    pub access: Access,
}

/// How far a machine's access is. It is noted before the broker is asked, so that none is forgotten
/// when the answer is lost.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    /// The broker may have admitted the machine.
    Asked,
    #[default]
    Given,
    /// The broker may still admit it.
    Ending,
}

impl From<BrokerRoute> for Route {
    fn from(route: BrokerRoute) -> Self {
        Self {
            plugin_id: route.plugin_id,
            machine: route.machine,
            sleeps: route.sleeps,
            access: Access::Asked,
        }
    }
}

impl Store {
    pub fn usual() -> Self {
        Self {
            directory: bcode_config::default_state_dir().join("broker"),
        }
    }

    /// The key of this computer, which administers the broker.
    pub fn owner_file(&self) -> PathBuf {
        self.directory.join("owner.json")
    }

    /// The key for a broker that another one is moved to.
    pub fn next_owner_file(&self) -> PathBuf {
        self.directory.join("owner-next.json")
    }

    pub fn owner(&self) -> Result<Device, String> {
        Device::open(&self.owner_file())
            .map_err(|error| format!("the key of this computer cannot be used: {error}"))
    }

    fn broker_file(&self) -> PathBuf {
        self.directory.join("broker.json")
    }

    pub fn routes_file(&self) -> PathBuf {
        self.directory.join("routes.json")
    }

    pub fn links_file(&self) -> PathBuf {
        self.directory.join("links.json")
    }

    /// Machines that were renamed while another command had the broker.
    fn renamed_file(&self) -> PathBuf {
        self.directory.join("renamed.json")
    }

    fn renamed(&self) -> Result<Vec<BrokerRenamedRequest>, String> {
        read(&self.renamed_file()).map(Option::unwrap_or_default)
    }

    /// Follow a machine that was renamed. Whoever has the broker now may still save its old name, so
    /// this counts until somebody else gets the lock.
    pub fn note_renamed(&self, renamed: BrokerRenamedRequest) -> Result<(), String> {
        let _short = self.lock_short()?;
        let mut all = self.renamed()?;
        all.push(renamed);
        write(&self.renamed_file(), &all)
    }

    /// Save what [`Self::note_renamed`] noted. Nobody may have a record that was read before.
    fn settle_renamed(&self) -> Result<(), String> {
        if !self.renamed_file().exists() {
            return Ok(());
        }
        let _short = self.lock_short()?;
        if let Some(broker) = self.broker()? {
            self.save(&broker)?;
        }
        absent(std::fs::remove_file(self.renamed_file())).map_err(|error| error.to_string())
    }

    pub fn broker(&self) -> Result<Option<Broker>, String> {
        // First, as they are deleted once the record has them.
        let renamed = self.renamed()?;
        let mut broker: Option<Broker> = read(&self.broker_file())?;
        if broker
            .as_ref()
            .is_some_and(|broker| broker.version != VERSION)
        {
            return Err("the broker was set up by a newer Bcode, so use that one".to_owned());
        }
        if let Some(broker) = &mut broker {
            for renamed in &renamed {
                broker.placed.follow(renamed);
                if let Some(left) = &mut broker.left {
                    left.follow(renamed);
                }
            }
        }
        Ok(broker)
    }

    pub fn save(&self, broker: &Broker) -> Result<(), String> {
        write(&self.broker_file(), broker)
    }

    pub fn routes(&self) -> Result<Routes, String> {
        read(&self.routes_file()).map(Option::unwrap_or_default)
    }

    /// Keep every other change of the broker out. It must not be held while a person is asked, and
    /// what was read before has to be read again.
    pub async fn lock(&self, limit: Duration) -> Result<Locked, String> {
        private(&self.directory)?;
        let file =
            File::create(self.directory.join("broker.lock")).map_err(|error| error.to_string())?;
        let begun = std::time::Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => {
                    self.settle_renamed()?;
                    return Ok(Locked { file });
                }
                Err(std::fs::TryLockError::WouldBlock) if begun.elapsed() < limit => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    return Err(
                        "another command is changing your broker; try again when it is done"
                            .to_owned(),
                    );
                }
                Err(std::fs::TryLockError::Error(error)) => return Err(error.to_string()),
            }
        }
    }

    /// For changes that are short, and also done while another command has the broker.
    fn lock_short(&self) -> Result<File, String> {
        private(&self.directory)?;
        let lock =
            File::create(self.directory.join("routes.lock")).map_err(|error| error.to_string())?;
        lock.lock().map_err(|error| error.to_string())?;
        Ok(lock)
    }

    /// Change the routes, whoever has the broker.
    pub fn change_routes(&self, change: impl FnOnce(&mut Routes)) -> Result<(), String> {
        let _short = self.lock_short()?;
        let mut routes = self.routes()?;
        change(&mut routes);
        write(&self.routes_file(), &routes)
    }

    /// Forget the broker, with the key of this computer.
    pub fn forget(&self) -> Result<(), String> {
        for file in [
            self.broker_file(),
            self.renamed_file(),
            self.routes_file(),
            self.links_file(),
            self.next_owner_file(),
            self.owner_file(),
        ] {
            absent(std::fs::remove_file(&file))
                .map_err(|error| format!("could not delete {}: {error}", file.display()))?;
        }
        Ok(())
    }
}

/// Whoever has this may change the broker. Others wait until it is dropped.
#[derive(Debug)]
pub struct Locked {
    file: File,
}

impl Drop for Locked {
    fn drop(&mut self) {
        // Closing it alone may end the lock later: a program that is just being started has the file too.
        let _ = self.file.unlock();
    }
}

impl Broker {
    pub const fn new(placed: Placed, origin: String, port: Option<u16>, listen: String) -> Self {
        Self {
            version: VERSION,
            placed,
            origin,
            port,
            listen,
            offers: BTreeMap::new(),
            signed_in: BTreeSet::new(),
            left: None,
        }
    }
}

/// Nothing to delete is as good as deleted.
pub fn absent(result: std::io::Result<()>) -> std::io::Result<()> {
    match result {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

pub fn private(directory: &Path) -> Result<(), String> {
    bcode_confined_fs::create_private_dir_all(directory)
        .map_err(|error| format!("could not create {}: {error}", directory.display()))
}

/// Read a file of ours, if there is one.
pub fn read<T: DeserializeOwned>(file: &Path) -> Result<Option<T>, String> {
    let failed = |error: String| format!("could not read {}: {error}", file.display());
    let opened = match File::open(file) {
        Ok(opened) => opened,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(failed(error.to_string())),
    };
    let mut bytes = Vec::new();
    (opened.take(MOST_BYTES).read_to_end(&mut bytes)).map_err(|error| failed(error.to_string()))?;
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|error| failed(error.to_string()))
}

pub fn write(file: &Path, value: &impl Serialize) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(value).map_err(|error| error.to_string())?;
    write_bytes(file, &bytes)
}

/// Replace a file that only its user can read, so that a crash leaves the old one or the new one.
pub fn write_bytes(file: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = file.parent().ok_or("the file has no directory")?;
    private(parent)?;
    let mut name = file.file_name().unwrap_or_default().to_owned();
    name.push(format!(".new-{}", std::process::id()));
    let staged = file.with_file_name(name);
    let _ = std::fs::remove_file(&staged);
    let options = bcode_confined_fs::OpenOptions::new()
        .write(true)
        .private(true)
        .creation(bcode_confined_fs::Creation::New);
    bcode_confined_fs::open_file_path(&staged, options)
        .and_then(|mut output| {
            output.write_all(bytes)?;
            output.sync_all()
        })
        .and_then(|()| std::fs::rename(&staged, file))
        .map_err(|error| {
            let _ = std::fs::remove_file(&staged);
            format!("could not write {}: {error}", file.display())
        })
}

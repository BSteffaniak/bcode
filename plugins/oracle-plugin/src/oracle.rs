//! The machines of one account, through its `oci` command.
use crate::placing::{MEMORY_HOUR, PROCESSOR_HOUR};
use crate::{
    cloud::{Cloud, ELSEWHERE, Instance, MACHINE, OURS, SHAPE, parsed},
    free::{self, Count, NOTHING_MORE, Need},
    network::{self, Left, Place},
    oci::{FAILED, Failure, INSTALL, NOT_FOUND, Oci, SIGNED_OUT, Service, UNSUPPORTED, encoded},
    settings::{Login, NOT_SIGNED_IN, Settings, config_file, has_profile, is_ocid, profile_name},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use bcode_machine_models::{
    AccountCheck, Machine, MachineCommand, MachineCreateRequest, MachineList, MachineProviderInfo,
    MachineState, OtherSizes, Refused,
};
use bcode_machine_ssh::{Access, Answer, HostKey, cloud_config};
use serde_json::json;
use std::{
    collections::BTreeMap,
    fs::File,
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

/// The tag with the attempt that made a machine.
pub const ATTEMPT: &str = "bcode-attempt";
/// The tag with the key that a machine has to show.
const HOST_KEY: &str = "bcode-host-key";
/// The tag that says whose key opens it.
const OPENED_BY: &str = "bcode-key";
/// The user of Ubuntu's images.
const USER: &str = "ubuntu";
/// It is there once a new machine has set itself up.
const SET_UP: &str = "test -e /var/lib/cloud/instance/boot-finished";
/// What Bcode needs on a machine besides what the system has.
const PACKAGES: [&str; 2] = ["git", "curl"];
/// How long to go on removing the network. Machines take a minute or two until they are gone.
const TIDYING: Duration = Duration::from_mins(15);
/// So many looks in a row have to find something of the user's in the network before it is left to
/// them, as the addresses of a deleted machine go a moment after it.
const LOOKS: usize = 20;
/// How long a new machine may be missing in the service's list.
const LISTED_AFTER: Duration = Duration::from_mins(10);
/// How often all is counted after a machine was made, before that decides about it.
const COUNTS: u32 = 3;
const NOT_ALLOWED: &str = "`oci` is signed in to Oracle Cloud here, but Bcode only uses that account \
     once you say so: `bcode machine login oracle`";
/// Signs in where that is needed, and then notes that the user allowed the account. It gets a question
/// that has to be answered first, the file to note it in, the profile, and the command.
const SIGN_IN: &str = r#"question=$1 note=$2 profile=$3; shift 3
if [ -n "$question" ]; then
    printf '%s [y/N] ' "$question" >&2; read -r answer
    case $answer in [yY] | [yY][eE][sS]) ;; *) echo 'nothing was changed' >&2; exit 1 ;; esac
fi
if [ "$#" -gt 0 ]; then "$@" || exit 1; fi
printf %s "$profile" >"$note""#;
const ONLY_THERE: &str = "only the computer that made this machine has the key for it";

/// What a size has, and whether only paid ones are so large.
pub struct Sized {
    pub name: &'static str,
    pub processors: u32,
    /// GB.
    pub memory: u32,
    pub is_paid: bool,
}

/// The usual one first. One of Oracle's processors here is a whole core.
pub const SIZES: [Sized; 4] = [
    Sized {
        name: "default",
        processors: 2,
        memory: 12,
        is_paid: false,
    },
    Sized {
        name: "small",
        processors: 1,
        memory: 6,
        is_paid: false,
    },
    Sized {
        name: "large",
        processors: 4,
        memory: 24,
        is_paid: true,
    },
    Sized {
        name: "xlarge",
        processors: 8,
        memory: 48,
        is_paid: true,
    },
];

impl Sized {
    /// The one of that name, or the usual one, as far as it is allowed.
    pub fn of(name: Option<&str>, settings: &Settings) -> Result<&'static Self, Failure> {
        let name = name.unwrap_or(SIZES[0].name);
        let impossible = |message: String| Failure::failed(message).because(Refused::Impossible);
        let size = SIZES.iter().find(|size| size.name == name);
        let size = size.ok_or_else(|| impossible(format!("there is no size {name} here")))?;
        if size.is_paid && !settings.paid {
            return Err(impossible(format!(
                "a machine of the size {name} costs money, which needs `paid = true`"
            )));
        }
        Ok(size)
    }

    pub fn need(&self, settings: &Settings) -> Need {
        Need {
            processors: f64::from(self.processors),
            memory: f64::from(self.memory),
            disk: Some(f64::from(settings.disk_gb)),
        }
    }
}

/// Everything that the provider works with.
pub struct Oracle {
    pub program: PathBuf,
    pub ssh: PathBuf,
    /// The file of the `oci` command with its sign-ins.
    pub config_file: PathBuf,
    /// What this computer remembers of the machines.
    pub state: PathBuf,
    pub access: Access,
    /// The time between two looks at something that is on its way.
    pub pause: Duration,
    /// Instead of the user's settings.
    pub settings: Option<Settings>,
    /// Instead of the service.
    pub service: Option<Arc<dyn Service>>,
    /// The home regions of accounts, which never change.
    pub homes: Mutex<BTreeMap<String, String>>,
    pub signed_out: Arc<AtomicBool>,
    pub is_tidying: AtomicBool,
    /// Somebody asked for that since it last began.
    pub is_tidying_wanted: AtomicBool,
}

impl Default for Oracle {
    fn default() -> Self {
        let home = std::env::home_dir().unwrap_or_default();
        let directory = |variable: &str, usual: &str| {
            let named = std::env::var_os(variable).filter(|path| !path.is_empty());
            let base = named.map_or_else(|| home.join(usual), PathBuf::from);
            base.join("bcode")
        };
        Self {
            program: "oci".into(),
            ssh: "ssh".into(),
            config_file: config_file(),
            state: directory("XDG_STATE_HOME", ".local/state").join("oracle-machines"),
            access: Access::new(directory("XDG_CONFIG_HOME", ".config").join("oracle-ssh")),
            pause: Duration::from_secs(3),
            settings: None,
            service: None,
            homes: Mutex::default(),
            signed_out: Arc::default(),
            is_tidying: AtomicBool::new(false),
            is_tidying_wanted: AtomicBool::new(false),
        }
    }
}

fn unsaved(error: &io::Error) -> Failure {
    let message = format!("could not save what is needed for the machine: {error}");
    Failure::failed(message).because(Refused::Impossible)
}

/// Write a file of what this computer remembers.
fn note(path: &Path, text: &str) -> io::Result<()> {
    let directory = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    bcode_confined_fs::create_private_dir_all(directory)?;
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    io::Write::write_all(&mut file, text.as_bytes())?;
    bcode_confined_fs::persist(file, path).map(drop)
}

/// What came of a start.
pub enum Started {
    On(Machine),
    /// Nothing, as the user has to know this first.
    Asks {
        why: String,
        name: String,
    },
}

/// Whether a program is installed.
fn is_installed(program: &Path) -> bool {
    if program.components().count() > 1 {
        return program.is_file();
    }
    let paths = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&paths).any(|path| path.join(program).is_file())
}

impl Oracle {
    pub fn settings(&self) -> Result<Settings, Failure> {
        self.settings.clone().map_or_else(Settings::load, Ok)
    }

    /// The sign-in that Bcode may use, as far as it can be seen without asking the service.
    fn login(&self) -> Result<(Settings, Login), Failure> {
        let settings = self.settings()?;
        if !is_installed(&self.program) {
            return Err(Failure::new(crate::oci::MISSING, INSTALL).because(Refused::Impossible));
        }
        let login = Login::read(&self.config_file, settings.profile.as_deref())?;
        self.take_consent(&settings, &login)
            .map_err(|error| unsaved(&error))?;
        if !self.may_use(&settings, &login) {
            return Err(Failure::new(NOT_SIGNED_IN, NOT_ALLOWED).because(Refused::Impossible));
        }
        Ok((settings, login))
    }

    /// The account of a sign-in, in its home region.
    fn account(&self, settings: &Settings, login: &Login) -> Result<Cloud, Failure> {
        let service = self.service.clone().unwrap_or_else(|| {
            let (program, file) = (self.program.clone(), self.config_file.clone());
            Arc::new(Oci::new(program, file, settings, login))
        });
        let compartment = settings.compartment.clone();
        let cloud = Cloud {
            service,
            compartment: compartment.unwrap_or_else(|| login.tenancy.clone()),
            tenancy: login.tenancy.clone(),
            region: login.region.clone(),
            signed_out: self.signed_out.clone(),
        };
        let known = {
            let homes = self.homes.lock().unwrap_or_else(PoisonError::into_inner);
            homes.get(&login.tenancy).cloned()
        };
        if let Some(region) = known {
            return Ok(Cloud { region, ..cloud });
        }
        let cloud = cloud.at_home()?;
        let mut homes = self.homes.lock().unwrap_or_else(PoisonError::into_inner);
        homes.insert(login.tenancy.clone(), cloud.region.clone());
        drop(homes);
        Ok(cloud)
    }

    /// The account that is used, in its home region.
    pub fn open(&self) -> Result<(Settings, Cloud), Failure> {
        let (settings, login) = self.login()?;
        let cloud = self.account(&settings, &login)?;
        Ok((settings, cloud))
    }

    // ---- Whether the user allowed the account, which may be an employer's.

    fn allowed_file(&self, tenancy: &str) -> PathBuf {
        self.state.join("allowed").join(tenancy)
    }

    /// The file in which the sign-in notes the profile whose account is allowed from then on.
    fn consent_file(&self) -> PathBuf {
        self.state.join("consent")
    }

    /// Note the account that the sign-in was for.
    fn take_consent(&self, settings: &Settings, login: &Login) -> io::Result<()> {
        let file = self.consent_file();
        let profile = match std::fs::read_to_string(&file) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            read => read?,
        };
        if profile == profile_name(settings.profile.as_deref()) {
            note(&self.allowed_file(&login.tenancy), "")?;
        }
        match std::fs::remove_file(file) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    fn may_use(&self, settings: &Settings, login: &Login) -> bool {
        settings.is_written || self.allowed_file(&login.tenancy).is_file()
    }

    /// Whether the user ever wanted this. The `oci` command alone may be there for other things.
    fn is_set_up(&self) -> bool {
        // Settings with a mistake were written too.
        self.settings().map_or(true, |settings| {
            let login = Login::read(&self.config_file, settings.profile.as_deref());
            settings.is_written || login.is_ok_and(|login| self.may_use(&settings, &login))
        })
    }

    pub fn describe(&self) -> MachineProviderInfo {
        let problem = self.login().err().map(|failure| failure.message);
        let was_refused = self.signed_out.load(Ordering::Relaxed);
        MachineProviderInfo {
            provider_id: "oracle".to_owned(),
            display_name: "Oracle Cloud".to_owned(),
            not_set_up: !self.is_set_up(),
            problem: problem.or_else(|| was_refused.then(|| SIGNED_OUT.to_owned())),
            existing: false,
            no_copies: true,
            disposable: false,
        }
    }

    pub fn lacks_sign_in(&self) -> bool {
        match self.login() {
            Ok(_) => self.signed_out.load(Ordering::Relaxed),
            Err(failure) => failure.code == NOT_SIGNED_IN,
        }
    }

    /// The command that signs in where that is needed, and notes that the account may be used. It has
    /// the user's terminal, unless it is to take a token.
    pub fn sign_in(&self, token: bool) -> Result<MachineCommand, Failure> {
        let settings = self.settings()?;
        if !is_installed(&self.program) {
            return Err(Failure::new(crate::oci::MISSING, INSTALL));
        }
        let profile = profile_name(settings.profile.as_deref());
        let login = Login::read(&self.config_file, settings.profile.as_deref());
        let refused = match &login {
            Ok(login) => {
                let cloud = self.account(&settings, login);
                // The home region may be known, and the service is to be asked now.
                cloud.and_then(|cloud| cloud.regions()).err()
            }
            Err(failure) => Some(failure.clone()),
        };
        let file = self.config_file.display().to_string();
        let command: Vec<String> = match &refused {
            None => Vec::new(),
            Some(failure) if failure.code != NOT_SIGNED_IN => return Err(failure.clone()),
            Some(_) if token => {
                let says = "Oracle Cloud has no token to give here; use `bcode machine login oracle` \
                     in a terminal";
                let args = ["-c", r#"printf '%s\n' "$0" >&2; exit 1"#, says];
                return Ok(MachineCommand {
                    program: "sh".to_owned(),
                    args: args.map(str::to_owned).to_vec(),
                });
            }
            Some(_) => {
                let program = self.program.display().to_string();
                let how: &[&str] = match &login {
                    // One with a token is made anew as such.
                    Ok(login) if login.is_session => {
                        &["session", "authenticate", "--region", &login.region]
                    }
                    _ => &["setup", "bootstrap"],
                };
                let of = ["--profile-name", &profile, "--config-location", &file];
                let words = std::iter::once(&*program).chain(how.iter().copied());
                words.chain(of).map(str::to_owned).collect()
            }
        };
        let question = if !command.is_empty() && has_profile(&self.config_file, &profile) {
            format!(
                "The profile {profile} in {file} does not work. Replace it with a new sign-in? Other \
                 programs that use it get the new one too."
            )
        } else {
            String::new()
        };
        bcode_confined_fs::create_private_dir_all(&self.state).map_err(|error| unsaved(&error))?;
        // What the service said of the last one is no longer so.
        self.signed_out.store(false, Ordering::Relaxed);
        let note = self.consent_file().display().to_string();
        let args = ["-c", SIGN_IN, "sh", &question, &note, &profile].map(str::to_owned);
        Ok(MachineCommand {
            program: "sh".to_owned(),
            args: args.into_iter().chain(command).collect(),
        })
    }

    /// Whether everything works, also the count without which nothing is made.
    pub fn check(&self) -> Result<AccountCheck, Failure> {
        let (settings, cloud) = self.open()?;
        let account = cloud.get(&cloud.identity(&format!("tenancies/{}", encoded(&cloud.tenancy))));
        let name = account.ok().and_then(|account| {
            let name = account["name"].as_str()?;
            Some(name.to_owned())
        });
        let account = name.map_or_else(
            || cloud.region.clone(),
            |name| format!("{name}, {}", cloud.region),
        );
        let mut problems = Vec::new();
        problems.extend(cloud.machines().err().map(|failure| failure.message));
        if !settings.paid {
            let used = free::used(&cloud);
            match free::count(&used, NOTHING_MORE) {
                Count::Fits => self.all_checked(),
                Count::Over(failure) => problems.push(failure.message),
                Count::Unknown(_) => {}
            }
            let pools = free::pools(&used, SIZES[1].need(&settings));
            let unknown = pools.iter().filter(|pool| pool.used.is_none());
            problems.extend(unknown.map(|pool| {
                let title = &pool.title;
                format!("it is not known how much is used of the {title}, so no machine is made")
            }));
        }
        // The file has why its network could not be removed.
        let network = std::fs::read_to_string(self.network_file(&cloud)).unwrap_or_default();
        if !network.is_empty() {
            problems.push(network);
        }
        if !is_installed(&self.ssh) {
            problems.push("install `ssh`, by which machines are reached".to_owned());
        }
        Ok(AccountCheck {
            account: Some(account),
            problems,
        })
    }

    // ---- What this computer remembers.

    /// The file that says at which address a machine answered since it was turned on.
    fn ready_file(&self, id: &str) -> PathBuf {
        self.state.join("ready").join(id)
    }

    fn ready_at(&self, id: &str) -> Option<String> {
        std::fs::read_to_string(self.ready_file(id)).ok()
    }

    fn set_ready(&self, id: &str, address: &str) -> io::Result<()> {
        note(&self.ready_file(id), address)
    }

    fn unready(&self, id: &str) {
        // Without it, the machine is only asked once more.
        let _ = std::fs::remove_file(self.ready_file(id));
    }

    /// Only one at a time counts what is free and makes something, or removes the network.
    pub fn locked(&self) -> Result<File, Failure> {
        let lock = || {
            bcode_confined_fs::create_private_dir_all(&self.state)?;
            let file = File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(self.state.join("lock"))?;
            file.lock()?;
            Ok(file)
        };
        lock().map_err(|error| unsaved(&error))
    }

    /// It is there as long as the network may be, in this account and compartment. It holds why that
    /// could not be removed, when that is so.
    fn network_file(&self, cloud: &Cloud) -> PathBuf {
        self.state.join("networks").join(cloud.project())
    }

    /// The files of machines of which it could not be checked whether they are free.
    fn unchecked(&self) -> PathBuf {
        self.state.join("unchecked")
    }

    /// All that is there was counted, and it is free.
    fn all_checked(&self) {
        // What stays only says that somebody should check again.
        let _ = std::fs::remove_dir_all(self.unchecked());
    }

    /// The file that says in which account and compartment a machine was made.
    fn made_file(&self, id: &str) -> PathBuf {
        self.state.join("made").join(id)
    }

    fn made_in(&self, id: &str) -> Option<String> {
        std::fs::read_to_string(self.made_file(id)).ok()
    }

    /// Remember where machines are, so that they are still told of when another place is configured.
    fn remember(&self, cloud: &Cloud, instances: &[Instance]) -> io::Result<()> {
        for one in instances.iter().filter(|one| is_ocid(&one.id, "instance")) {
            if self.made_in(&one.id).is_none() {
                note(&self.made_file(&one.id), &cloud.project())?;
            }
        }
        Ok(())
    }

    /// Forget a machine that is gone, or as good as.
    fn forget(&self, id: &str) {
        self.unready(id);
        // It is of no use, and does no harm.
        let _ = self.access.forget(id);
        let _ = std::fs::remove_file(self.made_file(id));
        let _ = std::fs::remove_file(self.unchecked().join(id));
    }

    /// How many machines are in another account or compartment than this one, whose machines are these.
    fn elsewhere(&self, cloud: &Cloud, instances: &[Instance]) -> io::Result<usize> {
        let made = match std::fs::read_dir(self.state.join("made")) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
            made => made?,
        };
        let mut count = 0;
        for one in made {
            let one = one?;
            let name = one.file_name();
            let Some(id) = name.to_str().filter(|id| is_ocid(id, "instance")) else {
                continue;
            };
            let Some(project) = self.made_in(id) else {
                continue;
            };
            if project != cloud.project() {
                count += 1;
            } else if !instances.iter().any(|instance| instance.id == id) {
                // One that was just forgotten has none.
                let made = one.metadata().and_then(|file| file.modified()).ok();
                let age = made.and_then(|made| made.elapsed().ok());
                if age.is_some_and(|age| age > LISTED_AFTER) {
                    self.forget(id);
                }
            }
        }
        Ok(count)
    }

    // ---- Machines.

    /// One that Bcode made here, and that is not deleted.
    fn instance(&self, cloud: &Cloud, id: &str) -> Result<Instance, Failure> {
        let gone =
            || Failure::new(NOT_FOUND, "there is no such machine").because(Refused::Impossible);
        let elsewhere = || Failure::failed(ELSEWHERE).because(Refused::Impossible);
        if !is_ocid(id, "instance") {
            return Err(gone());
        }
        // From here it would look as if it were gone.
        if self
            .made_in(id)
            .is_some_and(|project| project != cloud.project())
        {
            return Err(elsewhere());
        }
        let instance = cloud.instance(id)?.ok_or_else(gone)?;
        let is_here = instance["compartmentId"] == *cloud.compartment;
        let instance: Instance = parsed(instance)?;
        if !instance.is_ours() || instance.is_gone() {
            return Err(gone());
        }
        if is_here {
            Ok(instance)
        } else {
            Err(elsewhere())
        }
    }

    /// Words of this computer's key by which a machine that it opens is recognised.
    fn own_key(&self) -> io::Result<String> {
        let key = self.access.public_key()?;
        let words = key.split(' ').nth(1).unwrap_or_default();
        let start = words.len().saturating_sub(24);
        Ok(words[start..].to_owned())
    }

    fn opens(&self, instance: &Instance) -> bool {
        let key = self.own_key();
        key.is_ok_and(|key| instance.tag(OPENED_BY) == Some(&key))
    }

    /// Whether it can be used, and otherwise why not.
    fn look(&self, cloud: &Cloud, instance: &Instance) -> (MachineState, Option<String>) {
        if !self.opens(instance) {
            return (MachineState::Running, Some(ONLY_THERE.to_owned()));
        }
        if self.ready_at(&instance.id).is_some() {
            return (MachineState::Running, None);
        }
        let starting = |detail: &str| (MachineState::Starting, Some(detail.to_owned()));
        let address = match cloud.address(&instance.id) {
            Ok(Some(address)) => address,
            Ok(None) => return starting("it gets its address"),
            Err(failure) => return starting(&failure.message),
        };
        let connection = match self.connection(instance, &address) {
            Ok(connection) => connection,
            Err(failure) => return (MachineState::Failed, Some(failure.message)),
        };
        match connection.ask(SET_UP) {
            Answer::Ran(true) => match self.set_ready(&instance.id, &address) {
                Ok(()) => (MachineState::Running, None),
                Err(error) => starting(&unsaved(&error).message),
            },
            Answer::Ran(false) => starting("it sets itself up"),
            // Its own keys come a moment after it answers.
            Answer::Asks => starting("it does not take the key yet"),
            Answer::OtherHostKey => starting(
                "it does not show the key that it was made with, so nothing connects to it",
            ),
            Answer::Silent(_) => starting("it does not answer yet"),
            Answer::NoProgram(reason) => starting(&reason),
        }
    }

    fn connection(
        &self,
        instance: &Instance,
        address: &str,
    ) -> Result<bcode_machine_ssh::Connection, Failure> {
        let id = &instance.id;
        if !self.access.trusts(id) {
            // It was made, and its answer never came. The signed-in service has its key.
            let key = instance.tag(HOST_KEY);
            let key = key.ok_or_else(|| Failure::failed("it lost its tags, so it is not known"))?;
            self.access
                .trust(id, key)
                .map_err(|error| unsaved(&error))?;
        }
        self.access
            .connection(&self.ssh, id, &format!("{USER}@{address}"))
            .map_err(|error| unsaved(&error))
    }

    pub fn machine(&self, cloud: &Cloud, instance: &Instance) -> Machine {
        let (state, detail) = match &*instance.lifecycle_state {
            "RUNNING" => self.look(cloud, instance),
            "STOPPING" => (MachineState::Stopping, None),
            "STOPPED" => (MachineState::Stopped, None),
            // Such as MOVING, which Oracle does by itself.
            _ => (MachineState::Starting, None),
        };
        if matches!(state, MachineState::Stopping | MachineState::Stopped) {
            self.unready(&instance.id);
        }
        let need = free::need_of(instance);
        let size = SIZES.iter().find(|size| {
            need.is_some_and(|need| {
                (need.processors - f64::from(size.processors)).abs() < 0.01
                    && (need.memory - f64::from(size.memory)).abs() < 0.01
            })
        });
        let name = instance.display_name.clone();
        let name = name
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| "without a name".to_owned());
        let unchecked = self.unchecked().join(&instance.id).is_file().then(|| {
            format!(
                "it could not be checked whether this machine is free: `bcode machine providers \
                 --check` tries again, and `bcode machine delete oracle/{name}` deletes it"
            )
        });
        let details: Vec<_> = detail.into_iter().chain(unchecked).collect();
        Machine {
            id: instance.id.clone(),
            name,
            state,
            detail: (!details.is_empty()).then(|| details.join("; ")),
            stops_at: None,
            size: size.map(|size| size.name.to_owned()),
        }
    }

    pub fn list(self: &Arc<Self>) -> Result<MachineList, Failure> {
        let (_, cloud) = self.open()?;
        let instances = cloud.machines()?;
        if instances.is_empty() {
            self.tidy(&cloud);
        }
        let elsewhere = self
            .remember(&cloud, &instances)
            .and_then(|()| self.elsewhere(&cloud, &instances))
            .map_err(|error| unsaved(&error))?;
        let are = match elsewhere {
            0 => None,
            1 => Some("1 machine is".to_owned()),
            more => Some(format!("{more} machines are")),
        };
        let problems = are.map(|are| {
            format!(
                "{are} not shown, in another account or compartment of Oracle Cloud than the one that \
                 is configured now; a machine there may still run"
            )
        });
        Ok(MachineList {
            machines: instances
                .iter()
                .map(|one| self.machine(&cloud, one))
                .collect(),
            problems: problems.into_iter().collect(),
        })
    }

    pub fn get(&self, id: &str) -> Result<Machine, Failure> {
        let (_, cloud) = self.open()?;
        Ok(self.machine(&cloud, &self.instance(&cloud, id)?))
    }

    pub fn reach(&self, id: &str, terminal: bool) -> Result<MachineCommand, Failure> {
        // Without the service where that is possible, as this is asked for every command.
        if let (Some(address), true) = (self.ready_at(id), self.access.trusts(id)) {
            let address = format!("{USER}@{address}");
            let connection = self.access.connection(&self.ssh, id, &address);
            let connection = connection.map_err(|error| unsaved(&error))?;
            return Ok(connection.command(terminal));
        }
        let (_, cloud) = self.open()?;
        let instance = self.instance(&cloud, id)?;
        if !self.opens(&instance) {
            return Err(Failure::failed(ONLY_THERE));
        }
        let address = cloud.address(id)?;
        let address = address.ok_or_else(|| Failure::failed("the machine has no address now"))?;
        Ok(self.connection(&instance, &address)?.command(terminal))
    }

    fn act(&self, cloud: &Cloud, id: &str, action: &str) -> Result<Machine, Failure> {
        let path = format!("instances/{}?action={action}", encoded(id));
        self.unready(id);
        let instance = cloud.post(&cloud.compute(&path), None)?;
        Ok(self.machine(cloud, &parsed(instance)?))
    }

    /// Turn a machine on, if that is free like a new one.
    pub fn start(&self, id: &str) -> Result<Machine, Failure> {
        match self.start_after(id, false)? {
            Started::On(machine) => Ok(machine),
            Started::Asks { why, name } => Err(Failure::failed(format!(
                "{why}; if you mean it, use `bcode machine start oracle/{name} --yes`"
            ))
            .because(Refused::Impossible)),
        }
    }

    /// The same. When it cannot be told whether it is free, the user decides: what is on the machine
    /// must not be out of reach because of that. What is too much for certain stays refused.
    pub fn start_after(&self, id: &str, agreed: bool) -> Result<Started, Failure> {
        self.start_as(id, None, agreed)
    }

    /// The sizes that it can start with instead of its own. Its disk stays as it is.
    pub fn sizes_for(&self, id: &str) -> Result<OtherSizes, Failure> {
        let (settings, cloud) = self.open()?;
        let instance = self.instance(&cloud, id)?;
        let now = self.machine(&cloud, &instance).size;
        if instance.shape != SHAPE {
            return Ok(OtherSizes {
                now,
                sizes: Vec::new(),
                why: Some("only machines on Oracle's ARM processors change their size".to_owned()),
            });
        }
        let has = free::need_of(&instance);
        let is_now = |size: &Sized| {
            has.is_some_and(|has| {
                let need = size.need(&settings);
                (need.processors, need.memory) == (has.processors, has.memory)
            })
        };
        let other = SIZES.iter().filter(|size| !size.is_paid || settings.paid);
        let sizes: Vec<_> = (other.filter(|size| !is_now(size)))
            .map(|size| size.name.to_owned())
            .collect();
        let is_paid_missing = !settings.paid && SIZES.iter().any(|size| size.is_paid);
        let why = (is_paid_missing || sizes.is_empty())
            .then(|| "the other sizes cost money, which needs `paid = true`".to_owned());
        Ok(OtherSizes { now, sizes, why })
    }

    /// Start one that is off with another size.
    pub fn start_sized(&self, id: &str, size: &str, agreed: bool) -> Result<Started, Failure> {
        let (settings, _) = self.open()?;
        self.start_as(id, Some(Sized::of(Some(size), &settings)?), agreed)
    }

    fn start_as(&self, id: &str, other: Option<&Sized>, agreed: bool) -> Result<Started, Failure> {
        let (settings, cloud) = self.open()?;
        let _lock = self.locked()?;
        let instance = self.instance(&cloud, id)?;
        match &*instance.lifecycle_state {
            "STOPPED" => {}
            "STOPPING" => {
                return Err(Failure::failed(
                    "it is still stopping; start it in a minute",
                ));
            }
            _ if other.is_some() => {
                return Err(Failure::failed(
                    "it runs; its size changes only while it is off",
                ));
            }
            _ => return Ok(Started::On(self.machine(&cloud, &instance))),
        }
        if other.is_some() && instance.shape != SHAPE {
            return Err(Failure::failed(
                "only machines on Oracle's ARM processors change their size",
            )
            .because(Refused::Impossible));
        }
        if !settings.paid {
            // Its disk is there already.
            let need = other.map(|size| Need {
                disk: None,
                ..size.need(&settings)
            });
            let need = need.or_else(|| free::need_of(&instance)).ok_or_else(|| {
                let message = "it is no longer of a kind that is free, which needs `paid = true`";
                Failure::failed(message).because(Refused::Limit)
            })?;
            match free::count(&free::used(&cloud), need) {
                Count::Fits => self.all_checked(),
                Count::Over(failure) => return Err(failure),
                Count::Unknown(_) if agreed => {}
                Count::Unknown(what) => {
                    let hour = need
                        .processors
                        .mul_add(PROCESSOR_HOUR, need.memory * MEMORY_HOUR);
                    return Ok(Started::Asks {
                        why: format!(
                            "it is not known how much the account uses of the {what}, so this \
                             machine might cost money, by the price list {hour:.3} USD an hour"
                        ),
                        name: self.machine(&cloud, &instance).name,
                    });
                }
            }
        }
        if let Some(size) = other {
            let address = cloud.compute(&format!("instances/{}", encoded(id)));
            let config = json!({ "ocpus": size.processors, "memoryInGBs": size.memory });
            cloud.put(&address, json!({ "shapeConfig": config }))?;
        }
        self.act(&cloud, id, "START").map(Started::On)
    }

    pub fn stop(&self, id: &str) -> Result<Machine, Failure> {
        let (_, cloud) = self.open()?;
        let instance = self.instance(&cloud, id)?;
        if matches!(&*instance.lifecycle_state, "STOPPED" | "STOPPING") {
            return Ok(self.machine(&cloud, &instance));
        }
        self.act(&cloud, id, "SOFTSTOP")
    }

    /// Turn it off and on at once, which its system does not notice before.
    pub fn recover(&self, id: &str) -> Result<Machine, Failure> {
        let (_, cloud) = self.open()?;
        if self.instance(&cloud, id)?.lifecycle_state != "RUNNING" {
            return self.start(id);
        }
        self.act(&cloud, id, "RESET")
    }

    pub fn rename(&self, id: &str, name: &str) -> Result<Machine, Failure> {
        let (_, cloud) = self.open()?;
        self.instance(&cloud, id)?;
        let address = cloud.compute(&format!("instances/{}", encoded(id)));
        let instance = cloud.put(&address, serde_json::json!({ "displayName": name }))?;
        Ok(self.machine(&cloud, &parsed(instance)?))
    }

    pub fn delete(self: &Arc<Self>, id: &str) -> Result<(), Failure> {
        let (_, cloud) = self.open()?;
        match self.instance(&cloud, id) {
            Ok(_) => cloud.terminate(id)?,
            Err(failure) if failure.is_gone() => {}
            Err(failure) => return Err(failure),
        }
        if is_ocid(id, "instance") {
            self.forget(id);
        }
        self.tidy(&cloud);
        Ok(())
    }

    // ---- The network goes with the last machine.

    /// Remove the network beside everything else, as that takes until the last machine is gone. When
    /// this process ends before, the next one that lists the machines goes on.
    pub fn tidy(self: &Arc<Self>, cloud: &Cloud) {
        if !self.network_file(cloud).is_file() {
            return;
        }
        self.is_tidying_wanted.store(true, Ordering::SeqCst);
        if self.is_tidying.swap(true, Ordering::SeqCst) {
            // Whoever does it looks once more, as the last machine may be gone only now.
            return;
        }
        let (oracle, cloud) = (self.clone(), cloud.clone());
        std::thread::spawn(move || {
            loop {
                while oracle.is_tidying_wanted.swap(false, Ordering::SeqCst) {
                    oracle.tidy_now(&cloud);
                }
                oracle.is_tidying.store(false, Ordering::SeqCst);
                // Somebody may have asked right before that, and left it to this one.
                if !oracle.is_tidying_wanted.load(Ordering::SeqCst)
                    || oracle.is_tidying.swap(true, Ordering::SeqCst)
                {
                    return;
                }
            }
        });
    }

    fn tidy_now(&self, cloud: &Cloud) {
        let end = Instant::now() + TIDYING;
        let mut others = 0;
        while others < LOOKS && Instant::now() < end {
            match self.tidied(cloud) {
                // What cannot be looked at now is left for the next list.
                Ok(Left::Nothing) | Err(_) => return,
                Ok(Left::Others) => others += 1,
                Ok(Left::Some) => others = 0,
            }
            std::thread::sleep(self.pause);
        }
    }

    /// Do what can be done now, and tell what is left to do. Why nothing can be done is noted for
    /// [`Self::check`].
    fn tidied(&self, cloud: &Cloud) -> Result<Left, Failure> {
        let _lock = self.locked()?;
        let done = self.tidy_once(cloud);
        let file = self.network_file(cloud);
        if file.is_file() {
            let why = done.as_ref().err().map_or_else(String::new, |failure| {
                format!(
                    "the network of the machines is still there, which costs nothing: {}; `bcode \
                     machine list` tries again to remove it",
                    failure.message
                )
            });
            note(&file, &why).map_err(|error| unsaved(&error))?;
        }
        done
    }

    fn tidy_once(&self, cloud: &Cloud) -> Result<Left, Failure> {
        let mut machines: Vec<Instance> = cloud.listed("instances", &cloud.compartment, "")?;
        machines.retain(Instance::is_ours);
        if machines.iter().any(|one| !one.is_gone()) {
            return Ok(Left::Nothing);
        }
        if machines
            .iter()
            .any(|one| one.lifecycle_state == "TERMINATING")
        {
            return Ok(Left::Some);
        }
        let left = network::remove(cloud)?;
        if left == Left::Nothing {
            std::fs::remove_file(self.network_file(cloud)).map_err(|error| unsaved(&error))?;
        }
        Ok(left)
    }

    /// Make a machine for an attempt. A failure with a reason means that there is none.
    pub fn make(
        self: &Arc<Self>,
        cloud: &Cloud,
        settings: &Settings,
        wanted: &MachineCreateRequest,
        attempt: &str,
        end: SystemTime,
    ) -> Result<Instance, Failure> {
        if wanted.copy_of.is_some() {
            let message = "a machine of Oracle Cloud cannot be copied here";
            return Err(Failure::new(UNSUPPORTED, message).because(Refused::Impossible));
        }
        cloud.is_here(wanted.project.as_deref())?;
        let size = Sized::of(wanted.size.as_deref(), settings)?;
        let made = self.make_one(cloud, settings, wanted, size, attempt, end);
        if made.is_err() {
            // It may have been the only reason for the network. One that has machines stays.
            self.tidy(cloud);
        }
        made
    }

    fn make_one(
        &self,
        cloud: &Cloud,
        settings: &Settings,
        wanted: &MachineCreateRequest,
        size: &Sized,
        attempt: &str,
        end: SystemTime,
    ) -> Result<Instance, Failure> {
        let _lock = self.locked()?;
        // Until the machine is asked for, nothing of it can be there.
        let certain = |failure: Failure| {
            let reason = failure.refused.unwrap_or(Refused::Down);
            failure.because(reason)
        };
        if !settings.paid {
            free::fits(&free::used(cloud), size.need(settings))?;
            self.all_checked();
        }
        let image = cloud.image().map_err(certain)?;
        let domains = cloud.domains().map_err(certain)?;
        note(&self.network_file(cloud), "").map_err(|error| unsaved(&error))?;
        let Place { subnet, group } =
            network::ensure(cloud, &settings.ssh_from, self.pause).map_err(certain)?;
        let host_key = HostKey::random().map_err(|error| unsaved(&error))?;
        let key = self.access.public_key().map_err(|error| unsaved(&error))?;
        let opened_by = self.own_key().map_err(|error| unsaved(&error))?;
        let setup = STANDARD.encode(cloud_config(&host_key, &PACKAGES));
        let body = |domain: &str| {
            serde_json::json!({
                "availabilityDomain": domain,
                "compartmentId": cloud.compartment,
                "displayName": wanted.name,
                "shape": SHAPE,
                "shapeConfig": { "ocpus": size.processors, "memoryInGBs": size.memory },
                "sourceDetails": {
                    "sourceType": "image",
                    "imageId": image,
                    "bootVolumeSizeInGBs": settings.disk_gb,
                },
                "createVnicDetails": {
                    "subnetId": subnet, "nsgIds": [group], "assignPublicIp": true,
                },
                "metadata": { "ssh_authorized_keys": key, "user_data": setup },
                // Only programs that ask as they should learn what is in there.
                "instanceOptions": { "areLegacyImdsEndpointsDisabled": true },
                "freeformTags": {
                    OURS: MACHINE,
                    ATTEMPT: attempt,
                    HOST_KEY: host_key.public,
                    OPENED_BY: opened_by,
                },
            })
        };
        let mut full = Failure::unexpected();
        for domain in &domains {
            if SystemTime::now() >= end {
                let message = "it was too late to make a machine";
                return Err(Failure::failed(message).because(Refused::None));
            }
            // The service makes one machine for each of these, however often it is asked.
            let part = domain.rsplit(':').next().unwrap_or(domain);
            let part: String = part.chars().take(24).collect();
            match cloud.launch(body(domain), &format!("{attempt}-{part}"), end) {
                Ok(instance) => {
                    // Without these, they are learnt from the service.
                    let _ = self.remember(cloud, std::slice::from_ref(&instance));
                    let _ = self.access.trust(&instance.id, &host_key.public);
                    return self.stays_free(cloud, settings, instance);
                }
                Err(failure) if failure.refused == Some(Refused::Full) => full = failure,
                Err(failure) => return Err(failure),
            }
        }
        Err(full)
    }

    /// Something else may have been made since it was counted. Then the new one goes again, but only
    /// when every count is whole and says so: one answer may be missing, or tell of a disk before it
    /// tells whose that is.
    fn stays_free(
        &self,
        cloud: &Cloud,
        settings: &Settings,
        instance: Instance,
    ) -> Result<Instance, Failure> {
        if settings.paid {
            return Ok(instance);
        }
        let mut is_over = true;
        for count in 0..COUNTS {
            if count > 0 {
                std::thread::sleep(self.pause);
            }
            let used = free::used(cloud);
            match free::count(&used, NOTHING_MORE) {
                Count::Fits => {
                    self.all_checked();
                    return Ok(instance);
                }
                Count::Over(_) => is_over &= used.is_whole(),
                Count::Unknown(_) => is_over = false,
            }
        }
        if !is_over {
            // `machine` tells it from now on.
            let noted = note(&self.unchecked().join(&instance.id), "");
            return noted.map(|()| instance).map_err(|error| {
                let message = format!(
                    "a machine was made, and it could not be checked whether it is free: {}",
                    unsaved(&error).message
                );
                Failure::new(FAILED, message)
            });
        }
        let reason =
            "something else was started or made meanwhile, so the machine would not be free";
        cloud.terminate(&instance.id).map_err(|failure| {
            let message = format!("{reason}, and it could not be deleted: {}", failure.message);
            Failure::new(FAILED, message)
        })?;
        self.forget(&instance.id);
        let message = format!("{reason}; it was deleted again");
        Err(Failure::failed(message).because(Refused::Limit))
    }
}

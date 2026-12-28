//! The machines of one account, through its `oci` command.
use crate::{
    cloud::{Cloud, Instance, MACHINE, OURS, SHAPE, home_region, parsed},
    free::{self, Need},
    network,
    oci::{FAILED, Failure, INSTALL, NOT_FOUND, Oci, SIGNED_OUT, Service, UNSUPPORTED, encoded},
    settings::{Login, NOT_SIGNED_IN, Settings, config_file, is_ocid},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use bcode_machine_models::{
    AccountCheck, Machine, MachineCommand, MachineCreateRequest, MachineProviderInfo, MachineState,
    Refused,
};
use bcode_machine_ssh::{Access, Answer, HostKey, cloud_config};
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
        }
    }
}

fn unsaved(error: &io::Error) -> Failure {
    let message = format!("could not save what is needed for the machine: {error}");
    Failure::failed(message).because(Refused::Impossible)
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

    /// The sign-in, as far as it can be seen without asking the service.
    fn login(&self) -> Result<(Settings, Login), Failure> {
        let settings = self.settings()?;
        if !is_installed(&self.program) {
            return Err(Failure::new(crate::oci::MISSING, INSTALL).because(Refused::Impossible));
        }
        let login = Login::read(&self.config_file, settings.profile.as_deref())?;
        Ok((settings, login))
    }

    /// The account in its home region.
    pub fn open(&self) -> Result<(Settings, Cloud), Failure> {
        let (settings, login) = self.login()?;
        let service = self.service.clone().unwrap_or_else(|| {
            let (program, file) = (self.program.clone(), self.config_file.clone());
            Arc::new(Oci::new(program, file, &settings, &login))
        });
        let known = |homes: &Mutex<BTreeMap<String, String>>| {
            let homes = homes.lock().unwrap_or_else(PoisonError::into_inner);
            homes.get(&login.tenancy).cloned()
        };
        let region = if let Some(region) = known(&self.homes) {
            region
        } else {
            let region = home_region(&*service, &login.tenancy, &login.region);
            let region = region.inspect_err(|failure| {
                if failure.code == NOT_SIGNED_IN {
                    self.signed_out.store(true, Ordering::Relaxed);
                }
            })?;
            let mut homes = self.homes.lock().unwrap_or_else(PoisonError::into_inner);
            homes.insert(login.tenancy.clone(), region.clone());
            region
        };
        let compartment = settings.compartment.clone();
        let cloud = Cloud {
            service,
            compartment: compartment.unwrap_or_else(|| login.tenancy.clone()),
            tenancy: login.tenancy,
            region,
            signed_out: self.signed_out.clone(),
        };
        Ok((settings, cloud))
    }

    pub fn describe(&self) -> MachineProviderInfo {
        let problem = self.login().err().map(|failure| failure.message);
        let was_refused = self.signed_out.load(Ordering::Relaxed);
        MachineProviderInfo {
            provider_id: "oracle".to_owned(),
            display_name: "Oracle Cloud".to_owned(),
            // Whoever has neither the command nor a sign-in never wanted this.
            not_set_up: !self.config_file.is_file(),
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

    /// The command that signs in, which has the user's terminal.
    pub fn sign_in(&self, token: bool) -> Result<MachineCommand, Failure> {
        if token {
            let says = "Oracle Cloud has no token to give here; use `bcode machine login oracle` in a \
                 terminal";
            let args = ["-c", r#"printf '%s\n' "$0" >&2; exit 1"#, says];
            return Ok(MachineCommand {
                program: "sh".to_owned(),
                args: args.map(str::to_owned).to_vec(),
            });
        }
        let settings = self.settings()?;
        if !is_installed(&self.program) {
            return Err(Failure::new(crate::oci::MISSING, INSTALL));
        }
        // One with a token is made anew as such.
        let login = Login::read(&self.config_file, settings.profile.as_deref());
        let mut args = match login {
            Ok(login) if login.is_session => {
                vec!["session", "authenticate", "--region", &login.region]
                    .into_iter()
                    .map(str::to_owned)
                    .collect()
            }
            _ => vec!["setup".to_owned(), "bootstrap".to_owned()],
        };
        let profile = settings
            .profile
            .or_else(|| std::env::var("OCI_CLI_PROFILE").ok())
            .filter(|profile| !profile.is_empty());
        let profile = profile.unwrap_or_else(|| "DEFAULT".to_owned());
        args.extend(["--profile-name".to_owned(), profile]);
        args.push("--config-location".to_owned());
        args.push(self.config_file.display().to_string());
        // What the service said of the last one is no longer so.
        self.signed_out.store(false, Ordering::Relaxed);
        Ok(MachineCommand {
            program: self.program.display().to_string(),
            args,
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
            let pools = free::pools(&free::used(&cloud), SIZES[1].need(&settings));
            let unknown = pools.iter().filter(|pool| !pool.complete);
            problems.extend(unknown.map(|pool| {
                let title = &pool.title;
                format!("it is not known how much is used of the {title}, so no machine is made")
            }));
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
        let path = self.ready_file(id);
        let directory = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        bcode_confined_fs::create_private_dir_all(directory)?;
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        io::Write::write_all(&mut file, address.as_bytes())?;
        bcode_confined_fs::persist(file, &path).map(drop)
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

    /// It is there as long as the network may be, in the account that it names.
    fn network_file(&self) -> PathBuf {
        self.state.join("network")
    }

    // ---- Machines.

    /// One that Bcode made here, and that is not deleted.
    fn instance(cloud: &Cloud, id: &str) -> Result<Instance, Failure> {
        let gone =
            || Failure::new(NOT_FOUND, "there is no such machine").because(Refused::Impossible);
        if !is_ocid(id, "instance") {
            return Err(gone());
        }
        let address = cloud.compute(&format!("instances/{}", encoded(id)));
        let instance = cloud
            .get(&address)
            .map_err(|failure| if failure.is_gone() { gone() } else { failure })?;
        let compartment = instance["compartmentId"] == *cloud.compartment;
        let instance: Instance = parsed(instance)?;
        if !compartment || !instance.is_ours() || instance.is_gone() {
            return Err(gone());
        }
        Ok(instance)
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
        Machine {
            id: instance.id.clone(),
            name: name
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| "without a name".to_owned()),
            state,
            detail,
            stops_at: None,
            size: size.map(|size| size.name.to_owned()),
        }
    }

    pub fn list(self: &Arc<Self>) -> Result<Vec<Machine>, Failure> {
        let (_, cloud) = self.open()?;
        let instances = cloud.machines()?;
        if instances.is_empty() {
            self.tidy(&cloud);
        }
        Ok(instances
            .iter()
            .map(|one| self.machine(&cloud, one))
            .collect())
    }

    pub fn get(&self, id: &str) -> Result<Machine, Failure> {
        let (_, cloud) = self.open()?;
        Ok(self.machine(&cloud, &Self::instance(&cloud, id)?))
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
        let instance = Self::instance(&cloud, id)?;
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
        let (settings, cloud) = self.open()?;
        let _lock = self.locked()?;
        let instance = Self::instance(&cloud, id)?;
        match &*instance.lifecycle_state {
            "STOPPED" => {}
            "STOPPING" => {
                return Err(Failure::failed(
                    "it is still stopping; start it in a minute",
                ));
            }
            _ => return Ok(self.machine(&cloud, &instance)),
        }
        if !settings.paid {
            let need = free::need_of(&instance).ok_or_else(|| {
                let message = "it is no longer of a kind that is free, which needs `paid = true`";
                Failure::failed(message).because(Refused::Limit)
            })?;
            free::fits(&free::used(&cloud), need)?;
        }
        self.act(&cloud, id, "START")
    }

    pub fn stop(&self, id: &str) -> Result<Machine, Failure> {
        let (_, cloud) = self.open()?;
        let instance = Self::instance(&cloud, id)?;
        if matches!(&*instance.lifecycle_state, "STOPPED" | "STOPPING") {
            return Ok(self.machine(&cloud, &instance));
        }
        self.act(&cloud, id, "SOFTSTOP")
    }

    /// Turn it off and on at once, which its system does not notice before.
    pub fn recover(&self, id: &str) -> Result<Machine, Failure> {
        let (_, cloud) = self.open()?;
        if Self::instance(&cloud, id)?.lifecycle_state != "RUNNING" {
            return self.start(id);
        }
        self.act(&cloud, id, "RESET")
    }

    pub fn rename(&self, id: &str, name: &str) -> Result<Machine, Failure> {
        let (_, cloud) = self.open()?;
        Self::instance(&cloud, id)?;
        let address = cloud.compute(&format!("instances/{}", encoded(id)));
        let instance = cloud.put(&address, serde_json::json!({ "displayName": name }))?;
        Ok(self.machine(&cloud, &parsed(instance)?))
    }

    pub fn delete(self: &Arc<Self>, id: &str) -> Result<(), Failure> {
        let (_, cloud) = self.open()?;
        match Self::instance(&cloud, id) {
            Ok(_) => terminate(&cloud, id)?,
            Err(failure) if failure.is_gone() => {}
            Err(failure) => return Err(failure),
        }
        if is_ocid(id, "instance") {
            self.unready(id);
            // It is of no use, and does no harm.
            let _ = self.access.forget(id);
        }
        self.tidy(&cloud);
        Ok(())
    }

    // ---- The network goes with the last machine.

    /// Remove the network beside everything else, as that takes until the last machine is gone. When
    /// this process ends before, the next one that lists the machines goes on.
    pub fn tidy(self: &Arc<Self>, cloud: &Cloud) {
        let place = std::fs::read_to_string(self.network_file());
        // Another account's stays until that is signed in again.
        if !place.is_ok_and(|place| place == cloud.project())
            || self.is_tidying.swap(true, Ordering::AcqRel)
        {
            return;
        }
        let (oracle, cloud) = (self.clone(), cloud.clone());
        std::thread::spawn(move || {
            let end = Instant::now() + TIDYING;
            // Something may still hold it, or the service does not answer. Then it is tried again.
            while !oracle.tidied(&cloud).unwrap_or(false) && Instant::now() < end {
                std::thread::sleep(oracle.pause);
            }
            oracle.is_tidying.store(false, Ordering::Release);
        });
    }

    /// Do what can be done now, and tell whether there is nothing more to do.
    fn tidied(&self, cloud: &Cloud) -> Result<bool, Failure> {
        let _lock = self.locked()?;
        if !cloud.machines()?.is_empty() {
            return Ok(true);
        }
        let is_gone = network::remove(cloud)?;
        if is_gone {
            std::fs::remove_file(self.network_file()).map_err(|error| unsaved(&error))?;
        }
        Ok(is_gone)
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
        }
        let image = cloud.image().map_err(certain)?;
        let domains = cloud.domains().map_err(certain)?;
        let noted = bcode_confined_fs::create_private_dir_all(&self.state)
            .and_then(|()| std::fs::write(self.network_file(), cloud.project()));
        noted.map_err(|error| unsaved(&error))?;
        let subnet = network::ensure(cloud, &settings.ssh_from, self.pause).map_err(certain)?;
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
                "createVnicDetails": { "subnetId": subnet, "assignPublicIp": true },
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
                    // Without it, it is learnt from the tag.
                    let _ = self.access.trust(&instance.id, &host_key.public);
                    return self.stays_free(cloud, settings, instance);
                }
                Err(failure) if failure.refused == Some(Refused::Full) => full = failure,
                Err(failure) => return Err(failure),
            }
        }
        Err(full)
    }

    /// Something else may have been made since it was counted. Then the new one goes again.
    fn stays_free(
        &self,
        cloud: &Cloud,
        settings: &Settings,
        instance: Instance,
    ) -> Result<Instance, Failure> {
        if settings.paid || !free::is_over(&free::running(cloud)) {
            return Ok(instance);
        }
        terminate(cloud, &instance.id).map_err(|failure| {
            let message = format!(
                "more runs now than is free, and the new machine could not be deleted: {}",
                failure.message
            );
            Failure::new(FAILED, message)
        })?;
        let _ = self.access.forget(&instance.id);
        let message = "something else was started meanwhile, so the machine would not be free";
        Err(Failure::failed(message).because(Refused::Limit))
    }
}

/// Delete a machine with its disk.
fn terminate(cloud: &Cloud, id: &str) -> Result<(), Failure> {
    let path = format!("instances/{}?preserveBootVolume=false", encoded(id));
    cloud.delete(&cloud.compute(&path))
}

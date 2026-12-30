use super::*;
use crate::providers::Host;
use bcode_machine_models::{
    Ability, AccountCheck, ActionRequest, ActionResult, AttemptResult, CredentialsConcern,
    Identity, KeptMachine, KeptMachines, KindOfMachines, LimitCheck, LimitResult, LimitState,
    LookAnswer, MachineAbility, MachineAllowance, MachineAmount, MachineCommand,
    MachineCreateRequest, MachineDeleted, MachineList, MachineLog, MachineProviderInfo,
    MachineState, MachineUsage, Notices, Offers, OtherSizes, Refused, RenameRequest, Room,
    SignInState, SignedOut, SizeList, SizedResult, SleepingMachines, Snapshot,
    SnapshotCreateRequest, SnapshotList, SnapshotSaveRequest, SnapshotState, StartResult, account,
    actions, allowances, attempts, care, contract, contract::client as api, identity, kind, looks,
    notices, offers, projects, reclaim, resize, room, sign_in, sizes, sleep, snapshots,
    spending_limit, starting,
};
use bcode_plugin_sdk::{ServiceRequest, ServiceResponse};
use bmux_plugin_sdk::{decode_service_message, encode_service_message, service_contract};
use futures_util::future::BoxFuture;
use std::{collections::BTreeMap, path::PathBuf, sync::Mutex, time::Duration};

/// Whether it makes a machine at most once with each attempt.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Attempts {
    /// It does not know that interface.
    #[default]
    Unknown,
    Kept,
    /// Its answer is lost after it made the machine.
    Lost,
}

/// Who can get at the machines of a provider.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Access {
    /// Only the user, and they are kept.
    #[default]
    Private,
    /// Others too, and they keep nothing, as runners.
    Shared,
    /// They are computers that the user already had.
    Own,
    /// They are too, and others may get at them.
    OwnShared,
}

/// The identifier of a machine that was renamed.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RenamedId {
    #[default]
    Other,
    Same,
}

/// One provider plugin that is not there.
#[derive(Clone, Default)]
pub struct Fake {
    pub machines: Vec<Machine>,
    /// Why it fails, whatever it is asked.
    pub fails: Option<&'static str>,
    /// The machine about which alone it cannot tell.
    pub fails_for: Option<&'static str>,
    /// It says that it was never set up, or no longer is. With `fails_for`, it works all the same.
    pub not_set_up: bool,
    /// Why nothing works there, which it can still tell.
    pub broken: Option<&'static str>,
    /// Nobody is signed in until this file is there, and whether its sign-in then makes it.
    pub signed_out: Option<(PathBuf, bool)>,
    /// Why its list is not whole.
    pub problems: Vec<String>,
    pub renamed_id: RenamedId,
    /// How its machines are reached.
    pub reach: Vec<String>,
    /// What it says that speaks against credentials when it is asked, or how that fails.
    pub against: Option<Result<Option<CredentialsConcern>, &'static str>>,
    pub disposable: bool,
    /// What the user has to know before one of its machines is started.
    pub asks_first: Option<&'static str>,
    /// When its service takes back machines.
    pub reclaims: Option<&'static str>,
    /// How many hours are left, and how many are used in one.
    pub allowance: Option<(f64, f64)>,
    /// Those that sleep, of the machines that are stopped.
    pub asleep: Vec<&'static str>,
    /// The sizes that its machines can be started with, the first of which they have at first.
    pub resizes: Vec<&'static str>,
    /// Why it starts none with another size than the first, and in which state that leaves it.
    pub resize_fails: Option<(&'static str, MachineState)>,
    /// Why it starts none as it was.
    pub start_fails: Option<&'static str>,
    /// How long it takes to answer anything.
    pub delay: Duration,
    /// How long it takes to list its machines.
    pub slow: Duration,
    /// So many first questions about itself fail.
    pub fails_at_first: usize,
    /// What it declares, when it serves more than the first interface.
    pub offers: Option<Offers>,
    /// What happens on this computer while it renames a machine, or tells its sizes.
    pub meanwhile: Option<fn()>,
    /// It fails to declare anything.
    pub undeclared: bool,
    pub sizes: Option<SizeList>,
    /// So many first questions about its sizes fail.
    pub sizes_fail: usize,
    /// So many first machines are not made.
    pub create_fails: usize,
    /// Why it deletes nothing.
    pub keeps_all: Option<&'static str>,
    pub room: Option<Room>,
    pub attempts: Attempts,
    /// Why it makes none.
    pub refuses: Option<Refused>,
    /// What the test calls it.
    pub id: &'static str,
    /// Its machines never leave this state.
    pub stays: Option<MachineState>,
    /// Stopping fails, though the machine may have stopped.
    pub stops: Option<bool>,
    /// Whose its machines are. Told where `against` is.
    pub access: Access,
    /// What it says before it makes a machine.
    pub notice: Option<&'static str>,
    /// The machine that it wants to be left alone.
    pub leaves: Option<&'static str>,
    /// What it says of a limit at its service, where that has one.
    pub limit: Option<LimitState>,
    /// What it finds at its service, one after the other. After that, it fails.
    pub limit_checks: Vec<LimitCheck>,
    /// What it knows its machines by, beside their identifiers.
    pub address: Option<&'static str>,
    /// Its list says this of each of its machines, as it was before.
    pub lists: Option<MachineState>,
}

impl Fake {
    fn info(&self, id: &str) -> MachineProviderInfo {
        MachineProviderInfo {
            provider_id: id.to_owned(),
            display_name: id.to_uppercase(),
            problem: match &self.signed_out {
                Some(_) => (self.is_signed_out()).then(|| "nobody is there".to_owned()),
                None if self.not_set_up && self.fails_for.is_none() => {
                    Some("install it".to_owned())
                }
                None => self.broken.map(str::to_owned),
            },
            not_set_up: self.not_set_up && (self.signed_out.is_none() || self.is_signed_out()),
            existing: matches!(self.access, Access::Own | Access::OwnShared),
            no_copies: false,
            disposable: self.disposable,
        }
    }

    fn answer_kind(&self) -> ServiceResponse {
        match self.against.clone().expect("kind") {
            Ok(against_credentials) => said(&KindOfMachines {
                private: !matches!(self.access, Access::Shared | Access::OwnShared),
                kept: self.access != Access::Shared,
                against_credentials,
            }),
            Err(error) => ServiceResponse::error("failed", error.to_owned()),
        }
    }

    fn is_signed_out(&self) -> bool {
        (self.signed_out.as_ref()).is_some_and(|(file, _)| !file.exists())
    }

    /// It serves every interface and declares that it can do these.
    pub fn offering(mut self, abilities: &[Ability]) -> Self {
        let told = MachineAbility {
            missing: None,
            limit: None,
            longest_seconds: None,
            loses: None,
        };
        let each = abilities.iter();
        self.offers = Some(Offers {
            abilities: (each.map(|ability| (ability.id().to_owned(), told.clone()))).collect(),
            sizes: Vec::new(),
            places: Vec::new(),
            actions: Vec::new(),
        });
        self
    }

    /// What it says about one of its abilities.
    pub fn told(&mut self, ability: Ability) -> &mut MachineAbility {
        let offers = self.offers.as_mut().expect("offers");
        offers.abilities.get_mut(ability.id()).expect("ability")
    }
}

/// The interfaces beside the first, with their identities.
const OPTIONAL: [(&str, &[u8]); 20] = [
    (kind::INTERFACE_ID_STR, kind::SERVICE_CONTRACT),
    (starting::INTERFACE_ID_STR, starting::SERVICE_CONTRACT),
    (reclaim::INTERFACE_ID_STR, reclaim::SERVICE_CONTRACT),
    (allowances::INTERFACE_ID_STR, allowances::SERVICE_CONTRACT),
    (sleep::INTERFACE_ID_STR, sleep::SERVICE_CONTRACT),
    (sign_in::INTERFACE_ID_STR, sign_in::SERVICE_CONTRACT),
    (offers::INTERFACE_ID_STR, offers::SERVICE_CONTRACT),
    (account::INTERFACE_ID_STR, account::SERVICE_CONTRACT),
    (care::INTERFACE_ID_STR, care::SERVICE_CONTRACT),
    (snapshots::INTERFACE_ID_STR, snapshots::SERVICE_CONTRACT),
    (actions::INTERFACE_ID_STR, actions::SERVICE_CONTRACT),
    (sizes::INTERFACE_ID_STR, sizes::SERVICE_CONTRACT),
    (room::INTERFACE_ID_STR, room::SERVICE_CONTRACT),
    (attempts::INTERFACE_ID_STR, attempts::SERVICE_CONTRACT),
    (notices::INTERFACE_ID_STR, notices::SERVICE_CONTRACT),
    (looks::INTERFACE_ID_STR, looks::SERVICE_CONTRACT),
    (projects::INTERFACE_ID_STR, projects::SERVICE_CONTRACT),
    (identity::INTERFACE_ID_STR, identity::SERVICE_CONTRACT),
    (resize::INTERFACE_ID_STR, resize::SERVICE_CONTRACT),
    (
        spending_limit::INTERFACE_ID_STR,
        spending_limit::SERVICE_CONTRACT,
    ),
];

/// Stands in for the daemon and its plugins, and notes what they are asked.
#[derive(Default)]
pub struct Fakes {
    pub plugins: BTreeMap<&'static str, Fake>,
    /// Whether somebody is there who can sign in.
    pub somebody: bool,
    asked: Mutex<Vec<String>>,
    /// What was changed, in the order in which it was asked for.
    changes: Mutex<Vec<String>>,
    /// The states of machines that are not as they were at first.
    states: Mutex<BTreeMap<String, Option<MachineState>>>,
    /// The sizes of machines that got another one.
    sized: Mutex<BTreeMap<String, String>>,
    /// The names of those that were renamed, by their identifiers before.
    renamed: Mutex<BTreeMap<String, String>>,
    /// How often each was asked about itself.
    described: Mutex<BTreeMap<String, usize>>,
    /// The machines that were made with an attempt, by that, with who made them.
    made: Mutex<BTreeMap<String, (String, Machine)>>,
}

/// What a request holds, once its interface was checked.
fn body(request: &ServiceRequest) -> &[u8] {
    let first = [(contract::INTERFACE_ID_STR, contract::SERVICE_CONTRACT)];
    let mut interfaces = first.iter().chain(&OPTIONAL);
    let (interface, identity) = interfaces
        .find(|(interface, _)| request.interface_id == *interface)
        .expect("interface");
    service_contract::decode_for(interface, identity, &request.payload).expect("request")
}

impl Fakes {
    pub fn new(plugins: impl IntoIterator<Item = (&'static str, Fake)>) -> Self {
        Self {
            plugins: (plugins
                .into_iter()
                .map(|(id, fake)| (id, Fake { id, ..fake })))
            .collect(),
            somebody: false,
            asked: Mutex::default(),
            changes: Mutex::default(),
            states: Mutex::default(),
            sized: Mutex::default(),
            renamed: Mutex::default(),
            described: Mutex::default(),
            made: Mutex::default(),
        }
    }

    /// An attempt at this provider made this machine.
    pub fn appear(&self, provider: &str, attempt: &str, machine: Machine) {
        let mut made = self.made.lock().expect("made");
        made.insert(attempt.to_owned(), (provider.to_owned(), machine));
    }

    fn answer_attempt(&self, fake: &Fake, operation: &str, body: &[u8]) -> ServiceResponse {
        if operation == "find-attempt" {
            let wanted: attempts::client::FindAttemptRequest =
                decode_service_message(body).expect("attempt");
            let made = self.made.lock().expect("made");
            return said(&made.get(&wanted.request.attempt).map_or_else(
                || AttemptResult::not_found(wanted.request.create_before, crate::cli::now()),
                |(_, machine)| AttemptResult::made(machine.clone()),
            ));
        }
        let wanted: attempts::client::CreateOnceRequest =
            decode_service_message(body).expect("attempt");
        if let Some(reason) = fake.refuses {
            return said(&AttemptResult::refused(reason, "it says no"));
        }
        let new = wanted.request.machine;
        // No machine gets the identifier of one that was there before.
        let states = self.states.lock().expect("states");
        let was_there = matches!(states.get(&new.name), Some(None));
        drop(states);
        let id = match new.name.strip_suffix('2').filter(|_| was_there) {
            Some(name) => format!("{name}3"),
            None => new.name.clone(),
        };
        let mut machine = machine(&id, &new.name);
        machine.state = fake.stays.unwrap_or(machine.state);
        self.appear(fake.id, &wanted.request.attempt, machine.clone());
        let mut changes = self.changes.lock().expect("changes");
        changes.push(format!("create {} {:?}", new.name, new.size));
        drop(changes);
        if fake.attempts == Attempts::Lost {
            return ServiceResponse::error("failed", "the connection ended".to_owned());
        }
        said(&AttemptResult::made(machine))
    }

    /// What was changed since the last question, by machine.
    pub fn changes(&self) -> Vec<String> {
        std::mem::take(&mut *self.changes.lock().expect("changes"))
    }

    pub fn set(&self, id: &str, state: MachineState) {
        let mut states = self.states.lock().expect("states");
        states.insert(id.to_owned(), Some(state));
    }

    /// A machine is gone, as when its service ended it.
    pub fn set_gone(&self, id: &str) {
        let mut states = self.states.lock().expect("states");
        states.insert(id.to_owned(), None);
    }

    /// Its machines as they are now.
    fn machines(&self, fake: &Fake) -> Vec<Machine> {
        let states = self.states.lock().expect("states");
        let renamed = self.renamed.lock().expect("renamed");
        let mut machines = fake.machines.clone();
        let made = self.made.lock().expect("made");
        let own = made.values().filter(|(by, _)| by == fake.id);
        machines.extend(own.map(|(_, machine)| machine.clone()));
        drop(made);
        for machine in &mut machines {
            if let Some(name) = renamed.get(&machine.id) {
                *machine = Machine {
                    id: if fake.renamed_id == RenamedId::Same {
                        machine.id.clone()
                    } else {
                        format!("{}-as-{name}", machine.id)
                    },
                    name: name.clone(),
                    ..machine.clone()
                };
            }
        }
        machines.retain_mut(|machine| match states.get(&machine.id) {
            Some(None) => false,
            Some(Some(state)) => {
                machine.state = *state;
                true
            }
            None => true,
        });
        machines
    }

    /// The same as its list shows them.
    fn listed(&self, fake: &Fake) -> Vec<Machine> {
        let mut machines = self.machines(fake);
        for machine in &mut machines {
            machine.state = fake.lists.unwrap_or(machine.state);
        }
        machines
    }

    fn change(&self, fake: &Fake, id: &str, what: &str, state: Option<MachineState>) -> Machine {
        (self.changes.lock().expect("changes")).push(what.to_owned());
        let machine = self.machines(fake).into_iter().find(|one| one.id == id);
        let mut machine = machine.expect("machine");
        self.states
            .lock()
            .expect("states")
            .insert(id.to_owned(), state);
        machine.state = state.unwrap_or(machine.state);
        machine
    }

    pub fn providers(&self) -> Providers<'_> {
        let plugins = self.plugins.iter().map(|(id, fake)| {
            let serves = OPTIONAL.iter().filter(|(interface, _)| match *interface {
                kind::INTERFACE_ID_STR => fake.against.is_some(),
                allowances::INTERFACE_ID_STR => fake.allowance.is_some(),
                sleep::INTERFACE_ID_STR => !fake.asleep.is_empty(),
                sign_in::INTERFACE_ID_STR => fake.signed_out.is_some(),
                offers::INTERFACE_ID_STR if fake.undeclared => true,
                starting::INTERFACE_ID_STR => fake.asks_first.is_some(),
                reclaim::INTERFACE_ID_STR => fake.reclaims.is_some(),
                sizes::INTERFACE_ID_STR => fake.sizes.is_some(),
                room::INTERFACE_ID_STR => fake.room.is_some(),
                attempts::INTERFACE_ID_STR => fake.attempts != Attempts::Unknown,
                notices::INTERFACE_ID_STR => fake.notice.is_some(),
                looks::INTERFACE_ID_STR => fake.leaves.is_some(),
                spending_limit::INTERFACE_ID_STR => fake.limit.is_some(),
                projects::INTERFACE_ID_STR => false,
                identity::INTERFACE_ID_STR => fake.address.is_some(),
                resize::INTERFACE_ID_STR => !fake.resizes.is_empty(),
                _ => fake.offers.is_some(),
            });
            let serves = serves.map(|(interface, _)| *interface);
            let serves = std::iter::once(contract::INTERFACE_ID_STR).chain(serves);
            (format!("plugin.{id}"), serves.map(str::to_owned).collect())
        });
        let mut providers = Providers::new(self, plugins);
        providers.lets_sign_in = self.somebody;
        providers
    }

    pub fn asked(&self) -> Vec<String> {
        std::mem::take(&mut *self.asked.lock().expect("asked"))
    }

    /// Whether this is one of the first questions of a kind, which fail.
    fn fails_now(&self, id: &str, at_first: usize) -> bool {
        let mut described = self.described.lock().expect("described");
        let times = described.entry(id.to_owned()).or_default();
        *times += 1;
        let times = *times;
        drop(described);
        times <= at_first
    }

    fn answer(&self, plugin: &str, request: &ServiceRequest) -> ServiceResponse {
        use crate::setup::breaks::{Fault, asks};
        let failed = || ServiceResponse::error("failed", "the service is down".to_owned());
        let is_there = |id: &str| {
            let mut all = self.plugins.values().flat_map(|fake| self.machines(fake));
            all.any(|machine| machine.id == id)
        };
        match asks(&request.operation, is_there) {
            Some(Fault::Refused) => return failed(),
            Some(Fault::Silent) => {
                self.answers(plugin, request);
                return failed();
            }
            Some(Fault::Gone(id)) => {
                self.set_gone(id);
                crate::setup::breaks::is_gone(id);
            }
            _ => {}
        }
        self.answers(plugin, request)
    }

    /// Whether this is to change a machine that is gone.
    fn is_too_late(&self, fake: &Fake, operation: &str, body: &[u8]) -> bool {
        let id = match operation {
            "stop" => decode_service_message::<api::StopRequest>(body).map(|it| it.request.id),
            "start" => decode_service_message::<api::StartRequest>(body).map(|it| it.request.id),
            "delete" => decode_service_message::<api::DeleteRequest>(body).map(|it| it.request.id),
            "extend" => decode_service_message::<api::ExtendRequest>(body).map(|it| it.request.id),
            _ => return false,
        };
        let id = id.expect("machine");
        !self.machines(fake).iter().any(|one| one.id == id)
    }

    fn fails(&self, fake: &Fake, request: &ServiceRequest, body: &[u8]) -> Option<ServiceResponse> {
        let failed = |why: &str| Some(ServiceResponse::error("failed", why.to_owned()));
        if let Some(reason) = fake.fails {
            return failed(reason);
        }
        if request.operation == "describe" && self.fails_now(fake.id, fake.fails_at_first) {
            return failed("not yet");
        }
        let is_own = request.interface_id == contract::INTERFACE_ID_STR;
        (is_own && self.is_too_late(fake, &request.operation, body))
            .then(|| ServiceResponse::error("machine_not_found", "gone".to_owned()))
    }

    fn answers(&self, plugin: &str, request: &ServiceRequest) -> ServiceResponse {
        let id = plugin.strip_prefix("plugin.").expect("plugin");
        let fake = &self.plugins[id];
        let body = body(request);
        if let Some(failed) = self.fails(fake, request, body) {
            return failed;
        }
        if request.interface_id == spending_limit::INTERFACE_ID_STR {
            return self.answer_limit(fake, &request.operation, body);
        }
        if request.interface_id != contract::INTERFACE_ID_STR {
            return self.answer_more(fake, &request.operation, body);
        }
        let payload = match &*request.operation {
            "describe" => encode_service_message(&fake.info(id)),
            _ if fake.is_signed_out() => {
                return ServiceResponse::error("failed", "nobody is there".to_owned());
            }
            "list-machines" => encode_service_message(&MachineList {
                machines: self.listed(fake),
                problems: fake.problems.clone(),
            }),
            "get" => {
                let wanted: api::GetRequest = decode_service_message(body).expect("get");
                if fake.fails_for == Some(&*wanted.request.id) {
                    return ServiceResponse::error("failed", "no answer".to_owned());
                }
                let mut machines = self.machines(fake).into_iter();
                match machines.find(|machine| machine.id == wanted.request.id) {
                    Some(machine) => encode_service_message(&machine),
                    None => return ServiceResponse::error("machine_not_found", "gone".to_owned()),
                }
            }
            "reach" => {
                let wanted: api::ReachRequest = decode_service_message(body).expect("reach");
                let id = &wanted.request.id;
                let args = fake.reach.iter().map(|word| word.replace("MACHINE-ID", id));
                encode_service_message(&MachineCommand {
                    program: "sh".to_owned(),
                    args: args.collect(),
                })
            }
            "create" if self.fails_now(&format!("machines of {id}"), fake.create_fails) => {
                return ServiceResponse::error("failed", "the connection ended".to_owned());
            }
            "create" => {
                let wanted: api::CreateRequest = decode_service_message(body).expect("create");
                let name = &wanted.request.name;
                let mut changes = self.changes.lock().expect("changes");
                changes.push(format!("create {name}"));
                drop(changes);
                encode_service_message(&machine(name, name))
            }
            "extend" => {
                let wanted: api::ExtendRequest = decode_service_message(body).expect("extend");
                let (id, seconds) = (&wanted.request.id, wanted.request.lifetime_seconds);
                let running = Some(MachineState::Running);
                let did = format!("extend {id} {seconds}");
                encode_service_message(&self.change(fake, id, &did, running))
            }
            "start" if let Some(why) = fake.start_fails => {
                return ServiceResponse::error("failed", why.to_owned());
            }
            "start" => {
                let wanted: api::StartRequest = decode_service_message(body).expect("start");
                let (id, seconds) = (&wanted.request.id, wanted.request.lifetime_seconds);
                let running = Some(MachineState::Running);
                let did = format!("start {id} {seconds}");
                encode_service_message(&self.change(fake, id, &did, running))
            }
            "stop" => {
                let wanted: api::StopRequest = decode_service_message(body).expect("stop");
                let id = &wanted.request.id;
                let stopped = Some(MachineState::Stopped);
                if fake.stops == Some(false) {
                    return ServiceResponse::error("failed", "no answer".to_owned());
                }
                let machine = self.change(fake, id, &format!("stop {id}"), stopped);
                if fake.stops.is_some() {
                    return ServiceResponse::error("failed", "no answer".to_owned());
                }
                encode_service_message(&machine)
            }
            "delete" => {
                if let Some(reason) = fake.keeps_all {
                    return ServiceResponse::error("failed", reason.to_owned());
                }
                let wanted: api::DeleteRequest = decode_service_message(body).expect("delete");
                let id = wanted.request.id;
                self.change(fake, &id, &format!("delete {id}"), None);
                encode_service_message(&MachineDeleted { id })
            }
            other => panic!("{other} was not expected"),
        };
        ServiceResponse {
            payload: service_contract::encode_response(&payload.expect("answer")),
            error: None,
        }
    }
}

/// An answer of one of the optional interfaces.
fn said<T: serde::Serialize>(answer: &T) -> ServiceResponse {
    let payload = encode_service_message(answer).expect("answer");
    ServiceResponse {
        payload: service_contract::encode_response(&payload),
        error: None,
    }
}

impl Fakes {
    fn answer_sign_in(&self, fake: &Fake, operation: &str) -> ServiceResponse {
        if operation == "state" {
            return said(&SignInState {
                missing: fake.is_signed_out(),
            });
        }
        if fake.signed_out.is_some() {
            (self.changes.lock().expect("changes")).push("sign in".to_owned());
        }
        let does = match &fake.signed_out {
            Some((file, true)) => format!("echo hello; touch '{}'", file.display()),
            Some((_, false)) => "exit 1".to_owned(),
            None => "exit 0".to_owned(),
        };
        said(&MachineCommand {
            program: "sh".to_owned(),
            args: vec!["-c".to_owned(), does],
        })
    }

    fn answer_snapshots(&self, operation: &str, body: &[u8]) -> ServiceResponse {
        let change = |what: String| self.changes.lock().expect("changes").push(what);
        match operation {
            "list-snapshots" => said(&SnapshotList {
                snapshots: vec![snapshot("base", SnapshotState::Ready)],
            }),
            "save-snapshot" => {
                let wanted: snapshots::client::SaveSnapshotRequest =
                    decode_service_message(body).expect("save");
                let SnapshotSaveRequest { id, name } = wanted.request;
                change(format!("save {id} {name}"));
                said(&snapshot(&name, SnapshotState::Saving))
            }
            "delete-snapshot" => {
                let wanted: snapshots::client::DeleteSnapshotRequest =
                    decode_service_message(body).expect("delete");
                change(format!("delete snapshot {}", wanted.request.name));
                said(&wanted.request)
            }
            "create-from-snapshot" => {
                let wanted: snapshots::client::CreateFromSnapshotRequest =
                    decode_service_message(body).expect("create");
                let SnapshotCreateRequest { name, machine: new } = wanted.request;
                let MachineCreateRequest {
                    name: called,
                    lifetime_seconds,
                    ..
                } = new;
                change(format!("create {called} from {name} {lifetime_seconds}"));
                said(&machine(&called, &called))
            }
            other => panic!("{other} was not expected"),
        }
    }

    fn answer_limit(&self, fake: &Fake, operation: &str, body: &[u8]) -> ServiceResponse {
        if operation == "state" {
            return said(fake.limit.as_ref().expect("it is served"));
        }
        if operation == "check" {
            let mut described = self.described.lock().expect("described");
            let times = described.entry("limit".to_owned()).or_default();
            let check = fake.limit_checks.get(*times);
            *times += 1;
            drop(described);
            return check.map_or_else(
                || ServiceResponse::error("failed", "it cannot be seen".to_owned()),
                said,
            );
        }
        let wanted: spending_limit::client::AnswerRequest =
            decode_service_message(body).expect("answer");
        let mut changes = self.changes.lock().expect("changes");
        changes.push(format!("limit {}", wanted.request.answer));
        drop(changes);
        said(&LimitResult { lines: Vec::new() })
    }

    /// What it says before something is done.
    fn answer_before(fake: &Fake, operation: &str, body: &[u8]) -> ServiceResponse {
        match operation {
            "before-create" => said(&Notices {
                lines: fake.notice.iter().map(|line| (*line).to_owned()).collect(),
            }),
            "may-look" => {
                let wanted: looks::client::MayLookRequest =
                    decode_service_message(body).expect("look");
                let leave = fake.leaves == Some(&*wanted.request.id);
                said(&LookAnswer {
                    leave: leave.then(|| "it would cost something".to_owned()),
                })
            }
            "identify" => said(&Identity {
                identity: fake.address.expect("address").to_owned(),
            }),
            other => panic!("{other} was not expected"),
        }
    }

    fn answer_start(&self, fake: &Fake, body: &[u8]) -> ServiceResponse {
        let wanted: starting::client::StartRequest = decode_service_message(body).expect("start");
        let wanted = wanted.request;
        if !wanted.agreed {
            return said(&StartResult {
                started: None,
                ask: fake.asks_first.map(str::to_owned),
            });
        }
        let running = Some(MachineState::Running);
        let did = format!("start {} {}", wanted.id, wanted.lifetime_seconds);
        said(&StartResult {
            started: Some(self.change(fake, &wanted.id, &did, running)),
            ask: None,
        })
    }

    pub fn size_of(&self, fake: &Fake, id: &str) -> String {
        let sized = self.sized.lock().expect("sized");
        (sized.get(id).cloned()).unwrap_or_else(|| fake.resizes[0].to_owned())
    }

    fn answer_recover(&self, fake: &Fake, body: &[u8]) -> ServiceResponse {
        let wanted: care::client::RecoverRequest = decode_service_message(body).expect("recover");
        let id = &wanted.request.id;
        let state = Some(MachineState::Starting);
        said(&self.change(fake, id, &format!("recover {id}"), state))
    }

    fn answer_sizes_for(&self, fake: &Fake, body: &[u8]) -> ServiceResponse {
        let wanted: resize::client::SizesForRequest = decode_service_message(body).expect("sizes");
        let now = self.size_of(fake, &wanted.request.id);
        let others = fake.resizes.iter().filter(|size| **size != now);
        said(&OtherSizes {
            sizes: others.map(|size| (*size).to_owned()).collect(),
            now: Some(now),
            why: None,
        })
    }

    fn answer_sized(&self, fake: &Fake, body: &[u8]) -> ServiceResponse {
        let wanted: resize::client::StartSizedRequest =
            decode_service_message(body).expect("start");
        let wanted = wanted.request;
        let (id, size) = (&wanted.id, &wanted.size);
        assert!(fake.resizes.contains(&&**size), "{size}");
        let machines = self.machines(fake).into_iter();
        let is_off = |machine: &Machine| machine.state == MachineState::Stopped;
        assert!(machines.filter(is_off).any(|one| one.id == *id), "it runs");
        if let Some(ask) = fake.asks_first.filter(|_| !wanted.agreed) {
            return said(&SizedResult {
                started: None,
                ask: Some(ask.to_owned()),
            });
        }
        let did = format!("start {id} as {size}");
        if let Some((why, state)) = fake.resize_fails.filter(|_| *size != fake.resizes[0]) {
            self.change(fake, id, &did, Some(state));
            return ServiceResponse::error("failed", why.to_owned());
        }
        (self.sized.lock().expect("sized")).insert(id.clone(), size.clone());
        said(&SizedResult {
            started: Some(self.change(fake, id, &did, Some(MachineState::Running))),
            ask: None,
        })
    }

    fn answer_more(&self, fake: &Fake, operation: &str, body: &[u8]) -> ServiceResponse {
        let change = |what: String| self.changes.lock().expect("changes").push(what);
        match operation {
            "kind" => fake.answer_kind(),
            "sizes" if self.fails_now(&format!("sizes of {}", fake.id), fake.sizes_fail) => {
                ServiceResponse::error("failed", "sizes are not known".to_owned())
            }
            "sizes" => {
                fake.meanwhile.into_iter().for_each(|happens| happens());
                said(fake.sizes.as_ref().expect("sizes"))
            }
            "room" => said(fake.room.as_ref().expect("room")),
            "before-create" | "may-look" | "identify" => Self::answer_before(fake, operation, body),
            "create-once" | "find-attempt" => self.answer_attempt(fake, operation, body),
            "declare" if fake.undeclared => {
                ServiceResponse::error("failed", "it lost its list".to_owned())
            }
            "declare" => said(fake.offers.as_ref().expect("offers")),
            "asleep" => said(&SleepingMachines {
                ids: fake.asleep.iter().map(|id| (*id).to_owned()).collect(),
            }),
            "allowance" => {
                let (left, used) = fake.allowance.expect("allowance");
                said(&MachineAllowance {
                    left,
                    unit: "hours".to_owned(),
                    used_per_hour: Some(used),
                    renews_at: None,
                })
            }
            "check" => said(&AccountCheck {
                account: Some("somebody".to_owned()),
                problems: fake.problems.clone(),
            }),
            "sign-in" | "state" => self.answer_sign_in(fake, operation),
            "sign-out" => {
                change("sign out".to_owned());
                said(&SignedOut { note: None })
            }
            "start" => self.answer_start(fake, body),
            "sizes-for" => self.answer_sizes_for(fake, body),
            "start-sized" => self.answer_sized(fake, body),
            "rename" => {
                let wanted: care::client::RenameRequest =
                    decode_service_message(body).expect("rename");
                let RenameRequest { id, name } = wanted.request;
                change(format!("rename {id} {name}"));
                if let Some(meanwhile) = fake.meanwhile {
                    meanwhile();
                }
                (self.renamed.lock().expect("renamed")).insert(id.clone(), name.clone());
                let new = self.machines(fake).into_iter().find(|it| it.name == name);
                said(&new.unwrap_or_else(|| machine(&format!("{id}-as-{name}"), &name)))
            }
            "recover" => self.answer_recover(fake, body),
            "usage" => said(&MachineUsage {
                used: vec![MachineAmount {
                    amount: 1.5,
                    unit: "hours".to_owned(),
                }],
                per_hour: Vec::new(),
            }),
            "logs" => {
                let wanted: care::client::LogsRequest = decode_service_message(body).expect("logs");
                change(format!(
                    "logs {} {}",
                    wanted.request.id, wanted.request.lines
                ));
                said(&MachineLog { lines: Vec::new() })
            }
            "kept" => {
                let off = self.machines(fake).into_iter();
                let off = off.filter(|machine| machine.state == MachineState::Stopped);
                let until = crate::cli::now() + 5 * 86_400 + 60;
                let machines = off.map(|machine| KeptMachine {
                    id: machine.id,
                    until,
                });
                said(&KeptMachines {
                    machines: machines.collect(),
                })
            }
            snapshot if snapshot.contains("snapshot") => self.answer_snapshots(snapshot, body),
            "act" => {
                let wanted: actions::client::ActRequest =
                    decode_service_message(body).expect("act");
                let ActionRequest {
                    action,
                    id,
                    arguments,
                } = wanted.request;
                change(format!("{action} {id:?} {arguments:?}"));
                if let Some(id) = id.filter(|_| action == "wake") {
                    self.set(&id, MachineState::Running);
                }
                said(&ActionResult {
                    message: "done".to_owned(),
                })
            }
            other => panic!("{other} was not expected"),
        }
    }
}

fn snapshot(name: &str, state: SnapshotState) -> Snapshot {
    Snapshot {
        name: name.to_owned(),
        state,
        detail: None,
        of: None,
        made_at: None,
        bytes: None,
    }
}

impl Host for Fakes {
    fn invoke(&self, plugin_id: String, request: ServiceRequest) -> BoxFuture<'_, ServiceResponse> {
        let mut asked = self.asked.lock().expect("asked");
        asked.push(format!("{plugin_id} {}", request.operation));
        drop(asked);
        let Some(id) = plugin_id.strip_prefix("plugin.") else {
            // Bcode's server knows of no commands on machines.
            let none = ServiceResponse::error("unsupported_interface", "not here");
            return Box::pin(std::future::ready(none));
        };
        let slow = match &*request.operation {
            "list-machines" => self.plugins[id].slow,
            _ => Duration::ZERO,
        };
        let slow = slow + self.plugins[id].delay;
        let answer = self.answer(&plugin_id, &request);
        Box::pin(async move {
            if !slow.is_zero() {
                tokio::time::sleep(slow).await;
            }
            answer
        })
    }
}

pub fn machine(id: &str, name: &str) -> Machine {
    Machine {
        id: id.to_owned(),
        name: name.to_owned(),
        state: MachineState::Running,
        detail: None,
        stops_at: None,
        size: None,
    }
}

fn with(machines: &[(&str, &str)]) -> Fake {
    let machines = machines.iter().map(|(id, name)| machine(id, name));
    Fake {
        machines: machines.collect(),
        ..Fake::default()
    }
}

fn failing() -> Fake {
    Fake {
        fails: Some("API rate limit exceeded"),
        ..Fake::default()
    }
}

async fn looked_for(
    fakes: &Fakes,
    name: &str,
    purpose: Purpose,
    records: &[Known],
) -> Result<String, String> {
    let providers = fakes.providers();
    let looked = look_up_with(&providers, Named::new(name), purpose, records).await?;
    Ok(match looked {
        Looked::Found(provider, machine) => {
            format!("{} {}", provider.info.provider_id, machine.id)
        }
        Looked::Missing(answers) => missing(name, &answers).await,
    })
}

async fn looked(fakes: &Fakes, records: &[Known]) -> Result<String, String> {
    looked_for(fakes, "web", Purpose::Use, records).await
}

const SEVERAL: &str = "several machines are called web; name one of one/web, two/web";

#[tokio::test]
async fn only_the_provider_in_the_record_is_asked() {
    let fakes = Fakes::new([("one", with(&[("a", "web")])), ("two", failing())]);
    for purpose in [Purpose::Use, Purpose::Delete] {
        let found = looked_for(&fakes, "web", purpose, &[Known::new("one", "a", true)]).await;
        assert_eq!(found.as_deref(), Ok("one a"));
        assert_eq!(fakes.asked(), ["plugin.one describe", "plugin.one get"]);
    }
}

#[tokio::test]
async fn all_are_asked_when_the_record_is_of_no_use() {
    let mut ended = with(&[("old", "web")]);
    ended.machines[0].state = MachineState::Failed;
    ended.disposable = true;
    let fakes = Fakes::new([
        ("one", with(&[("a", "web"), ("b", "renamed")])),
        ("two", ended),
    ]);
    for (provider, id) in [("one", "gone"), ("one", "b"), ("disabled", "a")] {
        let found = looked(&fakes, &[Known::new(provider, id, true)]).await;
        // The ended machine is still in this list, so that the name is there twice.
        assert_eq!(found, Err(SEVERAL.to_owned()), "{provider} {id}");
    }
    // It keeps nothing, so it is none any more.
    let records = [Known::new("two", "old", true), Known::new("one", "a", true)];
    let found = looked(&fakes, &records).await;
    assert_eq!(found.as_deref(), Ok("one a"));
}

#[tokio::test]
async fn a_provider_that_fails_hides_no_other_machine() {
    let fakes = Fakes::new([("one", failing()), ("two", with(&[("b", "web")]))]);
    assert_eq!(looked(&fakes, &[]).await, Ok("two b".to_owned()));
    let providers = fakes.providers();
    let answers = all_machines(&providers).await;
    assert_eq!(answers.machines.len(), 1);
    let problems: Vec<_> = answers.problems().collect();
    assert_eq!(problems, ["plugin.one: API rate limit exceeded"]);
    let all = providers.all().await;
    assert!(!answers.is_whole(all[0]) && answers.is_whole(all[1]));
    let error = missing("api", &answers).await;
    assert_eq!(
        error,
        "no machine is called api\nplugin.one: API rate limit exceeded"
    );

    // The same for a part of one provider's machines.
    let mut part = with(&[("a", "api")]);
    part.problems = vec!["me/x is gone".to_owned()];
    let fakes = Fakes::new([("one", part)]);
    let providers = fakes.providers();
    let answers = all_machines(&providers).await;
    assert_eq!(answers.machines.len(), 1);
    assert_eq!(
        answers.problems().collect::<Vec<_>>(),
        ["ONE: me/x is gone"]
    );
    assert!(!answers.is_whole(providers.all().await[0]));
}

#[tokio::test]
async fn a_name_is_not_taken_for_another_machine() {
    // Its own provider fails, and another one has a machine of that name.
    let fakes = Fakes::new([("one", failing()), ("two", with(&[("b", "web")]))]);
    let both = [Known::new("one", "a", true), Known::new("two", "b", true)];
    for records in [&both[..1], &both] {
        let error = looked(&fakes, records).await.expect_err("refused");
        assert!(error.contains("rate limit"), "{error}");
        assert!(error.contains("`bcode machine forget one/web`"), "{error}");
        assert!(error.contains("PROVIDER/web"), "{error}");
    }
    let named = looked_for(&fakes, "two/web", Purpose::Use, &both[1..]).await;
    assert_eq!(named.as_deref(), Ok("two b"));

    let twice = Fakes::new([
        ("one", with(&[("a", "web")])),
        ("two", with(&[("b", "web")])),
    ]);
    assert_eq!(looked(&twice, &[]).await, Err(SEVERAL.to_owned()));
    assert_eq!(looked(&twice, &both).await, Err(SEVERAL.to_owned()));
    for purpose in [Purpose::Use, Purpose::Delete] {
        let named = looked_for(&twice, "one/web", purpose, &[]).await;
        assert_eq!(named.as_deref(), Ok("one a"));
    }

    // An earlier version noted neither the plugin nor the name.
    let mut lists_nothing = with(&[]);
    lists_nothing.problems = vec!["me/x cannot be read".to_owned()];
    let fakes = Fakes::new([("one", lists_nothing), ("two", with(&[("b", "web")]))]);
    let error = looked(&fakes, &[Known::new("one", "a", false)]).await;
    assert!(error.expect_err("refused").contains("me/x"));
    let of_the_other = looked(&fakes, &[Known::new("two", "c", false)]).await;
    assert_eq!(of_the_other.as_deref(), Ok("two b"));

    // The provider cannot even tell its identifier.
    let fakes = Fakes::new([("one", failing()), ("two", with(&[("b", "web")]))]);
    let error = looked(&fakes, &[Known::new("one", "a", false)]).await;
    assert!(error.expect_err("refused").contains("`two/web`"));
    let of_the_other = looked(&fakes, &[Known::new("two", "c", false)]).await;
    assert_eq!(of_the_other.as_deref(), Ok("two b"));
}

#[tokio::test]
async fn a_leftover_record_does_not_lock_out_another_machine() {
    let unused = Fake {
        not_set_up: true,
        ..Fake::default()
    };
    let fakes = Fakes::new([("one", unused), ("two", with(&[("b", "web")]))]);
    let both = [Known::new("one", "a", true), Known::new("two", "b", true)];
    for purpose in [Purpose::Use, Purpose::Delete] {
        for records in [&both[..1], &both] {
            let found = looked_for(&fakes, "web", purpose, records).await;
            assert_eq!(found.as_deref(), Ok("two b"));
        }
    }
    // It may still be there, so that it is not kept quiet where there is no other.
    let told = looked_for(&fakes, "api", Purpose::Use, &both[..1]).await;
    let told = told.expect("missing");
    assert!(told.starts_with("no machine is called api\napi is remembered as a machine of ONE"));
    assert!(told.contains("`bcode machine forget one/api`"));
}

#[tokio::test]
async fn a_provider_that_cannot_tell_now_leaves_its_machine_to_no_other() {
    let mut cannot_tell = with(&[]);
    cannot_tell.not_set_up = true;
    cannot_tell.fails_for = Some("a");
    let fakes = Fakes::new([("one", cannot_tell), ("two", with(&[("b", "web")]))]);
    let records = [Known::new("one", "a", true)];
    let error = looked(&fakes, &records).await.expect_err("refused");
    assert!(
        error.contains("no answer") && error.contains("PROVIDER/web"),
        "{error}"
    );
    let named = looked_for(&fakes, "two/web", Purpose::Use, &[]).await;
    assert_eq!(named.as_deref(), Ok("two b"));
}

#[tokio::test]
async fn nothing_is_deleted_while_a_provider_may_have_the_one_that_is_meant() {
    let mut part = with(&[("a", "web")]);
    part.problems = vec!["me/x cannot be read".to_owned()];
    let fakes = Fakes::new([("one", failing()), ("two", with(&[("b", "web")]))]);
    let partly = Fakes::new([("one", part), ("two", with(&[]))]);
    for (fakes, named, problem) in [
        (&fakes, "two/web", "plugin.one: API rate limit exceeded"),
        (&partly, "one/web", "ONE: me/x cannot be read"),
    ] {
        assert!(looked(fakes, &[]).await.is_ok());
        let gone = [Known::new("two", "gone", true)];
        for records in [&[][..], &gone] {
            let error = looked_for(fakes, "web", Purpose::Delete, records).await;
            let error = error.expect_err("refused");
            assert!(error.contains(problem), "{error}");
            let command = format!("`bcode machine delete {named}`");
            assert!(error.contains(&command), "{error}");
        }
        let found = looked_for(fakes, named, Purpose::Delete, &[]).await;
        assert!(found.is_ok_and(|found| found.starts_with(&named[..3])));
    }
}

#[tokio::test]
async fn a_provider_can_be_named() {
    let fakes = Fakes::new([("one", failing()), ("two", with(&[("b", "web")]))]);
    let looked = async |name| looked_for(&fakes, name, Purpose::Use, &[]).await;
    assert_eq!(
        looked("two/api").await.as_deref(),
        Ok("no machine is called two/api")
    );
    fakes.asked();
    let error = looked("one/web").await.expect_err("does not answer");
    assert!(error.contains("no provider is called one") && error.contains("rate limit"));
    let asked = fakes.asked();
    assert!(asked.iter().all(|asked| asked.ends_with("describe")));
}

#[tokio::test(start_paused = true)]
async fn a_provider_that_does_not_answer_hides_no_other_machine() {
    let mut hangs = with(&[("a", "api")]);
    hangs.slow = Duration::from_secs(300);
    let fakes = Fakes::new([("one", hangs), ("two", with(&[("b", "web")]))]);
    let began = tokio::time::Instant::now();
    let providers = fakes.providers();
    let answers = asked(&providers).await;
    assert!(began.elapsed() < Duration::from_secs(21));
    assert_eq!(answers.machines.len(), 1);
    let problems: Vec<_> = answers.problems().collect();
    assert_eq!(problems, ["ONE: did not answer within 20 seconds"]);
}

#[tokio::test]
async fn a_program_that_most_have_for_something_else_costs_nobody_anything() {
    let mut broken = Fake {
        access: Access::Own,
        broken: Some("it does not work"),
        ..Fake::default()
    }
    .offering(&Ability::ALL);
    broken.told(Ability::Add).missing = Some("the list is its own".to_owned());
    let fakes = Fakes::new([("bmux", broken), ("two", with(&[("b", "web")]))]);
    for purpose in [Purpose::Use, Purpose::Delete] {
        let found = looked_for(&fakes, "web", purpose, &[]).await;
        assert_eq!(found.as_deref(), Ok("two b"));
    }
    let providers = fakes.providers();
    let answers = asked(&providers).await;
    assert_eq!(answers.check_whole(), Ok(()));
    assert_eq!(answers.problems().next(), None);
    // It is told once, also to whoever looks for a machine that may be there.
    assert_eq!(
        answers.beside().collect::<Vec<_>>(),
        ["BMUX: it does not work"]
    );
    let told = looked_for(&fakes, "api", Purpose::Use, &[]).await;
    assert_eq!(
        told.as_deref(),
        Ok("no machine is called api\nBMUX: it does not work")
    );
    // Whoever used a machine of that name there may mean that one.
    let known = [Known::new("bmux", "a", true)];
    let error = looked_for(&fakes, "web", Purpose::Delete, &known).await;
    assert!(error.expect_err("refused").contains("BMUX"));
}

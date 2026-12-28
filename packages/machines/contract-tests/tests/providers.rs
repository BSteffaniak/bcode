//! The check itself, on a provider that has everything and on one that has nothing optional.
use bcode_machine_contract_tests::{Given, Lost, Provider, check, check_lost};
use bcode_machine_models::{
    Ability, AccountCheck, ActionRequest, ActionResult, AttemptName, AttemptRequest, AttemptResult,
    CredentialsConcern, KeptMachine, KeptMachines, KindOfMachines, LogRequest, Machine,
    MachineAbility, MachineAction, MachineAllowance, MachineAmount, MachineChoice, MachineCommand,
    MachineCommandRequest, MachineCreateRequest, MachineDeleted, MachineExtendRequest, MachineList,
    MachineLog, MachineParameter, MachineProviderInfo, MachineRequest, MachineState, MachineUsage,
    Offers, OtherUse, Pool, Price, Rate, Refused, RenameRequest, Room, RoomRequest, SignInRequest,
    SignInState, SignedOut, Size, SizeList, SizesRequest, SleepingMachines, Snapshot,
    SnapshotCreateRequest, SnapshotList, SnapshotRequest, SnapshotSaveRequest, SnapshotState,
    account, actions, allowances, attempts, care, contract, is_attempt, kind, offers, room,
    sign_in, sizes, sleep, snapshots,
};
use bmux_plugin_sdk::author::{Call, Error, Result};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

/// A service in memory.
#[derive(Default)]
struct Service {
    machines: Mutex<BTreeMap<String, Machine>>,
    snapshots: Mutex<BTreeSet<String>>,
    /// What it says that it cannot do, although it can.
    denies: Option<Ability>,
    /// The machine of each attempt.
    attempts: Mutex<BTreeMap<String, String>>,
    /// What goes wrong with every attempt.
    loses: Option<Lost>,
    /// It says that there is no machine before that is certain.
    is_hasty: bool,
    /// It keeps nothing and can do nothing that is optional.
    is_plain: bool,
    /// Why no credential belongs there, and the page that says so.
    concern: Option<(&'static str, Option<&'static str>)>,
}

fn machine(id: &str, state: MachineState) -> Machine {
    Machine {
        id: id.to_owned(),
        name: id.to_owned(),
        state,
        detail: None,
        stops_at: None,
        size: None,
    }
}

impl Service {
    fn new(is_plain: bool) -> Self {
        let service = Self {
            is_plain,
            ..Self::default()
        };
        for (id, state) in [
            ("on", MachineState::Running),
            ("off", MachineState::Stopped),
            ("dozes", MachineState::Stopped),
        ] {
            let mut machines = service.machines.lock().expect("machines");
            machines.insert(id.to_owned(), machine(id, state));
        }
        service
    }

    fn change(&self, id: &str, change: impl FnOnce(&mut Machine)) -> Result<Machine> {
        let mut machines = self.machines.lock().expect("machines");
        let machine = machines
            .get_mut(id)
            .ok_or_else(|| Error::service("machine_not_found", "it is gone"))?;
        change(machine);
        Ok(machine.clone())
    }

    fn unless_plain(&self) -> Result<()> {
        if self.is_plain {
            return Err(Error::service("machine_unsupported", "it cannot do that"));
        }
        Ok(())
    }
}

impl contract::v1::MachineProvider for Service {
    async fn describe(&self, _cx: &Call) -> Result<MachineProviderInfo> {
        Ok(MachineProviderInfo {
            provider_id: "memory".to_owned(),
            display_name: "Memory".to_owned(),
            problem: None,
            not_set_up: false,
            existing: false,
            no_copies: self.is_plain,
            disposable: self.is_plain,
        })
    }

    async fn list_machines(&self, _cx: &Call) -> Result<MachineList> {
        let machines = self.machines.lock().expect("machines");
        Ok(MachineList {
            machines: machines.values().cloned().collect(),
            problems: Vec::new(),
        })
    }

    async fn get(&self, _cx: &Call, request: MachineRequest) -> Result<Machine> {
        self.change(&request.id, |_| ())
    }

    async fn create(&self, _cx: &Call, request: MachineCreateRequest) -> Result<Machine> {
        if request.copy_of.is_some() {
            self.unless_plain()?;
        }
        let new = machine(&request.name, MachineState::Starting);
        let mut machines = self.machines.lock().expect("machines");
        machines.insert(new.id.clone(), new.clone());
        Ok(new)
    }

    async fn extend(&self, _cx: &Call, request: MachineExtendRequest) -> Result<Machine> {
        self.change(&request.id, |machine| {
            machine.stops_at = Some(request.lifetime_seconds);
        })
    }

    async fn start(&self, _cx: &Call, request: MachineExtendRequest) -> Result<Machine> {
        self.unless_plain()?;
        self.change(&request.id, |machine| {
            machine.state = MachineState::Starting;
        })
    }

    async fn stop(&self, _cx: &Call, request: MachineRequest) -> Result<Machine> {
        self.unless_plain()?;
        self.change(&request.id, |machine| {
            machine.state = MachineState::Stopping;
        })
    }

    async fn delete(&self, _cx: &Call, request: MachineRequest) -> Result<MachineDeleted> {
        self.machines.lock().expect("machines").remove(&request.id);
        Ok(MachineDeleted { id: request.id })
    }

    async fn reach(&self, _cx: &Call, request: MachineCommandRequest) -> Result<MachineCommand> {
        self.change(&request.id, |_| ())?;
        Ok(MachineCommand {
            program: "sh".to_owned(),
            args: vec!["-c".to_owned()],
        })
    }
}

impl offers::v1::MachineOffers for Service {
    async fn declare(&self, _cx: &Call) -> Result<Offers> {
        let abilities = Ability::ALL.map(|ability| {
            let denied = self.denies == Some(ability);
            let told = MachineAbility {
                missing: denied.then(|| "it does not want to".to_owned()),
                limit: None,
                longest_seconds: None,
                loses: (!ability.only_tells()).then(|| "something".to_owned()),
            };
            (ability.id().to_owned(), told)
        });
        let choice = MachineChoice {
            value: "one".to_owned(),
            label: None,
            about: None,
        };
        Ok(Offers {
            abilities: abilities.into(),
            sizes: vec![choice.clone()],
            places: vec![choice.clone()],
            actions: vec![MachineAction {
                id: "paint".to_owned(),
                title: "Paint it".to_owned(),
                about: None,
                parameters: vec![MachineParameter {
                    id: "color".to_owned(),
                    title: "Color".to_owned(),
                    about: None,
                    options: vec![choice],
                    required: true,
                }],
                loses: None,
                of_machine: false,
            }],
        })
    }
}

impl account::v1::MachineAccount for Service {
    async fn check(&self, _cx: &Call) -> Result<AccountCheck> {
        Ok(AccountCheck {
            account: Some("somebody".to_owned()),
            problems: Vec::new(),
        })
    }

    async fn sign_in(&self, _cx: &Call, _request: SignInRequest) -> Result<MachineCommand> {
        Ok(MachineCommand {
            program: "true".to_owned(),
            args: Vec::new(),
        })
    }

    async fn sign_out(&self, _cx: &Call) -> Result<SignedOut> {
        Ok(SignedOut { note: None })
    }
}

impl care::v1::MachineCare for Service {
    async fn rename(&self, _cx: &Call, request: RenameRequest) -> Result<Machine> {
        self.change(&request.id, |machine| machine.name = request.name)
    }

    async fn recover(&self, _cx: &Call, request: MachineRequest) -> Result<Machine> {
        self.change(&request.id, |machine| {
            machine.state = MachineState::Starting;
        })
    }

    async fn usage(&self, _cx: &Call, _request: MachineRequest) -> Result<MachineUsage> {
        Ok(MachineUsage {
            used: vec![MachineAmount {
                amount: 1.0,
                unit: "hours".to_owned(),
            }],
            per_hour: Vec::new(),
        })
    }

    async fn logs(&self, _cx: &Call, _request: LogRequest) -> Result<MachineLog> {
        Ok(MachineLog {
            lines: vec!["made".to_owned()],
        })
    }

    async fn kept(&self, _cx: &Call) -> Result<KeptMachines> {
        Ok(KeptMachines {
            machines: vec![KeptMachine {
                id: "off".to_owned(),
                until: 1,
            }],
        })
    }
}

impl snapshots::v1::MachineSnapshots for Service {
    async fn list_snapshots(&self, _cx: &Call) -> Result<SnapshotList> {
        let snapshots = self.snapshots.lock().expect("snapshots");
        Ok(SnapshotList {
            snapshots: snapshots.iter().map(|name| ready(name)).collect(),
        })
    }

    async fn save_snapshot(&self, _cx: &Call, request: SnapshotSaveRequest) -> Result<Snapshot> {
        let mut snapshots = self.snapshots.lock().expect("snapshots");
        if !snapshots.insert(request.name.clone()) {
            return Err(Error::failed("that name is taken"));
        }
        Ok(ready(&request.name))
    }

    async fn delete_snapshot(
        &self,
        _cx: &Call,
        request: SnapshotRequest,
    ) -> Result<SnapshotRequest> {
        (self.snapshots.lock().expect("snapshots")).remove(&request.name);
        Ok(request)
    }

    async fn create_from_snapshot(
        &self,
        cx: &Call,
        request: SnapshotCreateRequest,
    ) -> Result<Machine> {
        contract::v1::MachineProvider::create(self, cx, request.machine).await
    }
}

fn ready(name: &str) -> Snapshot {
    Snapshot {
        name: name.to_owned(),
        state: SnapshotState::Ready,
        detail: None,
        of: None,
        made_at: None,
        bytes: None,
    }
}

impl actions::v1::MachineActions for Service {
    async fn act(&self, _cx: &Call, request: ActionRequest) -> Result<ActionResult> {
        match (&*request.action, request.arguments.get("color")) {
            ("paint", Some(color)) => Ok(ActionResult {
                message: format!("it is {color}"),
            }),
            _ => Err(Error::failed("that cannot be done")),
        }
    }
}

impl allowances::v1::MachineAllowances for Service {
    async fn allowance(&self, _cx: &Call) -> Result<MachineAllowance> {
        Ok(MachineAllowance {
            left: 1.0,
            unit: "hours".to_owned(),
            used_per_hour: None,
            renews_at: None,
        })
    }
}

impl sign_in::v1::MachineSignIn for Service {
    async fn state(&self, _cx: &Call) -> Result<SignInState> {
        Ok(SignInState { missing: false })
    }
}

impl sleep::v1::MachineSleep for Service {
    async fn asleep(&self, _cx: &Call) -> Result<SleepingMachines> {
        Ok(SleepingMachines {
            ids: vec!["dozes".to_owned()],
        })
    }
}

/// Where its machines are, without which it finds none.
const PLACE: &str = "shelf";

impl sizes::v1::MachineSizes for Service {
    async fn sizes(&self, _cx: &Call, _request: SizesRequest) -> Result<SizeList> {
        let price = Price {
            unit: "USD".to_owned(),
            awake: vec![Rate {
                what: "time".to_owned(),
                amount: 0.1,
            }],
            asleep: Some(Vec::new()),
            plan_per_hour: Some(1.0),
            not_included: Some("traffic".to_owned()),
            at_most: Some(0.2),
            step_seconds: Some(3600),
            least_seconds: Some(60),
            holds_until: None,
        };
        Ok(SizeList {
            sizes: vec![Size {
                value: "one".to_owned(),
                processors: Some(1),
                memory_bytes: Some(1_000_000_000),
                disk_bytes: None,
                system: Some("linux".to_owned()),
                architecture: None,
                price: Some(price),
                may_end_early: Some("spot capacity".to_owned()),
            }],
            ends: Some("sleeps".to_owned()),
            project: Some(PLACE.to_owned()),
            only_for: Some(vec!["example.org/me/web".to_owned()]),
        })
    }
}

impl room::v1::MachineRoom for Service {
    async fn room(&self, _cx: &Call, _request: RoomRequest) -> Result<Room> {
        Ok(Room {
            pools: vec![Pool {
                id: "shelf".to_owned(),
                title: "the shelf".to_owned(),
                unit: "machines".to_owned(),
                takes: 1.0,
                most: Some(9.0),
                used: Some(4.0),
                complete: true,
                free: None,
                others: vec![OtherUse {
                    what: "books".to_owned(),
                    used: 1.0,
                    waiting: Some(2.0),
                }],
            }],
            wait_seconds: None,
        })
    }
}

impl kind::v1::MachineKind for Service {
    async fn kind(&self, _cx: &Call) -> Result<KindOfMachines> {
        let concern = self.concern.map(|(why, link)| CredentialsConcern {
            why: why.to_owned(),
            link: link.map(str::to_owned),
        });
        Ok(KindOfMachines {
            private: true,
            kept: true,
            against_credentials: concern,
        })
    }
}

fn now() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.expect("time").as_secs()
}

impl attempts::v1::MachineAttempts for Service {
    async fn create_once(&self, cx: &Call, request: AttemptRequest) -> Result<AttemptResult> {
        if !is_attempt(&request.attempt) {
            let message = "that is no name of an attempt";
            return Ok(AttemptResult::refused(Refused::Impossible, message));
        }
        if request.machine.project.as_deref() != Some(PLACE) {
            let message = "it would not be found again";
            return Ok(AttemptResult::refused(Refused::Impossible, message));
        }
        if now() >= request.create_before {
            return Ok(AttemptResult::refused(Refused::None, "it is too late"));
        }
        let lost = || Error::failed("the connection was lost");
        if self.loses == Some(Lost::Question) {
            return Err(lost());
        }
        let made = contract::v1::MachineProvider::create(self, cx, request.machine).await?;
        let mut attempts = self.attempts.lock().expect("attempts");
        attempts.insert(request.attempt, made.id.clone());
        drop(attempts);
        if self.loses == Some(Lost::Answer) {
            return Err(lost());
        }
        Ok(AttemptResult::made(made))
    }

    async fn find_attempt(&self, _cx: &Call, request: AttemptName) -> Result<AttemptResult> {
        if request.project.as_deref() != Some(PLACE) {
            return Err(Error::failed("nobody said where to look"));
        }
        let id = self.attempts.lock().expect("attempts");
        let id = id.get(&request.attempt).cloned();
        let machine = id.and_then(|id| self.change(&id, |_| ()).ok());
        Ok(match machine {
            Some(machine) => AttemptResult::made(machine),
            None if self.is_hasty => AttemptResult::refused(Refused::None, "there is none"),
            None => AttemptResult::not_found(request.create_before, now()),
        })
    }
}

const GIVEN: Given<'_> = Given {
    running: "on",
    stopped: Some("off"),
    gone: "nowhere",
    may_be_hidden: false,
    address: None,
};

fn manifest(kinds: &[&str]) -> String {
    let services = kinds.iter();
    services
        .map(|kind| format!("[[services]]\ninterface_id = \"machine-{kind}/v1\"\n"))
        .collect()
}

fn with_everything(service: Service) -> Provider {
    let service = Arc::new(service);
    let kinds = [
        "provider",
        "offers",
        "account",
        "care",
        "snapshots",
        "actions",
        "allowances",
        "sign-in",
        "sleep",
        "sizes",
        "room",
        "attempts",
        "kind",
    ];
    Provider::new(&service, &manifest(&kinds))
        .with_offers(&service)
        .with_account(&service)
        .with_care(&service)
        .with_snapshots(&service)
        .with_actions(&service)
        .with_allowances(&service)
        .with_sign_in(&service)
        .with_sleep(&service)
        .with_sizes(&service)
        .with_room(&service)
        .with_attempts(&service)
        .with_kind(&service)
}

#[tokio::test]
async fn a_provider_with_everything_passes() {
    check(&with_everything(Service::new(false)), GIVEN).await;
}

#[tokio::test]
async fn a_provider_with_nothing_optional_passes() {
    let plain = Provider::new(&Arc::new(Service::new(true)), &manifest(&["provider"]));
    check(&plain, GIVEN).await;
}

/// Each place of a plugin with several is a provider, with a kind of its own.
#[tokio::test]
async fn places_differ_in_what_speaks_against_credentials() {
    for concern in [
        None,
        Some((
            "Its terms forbid them.",
            Some("https://example.com/terms#secrets"),
        )),
        Some(("It keeps a copy of the memory for ever.", None)),
    ] {
        let mut place = Service::new(false);
        place.concern = concern;
        check(&with_everything(place), GIVEN).await;
    }
}

#[tokio::test]
#[should_panic(expected = "does not begin with https://")]
async fn a_concern_with_a_link_that_is_none_is_caught() {
    let mut service = Service::new(false);
    service.concern = Some(("Its terms forbid them.", Some("our terms")));
    check(&with_everything(service), GIVEN).await;
}

#[tokio::test]
#[should_panic(expected = "an empty text")]
async fn a_concern_without_a_reason_is_caught() {
    let mut service = Service::new(false);
    service.concern = Some(("", None));
    check(&with_everything(service), GIVEN).await;
}

#[tokio::test]
#[should_panic(expected = "recover is not offered")]
async fn one_that_does_what_it_says_it_cannot_is_caught() {
    let mut service = Service::new(false);
    service.denies = Some(Ability::Recover);
    check(&with_everything(service), GIVEN).await;
}

#[tokio::test]
#[should_panic(expected = "stop failed")]
async fn one_that_cannot_do_what_it_says_is_caught() {
    let service = Arc::new(Service::new(true));
    let provider = Provider::new(&service, &manifest(&["provider", "offers"]));
    check(&provider.with_offers(&Arc::new(OnlyStop)), GIVEN).await;
}

#[tokio::test]
async fn one_that_loses_an_answer_or_a_question_passes() {
    for lost in [Lost::Answer, Lost::Question] {
        let mut service = Service::new(false);
        service.loses = Some(lost);
        check_lost(&with_everything(service), GIVEN, lost).await;
    }
}

#[tokio::test]
#[should_panic(expected = "a machine may still come")]
async fn one_that_is_certain_too_early_is_caught() {
    let mut service = Service::new(false);
    service.is_hasty = true;
    check(&with_everything(service), GIVEN).await;
}

#[tokio::test]
#[should_panic(expected = "after a lost Answer")]
async fn one_that_forgets_what_it_may_have_made_is_caught() {
    let mut service = Service::new(false);
    // The machine was made, and the plugin looks for it in the wrong way.
    service.loses = Some(Lost::Question);
    check_lost(&with_everything(service), GIVEN, Lost::Answer).await;
}

/// Declares that a machine can be turned off.
struct OnlyStop;

impl offers::v1::MachineOffers for OnlyStop {
    async fn declare(&self, _cx: &Call) -> Result<Offers> {
        let can = MachineAbility {
            missing: None,
            limit: None,
            longest_seconds: None,
            loses: None,
        };
        Ok(Offers {
            abilities: [(Ability::Stop.id().to_owned(), can)].into(),
            sizes: Vec::new(),
            places: Vec::new(),
            actions: Vec::new(),
        })
    }
}

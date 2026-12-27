//! The check itself, on a provider that has everything and on one that has nothing optional.
use bcode_machine_contract_tests::{Given, Provider, check};
use bcode_machine_models::{
    Ability, AccountCheck, ActionRequest, ActionResult, KeptMachine, KeptMachines, LogRequest,
    Machine, MachineAbility, MachineAction, MachineAllowance, MachineAmount, MachineChoice,
    MachineCommand, MachineCommandRequest, MachineCreateRequest, MachineDeleted,
    MachineExtendRequest, MachineList, MachineLog, MachineParameter, MachineProviderInfo,
    MachineRequest, MachineState, MachineUsage, Offers, RenameRequest, SignInRequest, SignInState,
    SignedOut, SleepingMachines, Snapshot, SnapshotCreateRequest, SnapshotList, SnapshotRequest,
    SnapshotSaveRequest, SnapshotState, account, actions, allowances, care, contract, offers,
    sign_in, sleep, snapshots,
};
use bmux_plugin_sdk::author::{Call, Error, Result};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
};

/// A service in memory.
#[derive(Default)]
struct Service {
    machines: Mutex<BTreeMap<String, Machine>>,
    snapshots: Mutex<BTreeSet<String>>,
    /// What it says that it cannot do, although it can.
    denies: Option<Ability>,
    /// It keeps nothing and can do nothing that is optional.
    is_plain: bool,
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

const GIVEN: Given<'_> = Given {
    running: "on",
    stopped: Some("off"),
    gone: "nowhere",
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

//! A whole provider plugin, as small as it gets. `docs/machine-providers.md` explains it.
//!
//! Its service is a shelf of machines in memory. A real one asks its service in `list`, `create` and
//! `delete`, and names a program in `reach` that runs a command there, such as `ssh`.
use bcode_machine_contract_tests::{Given, Provider, check};
use bcode_machine_models::{
    Machine, MachineAbility, MachineCommand, MachineCommandRequest, MachineCreateRequest,
    MachineDeleted, MachineExtendRequest, MachineList, MachineProviderInfo, MachineRequest,
    MachineState, Offers, contract, offers,
};
use bmux_plugin_sdk::author::{Call, Declarations, Error, Plugin, Result};
use std::sync::{Arc, Mutex};

const MANIFEST: &str = include_str!("example/bcode-plugin.toml");

#[derive(Default)]
struct Shelf {
    machines: Mutex<Vec<Machine>>,
}

impl Plugin for Shelf {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn contract::v1::MachineProvider>();
        d.provide::<dyn offers::v1::MachineOffers>();
    }
}

impl contract::v1::MachineProvider for Shelf {
    async fn describe(&self, _cx: &Call) -> Result<MachineProviderInfo> {
        Ok(MachineProviderInfo {
            provider_id: "shelf".to_owned(),
            display_name: "Shelf".to_owned(),
            problem: None, // or what the user has to do first
            not_set_up: false,
            existing: false,
            no_copies: true,
            disposable: true,
        })
    }

    async fn list_machines(&self, _cx: &Call) -> Result<MachineList> {
        Ok(MachineList {
            machines: self.machines.lock().expect("machines").clone(),
            problems: Vec::new(),
        })
    }

    async fn get(&self, _cx: &Call, request: MachineRequest) -> Result<Machine> {
        let machines = self.machines.lock().expect("machines");
        let found = machines.iter().find(|machine| machine.id == request.id);
        let found = found.cloned();
        drop(machines);
        found.ok_or_else(|| Error::service("machine_not_found", "it is gone"))
    }

    async fn create(&self, _cx: &Call, request: MachineCreateRequest) -> Result<Machine> {
        if request.copy_of.is_some() {
            return Err(unsupported());
        }
        let machine = Machine {
            id: format!("shelf-{}", request.name),
            name: request.name,
            state: MachineState::Running, // or `Starting`: then it is asked for with `get`
            detail: None,
            stops_at: None,
            size: request.size,
        };
        let mut machines = self.machines.lock().expect("machines");
        machines.push(machine.clone());
        drop(machines);
        Ok(machine)
    }

    async fn extend(&self, _cx: &Call, _request: MachineExtendRequest) -> Result<Machine> {
        Err(unsupported())
    }

    async fn start(&self, _cx: &Call, _request: MachineExtendRequest) -> Result<Machine> {
        Err(unsupported())
    }

    async fn stop(&self, _cx: &Call, _request: MachineRequest) -> Result<Machine> {
        Err(unsupported())
    }

    async fn delete(&self, _cx: &Call, request: MachineRequest) -> Result<MachineDeleted> {
        let mut machines = self.machines.lock().expect("machines");
        machines.retain(|machine| machine.id != request.id);
        drop(machines);
        Ok(MachineDeleted { id: request.id })
    }

    async fn reach(&self, cx: &Call, request: MachineCommandRequest) -> Result<MachineCommand> {
        let machine = self.get(cx, MachineRequest { id: request.id }).await?;
        let mut args = vec![machine.name];
        if request.terminal {
            args.insert(0, "-t".to_owned());
        }
        Ok(MachineCommand {
            program: "ssh".to_owned(),
            args,
        })
    }
}

/// Optional: limits and reasons in the words of this service.
impl offers::v1::MachineOffers for Shelf {
    async fn declare(&self, _cx: &Call) -> Result<Offers> {
        let able = MachineAbility {
            missing: None,
            limit: None,
            longest_seconds: None,
            loses: None,
        };
        let create = MachineAbility {
            limit: Some("a machine goes back on the shelf after a day".to_owned()),
            longest_seconds: Some(24 * 3600),
            ..able.clone()
        };
        let extend = MachineAbility {
            missing: Some("the time is set when the machine is taken".to_owned()),
            ..able
        };
        Ok(Offers {
            abilities: [("create", create), ("extend", extend)]
                .map(|(id, ability)| (id.to_owned(), ability))
                .into(),
            sizes: Vec::new(),
            places: Vec::new(),
            actions: Vec::new(),
        })
    }
}

fn unsupported() -> Error {
    Error::service("machine_unsupported", "the shelf cannot do that")
}

bcode_plugin_sdk::declared_plugin!(
    Shelf,
    manifest = MANIFEST,
    provides = [
        (
            contract::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
        (
            offers::SERVICE_DESCRIPTOR,
            bcode_machine_models::bpdl::SERVICE_PACKAGES
        ),
    ],
);

#[tokio::test]
async fn it_does_what_the_contract_says() {
    let shelf = Arc::new(Shelf::default());
    shelf.machines.lock().expect("machines").push(Machine {
        id: "shelf-web".to_owned(),
        name: "web".to_owned(),
        state: MachineState::Running,
        detail: None,
        stops_at: None,
        size: None,
    });
    let given = Given {
        running: "shelf-web",
        stopped: None,
        gone: "shelf-none",
        may_be_hidden: false,
        address: None,
    };
    check(&Provider::new(&shelf, MANIFEST).with_offers(&shelf), given).await;
}

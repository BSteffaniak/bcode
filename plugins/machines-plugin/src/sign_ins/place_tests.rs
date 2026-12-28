//! Placing, with plugins that are not there and directories as machines.
use super::*;
use crate::{
    config::Settings,
    fleet::Fleet,
    providers::{Host, Providers},
    sign_ins::{found, plan::plan},
};
use bcode_machine_models::{
    KindOfMachines,
    agent::{
        self, AgentDescription, FoundSignIn, FoundSignIns, PackedSignIn, SignInOffer, SignInState,
        client as agent_api,
    },
};
use bcode_plugin_sdk::{ServiceRequest, ServiceResponse};
use bmux_plugin_sdk::{decode_service_message, encode_service_message, service_contract};
use futures_util::future::{BoxFuture, ready};
use std::{path::Path, sync::Mutex};

pub const SECRET: &str = "a-secret-that-nobody-sees";
const PRIVATE: KindOfMachines = KindOfMachines {
    private: true,
    kept: true,
};

/// A plugin whose agent reads `~/.agent/key`.
#[derive(Default)]
pub struct Agent {
    place: Option<&'static str>,
    directories: Mutex<Vec<String>>,
}

fn told(name: &str, fingerprint: &str) -> FoundSignIn {
    FoundSignIn {
        name: name.to_owned(),
        title: "Key of Agent".to_owned(),
        harnesses: vec!["agent".to_owned()],
        state: SignInState::SignedIn,
        reason: None,
        account: None,
        ends_at: None,
        fingerprint: Some(fingerprint.to_owned()),
        sign_in: None,
        sign_in_there: None,
        ways: vec![SignInOffer {
            way: SignInWay::Copy,
            risk: None,
            exclusive: false,
            missing: None,
            fix: None,
            credential: None,
        }],
    }
}

fn said<T: serde::Serialize>(answer: &T) -> ServiceResponse {
    let payload = encode_service_message(answer).expect("answer");
    ServiceResponse {
        payload: service_contract::encode_response(&payload),
        error: None,
    }
}

impl Host for Agent {
    fn invoke(&self, _: String, request: ServiceRequest) -> BoxFuture<'_, ServiceResponse> {
        let body = service_contract::decode_for(
            agent::INTERFACE_ID_STR,
            agent::SERVICE_CONTRACT,
            &request.payload,
        )
        .expect("request");
        Box::pin(ready(match &*request.operation {
            "describe" => said(&AgentDescription {
                programs: Vec::new(),
            }),
            "find" => said(&FoundSignIns {
                sign_ins: vec![told("agent-key", "one"), told("../bad", "x")],
            }),
            "pack" => {
                let wanted: agent_api::PackRequest = decode_service_message(body).expect("pack");
                let directory = wanted.request.directory;
                std::fs::write(Path::new(&directory).join("key"), SECRET).expect("packed");
                self.directories
                    .lock()
                    .expect("directories")
                    .push(directory);
                let place = self
                    .place
                    .unwrap_or("mkdir -p ~/.agent && cp \"$SIGN_IN_DIRECTORY/key\" ~/.agent/key");
                said(&PackedSignIn {
                    place: place.to_owned(),
                    remove: "cmp -s \"$SIGN_IN_DIRECTORY/key\" ~/.agent/key && rm ~/.agent/key; :"
                        .to_owned(),
                    check: Some(
                        "command -v some-agents-cli >/dev/null || exit 3; grep -q secret ~/.agent/key"
                            .to_owned(),
                    ),
                    renew_by: None,
                })
            }
            other => panic!("{other} was not expected"),
        }))
    }
}

/// The plugins of machines, and that of the agent.
pub struct Both<'a>(&'a Agent, crate::find::tests::Fakes);

impl<'a> Both<'a> {
    pub fn new(agent: &'a Agent, fleet: &Fleet) -> Self {
        Self(agent, fleet.fakes())
    }

    pub fn providers(&self) -> Providers<'_> {
        let serves = |id: &str| [id.to_owned()].into();
        Providers::new(
            self,
            [
                (
                    "plugin.one".to_owned(),
                    serves(bcode_machine_models::contract::INTERFACE_ID_STR),
                ),
                ("plugin.agent".to_owned(), serves(agent::INTERFACE_ID_STR)),
            ],
        )
    }
}

impl Host for Both<'_> {
    fn invoke(&self, plugin: String, request: ServiceRequest) -> BoxFuture<'_, ServiceResponse> {
        if plugin == "plugin.agent" {
            self.0.invoke(plugin, request)
        } else {
            self.1.invoke(plugin, request)
        }
    }
}

/// Do something with the sign-ins that the machine `web` would get.
async fn placed(agent: &Agent, fleet: &Fleet) -> Result<(), String> {
    let all = found::ask(agent, &["plugin.agent".to_owned()]).await;
    assert_eq!(
        all.sign_ins.len(),
        1,
        "a name that leaves its directory is refused: {:?}",
        all.problems
    );
    assert_eq!(all.problems.len(), 1);
    let config = Settings::of("").unplaced(None).expect("settings");
    let plan = plan(
        &all,
        &config,
        &BTreeMap::new(),
        &PRIVATE,
        &["agent".to_owned()].into(),
    );
    let fakes = Both::new(agent, fleet);
    let providers = fakes.providers();
    let provider = providers.wanted("one").await.expect("provider");
    let machine = crate::find::tests::machine("web", "web");
    place(provider, &machine, &plan.gets[0]).await.map(drop)
}

#[tokio::test]
async fn a_sign_in_is_placed_tried_and_taken_back() {
    let (agent, fleet) = (Agent::default(), Fleet::new(["web"]));
    // Twice does no harm.
    placed(&agent, &fleet).await.expect("placed");
    placed(&agent, &fleet).await.expect("placed again");
    let key = fleet.home("web").join(".agent/key");
    assert_eq!(std::fs::read_to_string(&key).expect("key"), SECRET);
    for directory in agent.directories.lock().expect("directories").iter() {
        assert!(!Path::new(directory).exists(), "a secret stayed here");
    }
    let fakes = Both::new(&agent, &fleet);
    let providers = fakes.providers();
    let provider = providers.wanted("one").await.expect("provider");
    let machine = crate::find::tests::machine("web", "web");
    let has = there(provider, &machine).await.expect("there");
    assert_eq!(
        has,
        [("agent-key".to_owned(), "copy-one-".to_owned())].into()
    );
    let works = || check(provider, &machine, "agent-key");
    assert_eq!(works().await, Ok(Works::Untried));
    fleet.program("web", "some-agents-cli", "#!/bin/sh\n");
    assert_eq!(works().await, Ok(Works::Yes));
    std::fs::write(&key, "changed there").expect("changed");
    assert_eq!(works().await, Ok(Works::No));
    // What somebody changed since is theirs.
    remove(provider, &machine, "agent-key")
        .await
        .expect("removed");
    assert!(key.exists());
    assert!(there(provider, &machine).await.expect("there").is_empty());
    remove(provider, &machine, "agent-key")
        .await
        .expect("nothing to remove");
    placed(&agent, &fleet).await.expect("placed");
    remove_all(provider, &machine).await.expect("removed");
    assert!(!key.exists());
}

#[tokio::test]
async fn one_that_cannot_be_placed_leaves_nothing() {
    let agent = Agent {
        place: Some("mkdir -p ~/.agent; cp \"$SIGN_IN_DIRECTORY/key\" ~/.agent/key; exit 1"),
        ..Agent::default()
    };
    let fleet = Fleet::new(["web"]);
    let error = placed(&agent, &fleet).await.expect_err("it failed");
    assert!(!error.contains(SECRET), "{error}");
    let home = fleet.home("web");
    assert!(!home.join(".agent/key").exists());
    assert!(
        !home
            .join(".config/bcode/machine/sign-ins/agent-key")
            .exists()
    );
}

#[tokio::test]
async fn a_copy_goes_only_to_machines_that_use_it() {
    let agent = Agent::default();
    let all = found::ask(&agent, &["plugin.agent".to_owned()]).await;
    let gets = |text: &str, kind: &KindOfMachines, harness: &[&str]| {
        let config = Settings::of(text).unplaced(None).expect("settings");
        let harnesses = harness.iter().map(|one| (*one).to_owned()).collect();
        let plan = plan(&all, &config, &BTreeMap::new(), kind, &harnesses);
        (plan.gets.len(), plan.left.len())
    };
    let runner = KindOfMachines {
        private: false,
        kept: false,
    };
    assert_eq!(gets("", &PRIVATE, &["agent"]), (1, 0));
    assert_eq!(gets("", &PRIVATE, &["other"]), (0, 0));
    assert_eq!(gets("", &PRIVATE, &[]), (0, 0));
    // The agent was chosen, so the user is told why it gets nothing.
    assert_eq!(gets("", &runner, &["agent"]), (0, 1));
    assert_eq!(gets("inherit = false", &PRIVATE, &["agent"]), (0, 0));
    let named = "sign_ins.agent-key.ways = ['copy']";
    assert_eq!(gets(named, &PRIVATE, &[]), (1, 0));
    let none = "sign_ins.agent-key.ways = []";
    assert_eq!(gets(none, &PRIVATE, &["other"]), (0, 0));
}

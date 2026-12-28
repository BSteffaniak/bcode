//! Placing, with plugins that are not there and directories as machines.
use super::*;
use crate::{
    config::Settings,
    fleet::Fleet,
    providers::{Host, Providers},
    sign_ins::{
        bring::Bringing,
        consent::Word,
        found,
        plan::{Fix, plan},
    },
};
use bcode_machine_models::{
    KindOfMachines,
    agent::{
        self, AgentDescription, AgentProgram, FoundSignIn, FoundSignIns, PackedSettings,
        PackedSignIn, SignInOffer, SignInState, client as agent_api,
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
                programs: vec![AgentProgram {
                    harness: "agent".to_owned(),
                    title: "Agent".to_owned(),
                    there: "[ -e ~/.agent-installed ]".to_owned(),
                    install: Some("echo x >>~/.agent-installed".to_owned()),
                    by_hand: None,
                }],
            }),
            "settings" => said(&PackedSettings { packed: None }),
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

/// The kind of the machines of these tests is not told, so that a rule has to allow copies there.
const SHARED: &str = "sign_ins.agent-key.copy_to = ['private', 'shared']";

#[tokio::test]
async fn an_agent_that_is_chosen_later_gets_its_program_and_sign_in_after_one_question() {
    let directory = tempfile::tempdir().expect("directory");
    crate::record::use_directory(directory.path().join("machines"));
    let (agent, fleet) = (Agent::default(), Fleet::new(["web"]));
    let fakes = Both::new(&agent, &fleet);
    let providers = fakes.providers();
    let provider = providers.wanted("one").await.expect("provider");
    let machine = crate::find::tests::machine("web", "web");
    let config = |text: &str| Settings::of(text).unplaced(None).expect("settings");
    let shared = config(SHARED);
    let home = fleet.home("web");
    let (key, program) = (home.join(".agent/key"), home.join(".agent-installed"));
    let mut record = crate::record::Record::default();
    let not_asked = |_: &[crate::sign_ins::consent::Copy], _: &str| panic!("asked again");

    // No agent is chosen: nothing is needed, and nothing is asked.
    let none = Bringing::settle(provider, &shared, &mut record, None, not_asked);
    let none = none.await.expect("settled");
    none.bring(provider, &machine, &mut record, false).await;
    assert!(!key.exists() && !program.exists());

    let agents = Some("agent");
    let asked = Bringing::settle(
        provider,
        &shared,
        &mut record,
        agents,
        |copies, _| {
            assert_eq!(copies[0].name, "agent-key");
            Word::Once
        },
    );
    let asked = asked.await.expect("settled");
    asked.bring(provider, &machine, &mut record, false).await;
    assert_eq!(std::fs::read_to_string(&key).expect("key"), SECRET);
    assert!(program.exists() && asked.lacks("web").is_empty());

    // The answer and the agent stay with the machine.
    let again = Bringing::settle(provider, &shared, &mut record, None, not_asked);
    let again = again.await.expect("settled");
    again.bring(provider, &machine, &mut record, true).await;
    assert!(key.exists());
    assert_eq!(std::fs::read_to_string(&program).expect("once"), "x\n");

    // A rule that gives it no more takes it back.
    let rule = config("sign_ins.agent-key.ways = []");
    let gone = Bringing::settle(provider, &rule, &mut record, None, not_asked);
    let gone = gone.await.expect("settled");
    gone.bring(provider, &machine, &mut record, false).await;
    assert!(!key.exists() && record.sign_ins.is_empty());
}

#[tokio::test]
async fn a_copy_that_was_refused_is_not_made_and_told_with_the_command_that_allows_it() {
    let directory = tempfile::tempdir().expect("directory");
    crate::record::use_directory(directory.path().join("machines"));
    let (agent, fleet) = (Agent::default(), Fleet::new(["web"]));
    let fakes = Both::new(&agent, &fleet);
    let providers = fakes.providers();
    let provider = providers.wanted("one").await.expect("provider");
    let machine = crate::find::tests::machine("web", "web");
    let config = Settings::of(SHARED).unplaced(None).expect("settings");
    let mut record = crate::record::Record::default();
    let no = Bringing::settle(provider, &config, &mut record, Some("agent"), |_, _| {
        Word::No
    });
    let no = no.await.expect("settled");
    no.bring(provider, &machine, &mut record, false).await;
    assert!(!fleet.home("web").join(".agent/key").exists());
    let lacks = no.lacks("web").join(" ");
    assert!(lacks.contains("bcode accounts allow agent-key"), "{lacks}");
}

#[tokio::test]
async fn what_ends_other_copies_is_only_offered_as_a_command() {
    let agent = Agent::default();
    let mut all = found::ask(&agent, &["plugin.agent".to_owned()]).await;
    let config = Settings::of("").unplaced(None).expect("settings");
    let fix = |all: &found::All| {
        let harnesses = ["agent".to_owned()].into();
        let plan = plan(all, &config, &BTreeMap::new(), &PRIVATE, &harnesses);
        assert!(plan.gets.is_empty());
        plan.left[0].fix.as_ref().expect("a fix").command("web")
    };
    all.sign_ins[0].told.ways[0].exclusive = true;
    let copy = "bcode machine setup web --sign-in agent-key=copy";
    assert_eq!(fix(&all), copy);
    // To sign in there harms nothing, so it comes first.
    all.sign_ins[0].told.sign_in_there = Some("agent login".to_owned());
    assert_eq!(
        fix(&all),
        Fix::There("agent login".to_owned()).command("web")
    );
}

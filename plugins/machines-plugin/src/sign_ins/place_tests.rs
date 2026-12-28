//! Placing, with plugins that are not there and directories as machines.
use super::*;
use crate::{
    config::Settings,
    fleet::Fleet,
    held::Limits,
    providers::{Host, Providers},
    sign_ins::{
        bring::Bringing,
        consent::Word,
        found,
        plan::{Fix, plan},
    },
};
use bcode_machine_models::{
    CredentialsConcern, KindOfMachines,
    agent::{
        self, AgentDescription, AgentProgram, FoundSignIn, FoundSignIns, PackedSettings,
        PackedSignIn, SignInOffer, SignInState, client as agent_api,
    },
    kind,
};
use bcode_plugin_sdk::{ServiceRequest, ServiceResponse};
use bmux_plugin_sdk::{decode_service_message, encode_service_message, service_contract};
use futures_util::future::{BoxFuture, ready};
use std::{collections::BTreeSet, path::Path, sync::Mutex};

pub const SECRET: &str = "a-secret-that-nobody-sees";
const PRIVATE: KindOfMachines = KindOfMachines {
    private: true,
    kept: true,
    against_credentials: None,
};

/// A plugin whose agent reads `~/.agent/key`.
#[derive(Default)]
pub struct Agent {
    place: Option<&'static str>,
    /// Its key can also be used through the broker.
    relays: bool,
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
            "find" => {
                let mut key = told("agent-key", "one");
                if self.relays {
                    let mut relay = key.ways[0].clone();
                    relay.way = SignInWay::Relay;
                    key.ways.push(relay);
                }
                said(&FoundSignIns {
                    sign_ins: vec![key, told("../bad", "x")],
                })
            }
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
        let mut one: BTreeSet<_> = serves(bcode_machine_models::contract::INTERFACE_ID_STR);
        if self.1.plugins["one"].against.is_some() {
            one.insert(kind::INTERFACE_ID_STR.to_owned());
        }
        Providers::new(
            self,
            [
                ("plugin.one".to_owned(), one),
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
        &Limits::open(PRIVATE),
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
        let plan = plan(
            &all,
            &config,
            &BTreeMap::new(),
            &Limits::open(kind.clone()),
            &harnesses,
        );
        (plan.gets.len(), plan.left.len())
    };
    let runner = KindOfMachines {
        private: false,
        kept: false,
        against_credentials: None,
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
    let limits = Limits::open(provider.kind.clone());
    let machine = crate::find::tests::machine("web", "web");
    let config = |text: &str| Settings::of(text).unplaced(None).expect("settings");
    let shared = config(SHARED);
    let home = fleet.home("web");
    let (key, program) = (home.join(".agent/key"), home.join(".agent-installed"));
    let mut record = crate::record::Record::default();
    let not_asked = |_: &[crate::sign_ins::consent::Copy], _: &str| panic!("asked again");

    // No agent is chosen: nothing is needed, and nothing is asked.
    let none = Bringing::settle(provider, &limits, &shared, &mut record, None, not_asked);
    let none = none.await.expect("settled");
    none.bring(provider, &machine, &mut record, false).await;
    assert!(!key.exists() && !program.exists());

    let agents = Some("agent");
    let asked = Bringing::settle(
        provider,
        &limits,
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
    let again = Bringing::settle(provider, &limits, &shared, &mut record, None, not_asked);
    let again = again.await.expect("settled");
    again.bring(provider, &machine, &mut record, true).await;
    assert!(key.exists());
    assert_eq!(std::fs::read_to_string(&program).expect("once"), "x\n");

    // A rule that gives it no more takes it back.
    let rule = config("sign_ins.agent-key.ways = []");
    let gone = Bringing::settle(provider, &limits, &rule, &mut record, None, not_asked);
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
    let limits = Limits::open(provider.kind.clone());
    let machine = crate::find::tests::machine("web", "web");
    let config = Settings::of(SHARED).unplaced(None).expect("settings");
    let mut record = crate::record::Record::default();
    let no = Bringing::settle(
        provider,
        &limits,
        &config,
        &mut record,
        Some("agent"),
        |_, _| Word::No,
    );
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
        let plan = plan(
            all,
            &config,
            &BTreeMap::new(),
            &Limits::open(PRIVATE),
            &harnesses,
        );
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

/// Bring the machine what these settings say, and tell what it has and what was said.
async fn brought(
    fleet: &mut Fleet,
    against: Result<Option<CredentialsConcern>, &'static str>,
    text: &str,
    record: &mut crate::record::Record,
    is_new: bool,
) -> (bool, Option<String>, usize) {
    fleet.fake.against = Some(against);
    let agent = Agent {
        relays: true,
        ..Agent::default()
    };
    let fakes = Both::new(&agent, fleet);
    let providers = fakes.providers();
    let provider = providers.wanted("one").await.expect("provider");
    let settings = Settings::of(text);
    let config = settings.placed(None, "one", false, false).expect("config");
    let limits = Limits::of(&settings, provider).expect("limits");
    let all = |_: &[crate::sign_ins::consent::Copy], _: &str| Word::Once;
    let settled = Bringing::settle(provider, &limits, &config, record, Some("agent"), all);
    let mut settled = settled.await.expect("settled");
    settled.is_new = is_new;
    let machine = crate::find::tests::machine("web", "web");
    settled.bring(provider, &machine, record, true).await;
    let has = fleet.home("web").join(".agent/key").exists();
    (has, settled.told_of_held(), settled.lacks("web").len())
}

fn forbids() -> CredentialsConcern {
    CredentialsConcern {
        why: "Its terms forbid them.".to_owned(),
        link: None,
    }
}

/// What the text tells the user to add to the settings.
fn advice(told: &str) -> String {
    let (_, more) = told.split_once("settings:\n").expect("settings");
    more.replace("plugins.config.\"bcode.machines\".", "")
}

#[tokio::test]
async fn a_copy_stays_here_unless_the_place_names_it() {
    let directory = tempfile::tempdir().expect("directory");
    crate::record::use_directory(directory.path().join("machines"));
    let mut fleet = Fleet::new(["web"]);
    let mut record = crate::record::Record::default();
    let (has, told, _) = brought(&mut fleet, Ok(None), "", &mut record, false).await;
    assert_eq!((has, told), (true, None));

    // Nobody could say: it keeps what it has, and one that is new loses what came with its disk.
    let unsure = || Err("not now");
    let (has, told, lacks) = brought(&mut fleet, unsure(), "", &mut record, false).await;
    let told = told.expect("told");
    assert!(has && told.contains("Key of Agent") && lacks == 0, "{told}");
    let more = advice(&told);
    let (has, told, _) = brought(&mut fleet, unsure(), "", &mut record, true).await;
    assert!(!has && told.is_some());
    let (has, told, _) = brought(&mut fleet, unsure(), &more, &mut record, true).await;
    assert_eq!((has, told), (true, None), "{more}");

    // Something speaks against it: it goes away, whatever other levels or this machine say.
    let general = "sign_ins.agent-key.ways = [\"copy\"]\n";
    let (has, told, lacks) =
        brought(&mut fleet, Ok(Some(forbids())), general, &mut record, false).await;
    let told = told.expect("told");
    assert!(
        !has && told.contains("Its terms forbid them.") && lacks == 0,
        "{told}"
    );
    record.ways = [("agent-key".to_owned(), vec![Way::Copy])].into();
    let (has, told, _) = brought(&mut fleet, Ok(Some(forbids())), "", &mut record, false).await;
    assert!(!has);
    let more = advice(&told.expect("told"));
    let (has, told, _) = brought(&mut fleet, Ok(Some(forbids())), &more, &mut record, false).await;
    assert_eq!((has, told), (true, None), "{more}");

    // None is none, and nothing is said of it.
    record.ways.clear();
    let none = "sign_ins.agent-key.ways = []";
    let gone = brought(&mut fleet, Ok(Some(forbids())), none, &mut record, false).await;
    assert_eq!(gone, (false, None, 0));
}

const COPY_OR_BROKER: &str = "sign_ins.agent-key.ways = [\"copy\", \"relay\"]\n[broker]\n\
     url = \"https://broker.example\"\nowner_device = \"x\"\n\
     credentials = { agent-key = \"team\" }\n";

#[tokio::test]
async fn the_broker_does_not_replace_a_copy_while_nobody_can_say() {
    let directory = tempfile::tempdir().expect("directory");
    crate::record::use_directory(directory.path().join("machines"));
    let mut fleet = Fleet::new(["web"]);
    let mut record = crate::record::Record::default();
    let text = COPY_OR_BROKER;
    assert!(
        brought(&mut fleet, Ok(None), text, &mut record, false)
            .await
            .0
    );
    let before = record.sign_ins.clone();
    let (has, told, _) = brought(&mut fleet, Err("not now"), text, &mut record, false).await;
    assert!(has && told.is_some());
    assert_eq!(record.sign_ins, before);
}

#[tokio::test]
async fn the_broker_is_used_where_a_copy_has_to_stay() {
    let agent = Agent {
        relays: true,
        ..Agent::default()
    };
    let all = found::ask(&agent, &["plugin.agent".to_owned()]).await;
    let mut fleet = Fleet::new(["web"]);
    fleet.fake.against = Some(Ok(Some(forbids())));
    let fakes = Both::new(&agent, &fleet);
    let providers = fakes.providers();
    let provider = providers.wanted("one").await.expect("provider");
    let settings = Settings::of(COPY_OR_BROKER);
    let config = settings.placed(None, "one", false, false).expect("config");
    let limits = Limits::of(&settings, provider).expect("limits");
    let harnesses = ["agent".to_owned()].into();
    let plan = plan(&all, &config, &BTreeMap::new(), &limits, &harnesses);
    assert_eq!(plan.gets[0].way, Way::Relay);
    assert_eq!(plan.held.len(), 1);
}

#[tokio::test]
async fn a_runner_gets_exactly_what_the_rules_say() {
    let directory = tempfile::tempdir().expect("directory");
    crate::record::use_directory(directory.path().join("machines"));
    let mut fleet = Fleet::new(["web"]);
    fleet.fake.access = crate::find::tests::Access::Shared;
    for (text, expected) in [
        ("", false),
        ("sign_ins.agent-key.ways = [\"copy\"]", false),
        ("sign_ins.agent-key.copy_to = [\"kept\"]", false),
        ("sign_ins.agent-key.copy_to = [\"temporary\"]", true),
        ("sign_ins.\"*\".copy_to = [\"private\", \"shared\"]", true),
        (
            "providers.one.sign_ins.agent-key.copy_to = [\"shared\"]",
            true,
        ),
        (
            "providers.two.sign_ins.agent-key.copy_to = [\"shared\"]",
            false,
        ),
        (
            "sign_ins.agent-key = { ways = [], copy_to = [\"shared\"] }",
            false,
        ),
    ] {
        let mut record = crate::record::Record::default();
        let (has, held, _) = brought(&mut fleet, Ok(None), text, &mut record, false).await;
        assert_eq!((has, held), (expected, None), "{text}");
        let _ = std::fs::remove_dir_all(fleet.home("web").join(".agent"));
        let _ = std::fs::remove_dir_all(fleet.home("web").join(".config"));
    }
}

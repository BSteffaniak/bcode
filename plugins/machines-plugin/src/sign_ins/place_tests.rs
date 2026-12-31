//! Placing, with plugins that are not there and directories as machines.
use super::*;
use crate::{
    config::Settings,
    fleet::Fleet,
    held::Limits,
    providers::{Host, Providers},
    sign_ins::{bring::Bringing, consent::Word, found, plan::plan},
};
use bcode_machine_models::{
    CredentialsConcern, KindOfMachines, PlacedFile,
    agent::{
        self, AgentDescription, AgentProgram, FoundSignIn, FoundSignIns, PackedSettings,
        PackedSignIn, SignInOffer, SignInState, client as agent_api,
    },
    agent_check::{self, SignInCheck, SignInChecks},
    agent_share::{self, SignInShare, SignInShares},
    agent_use::{self, SignInUse, SignInUses},
    identity, kind,
};
use bcode_plugin_sdk::{ServiceRequest, ServiceResponse};
use bmux_plugin_sdk::{decode_service_message, encode_service_message, service_contract};
use futures_util::future::{BoxFuture, ready};
use std::{collections::BTreeSet, path::Path, sync::Mutex};

pub const SECRET: &str = "a-secret-that-nobody-sees";
/// The check of an agent whose plugin fails to tell it.
pub const NOT_TOLD: &str = "not told";
/// How an agent places its key whose plugin never answers when it is to write something.
const NEVER: &str = "never";
const PRIVATE: KindOfMachines = KindOfMachines {
    private: true,
    kept: true,
    against_credentials: None,
};

/// A plugin whose agent reads `~/.agent/key`.
#[derive(Default)]
enum Discovery {
    #[default]
    WithMalformedEntry,
    CopyOnly,
}

#[derive(Default)]
pub struct Agent {
    place: Option<&'static str>,
    discovery: Discovery,
    /// Its key can also be used through the broker.
    relays: bool,
    /// Copies of its key end each other.
    is_exclusive: bool,
    /// How its sign-in is here, and whose, unless that is `one`.
    here: Option<(SignInState, &'static str)>,
    /// It cannot be packed.
    has_none: bool,
    /// It has to be made on a machine, by this command, with what tells there whether it is.
    there: Option<(&'static str, Option<&'static str>)>,
    /// Others can use what was made there, which is in this file.
    shares: Option<&'static str>,
    /// Tells there whether that file is what it uses.
    pub in_use: Option<&'static str>,
    directories: Mutex<Vec<String>>,
}

impl Agent {
    /// A well-formed plugin offering a copy, not a remote sign-in command.
    #[must_use]
    pub fn copy_only() -> Self {
        Self {
            discovery: Discovery::CopyOnly,
            ..Self::default()
        }
    }

    /// One whose sign-in is made on a machine by this command.
    pub fn made_there(command: &'static str, check: Option<&'static str>) -> Self {
        Self {
            there: Some((command, check)),
            ..Self::default()
        }
    }

    /// The same, where others can use the file that has it then.
    pub fn shared(command: &'static str, check: &'static str, file: &'static str) -> Self {
        Self {
            shares: Some(file),
            ..Self::made_there(command, Some(check))
        }
    }
}

/// What packs a key that was made on a machine.
fn shared_key(directory: &Path, target: &str, check: &str) -> ServiceResponse {
    let key = std::fs::read_to_string(directory.join("shared")).unwrap_or_default();
    if !key.starts_with(SECRET) {
        return ServiceResponse::error("failed", "that is no key".to_owned());
    }
    let file = PlacedFile {
        name: "shared",
        target,
        identity: None,
    };
    said(&PackedSignIn {
        place: file.place(),
        remove: file.remove(),
        check: Some(check.to_owned()),
        renew_by: None,
    })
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

impl Agent {
    /// What it says of a sign-in that is made on a machine.
    fn told_of_there(&self, interface: &str) -> Option<ServiceResponse> {
        if interface == agent_check::INTERFACE_ID_STR {
            let check = self.there.and_then(|(_, check)| check).expect("a check");
            if check == NOT_TOLD {
                let failed = ServiceResponse::error("failed", "no checks today".to_owned());
                return Some(failed);
            }
            let one = SignInCheck {
                name: "agent-key".to_owned(),
                check: check.to_owned(),
            };
            return Some(said(&SignInChecks { checks: vec![one] }));
        }
        if interface == agent_use::INTERFACE_ID_STR {
            let one = SignInUse {
                name: "agent-key".to_owned(),
                in_file: self.in_use.expect("a script").to_owned(),
            };
            return Some(said(&SignInUses { uses: vec![one] }));
        }
        if interface == agent_share::INTERFACE_ID_STR {
            let one = SignInShare {
                name: "agent-key".to_owned(),
                file: self.shares.expect("a file").to_owned(),
                most: 1000,
                risk: "Nobody knows whether that is allowed".to_owned(),
            };
            return Some(said(&SignInShares { shares: vec![one] }));
        }
        None
    }
}

impl Host for Agent {
    fn invoke(&self, _: String, request: ServiceRequest) -> BoxFuture<'_, ServiceResponse> {
        if let Some(told) = self.told_of_there(&request.interface_id) {
            return Box::pin(ready(told));
        }
        let body = service_contract::decode_for(
            agent::INTERFACE_ID_STR,
            agent::SERVICE_CONTRACT,
            &request.payload,
        )
        .expect("request");
        if self.place == Some(NEVER) && matches!(&*request.operation, "pack" | "settings") {
            return Box::pin(futures_util::future::pending());
        }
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
            "settings" => said(&PackedSettings {
                packed: Some(PackedSignIn {
                    place: "touch ~/.agent-settings".to_owned(),
                    remove: "rm -f ~/.agent-settings".to_owned(),
                    check: None,
                    renew_by: None,
                }),
            }),
            "find" => {
                let (state, whose) = self.here.unwrap_or((SignInState::SignedIn, "one"));
                let mut key = told("agent-key", whose);
                key.state = state;
                key.ways[0].exclusive = self.is_exclusive;
                if self.relays {
                    let mut relay = key.ways[0].clone();
                    relay.way = SignInWay::Relay;
                    key.ways.push(relay);
                }
                if let Some((command, _)) = self.there {
                    key.ways.clear();
                    key.reason = Some("it cannot be moved".to_owned());
                    key.sign_in_there = Some(command.to_owned());
                }
                let mut sign_ins = vec![key];
                if self.there.is_none() && matches!(self.discovery, Discovery::WithMalformedEntry) {
                    sign_ins.push(told("../bad", "x"));
                }
                said(&FoundSignIns { sign_ins })
            }
            "pack" if self.has_none => ServiceResponse::error("failed", "none".to_owned()),
            "pack" => {
                let wanted: agent_api::PackRequest = decode_service_message(body).expect("pack");
                let directory = wanted.request.directory;
                if let (Some(file), Some((_, Some(check)))) = (self.shares, self.there) {
                    return Box::pin(ready(shared_key(Path::new(&directory), file, check)));
                }
                let whose = self.here.map_or("", |(_, whose)| whose);
                let secret = format!("{SECRET}{whose}");
                std::fs::write(Path::new(&directory).join("key"), secret).expect("packed");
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
        if self.1.plugins["one"].address.is_some() {
            one.insert(identity::INTERFACE_ID_STR.to_owned());
        }
        let mut agent = serves(agent::INTERFACE_ID_STR);
        if self.0.there.is_some_and(|(_, check)| check.is_some()) {
            agent.insert(agent_check::INTERFACE_ID_STR.to_owned());
        }
        if self.0.shares.is_some() {
            agent.insert(agent_share::INTERFACE_ID_STR.to_owned());
        }
        if self.0.in_use.is_some() {
            agent.insert(agent_use::INTERFACE_ID_STR.to_owned());
        }
        Providers::new(
            self,
            [
                ("plugin.one".to_owned(), one),
                ("plugin.agent".to_owned(), agent),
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
    place(provider, &machine, &plan.gets[0], || Ok(()))
        .await
        .map(drop)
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
        let own = crate::record::directory();
        assert!(Path::new(directory).starts_with(own), "{directory}");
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
    assert_eq!(check_removed(provider, &machine).await, Ok(()));
    assert!(!key.exists());
}

#[tokio::test]
async fn a_changed_credential_blocks_publication_even_after_another_cleanup() {
    let fleet = Fleet::new(["web"]);
    let agent = Agent::default();
    let both = Both::new(&agent, &fleet);
    let providers = both.providers();
    let provider = providers.wanted("one").await.expect("provider");
    let web = crate::find::tests::machine("web", "web");
    placed(&agent, &fleet).await.expect("placed");
    assert!(check_removed(provider, &web).await.is_err());
    let staged = ".config/bcode/machine/sign-ins/agent-key";
    fleet.write(
        "web",
        &format!("{staged}/remove"),
        "echo changed >\"$SIGN_IN_DIRECTORY/kept\"",
    );
    for _ in 0..2 {
        remove_all(provider, &web).await.expect("cleanup");
        assert!(!fleet.home("web").join(staged).exists());
        let error = check_removed(provider, &web)
            .await
            .expect_err("review required");
        assert!(!error.contains(SECRET));
    }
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
async fn a_plugin_that_never_answers_is_given_up_on_by_name() {
    let agent = Agent {
        place: Some(NEVER),
        ..Agent::default()
    };
    let fleet = Fleet::new(["web"]);
    let late = "its plugin did not finish within 2 seconds";
    let error = placed(&agent, &fleet).await.expect_err("it is late");
    assert_eq!(error, format!("Key of Agent: {late}"));
    let all = found::ask(&agent, &["plugin.agent".to_owned()]).await;
    let settings = all.programs[0].settings(&agent, String::new()).await;
    assert_eq!(settings.expect_err("it is late"), late);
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
    let none = Bringing::settle(provider, &limits, &shared, &mut record, [], not_asked);
    let none = none.await.expect("settled");
    let brought = none.bring(provider, &machine, &mut record, false).await;
    brought.expect("brought");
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
    let brought = asked.bring(provider, &machine, &mut record, false).await;
    brought.expect("brought");
    assert_eq!(std::fs::read_to_string(&key).expect("key"), SECRET);
    assert!(program.exists() && asked.lacks("web").is_empty());

    // The answer and the agent stay with the machine.
    let again = Bringing::settle(provider, &limits, &shared, &mut record, [], not_asked);
    let again = again.await.expect("settled");
    let brought = again.bring(provider, &machine, &mut record, true).await;
    brought.expect("brought");
    assert!(key.exists());
    assert_eq!(std::fs::read_to_string(&program).expect("once"), "x\n");

    // A rule that gives it no more takes it back.
    let rule = config("sign_ins.agent-key.ways = []");
    let gone = Bringing::settle(provider, &limits, &rule, &mut record, [], not_asked);
    let gone = gone.await.expect("settled");
    let brought = gone.bring(provider, &machine, &mut record, false).await;
    brought.expect("brought");
    assert!(!key.exists() && !record.sign_ins.contains_key("agent-key"));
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
    let brought = no.bring(provider, &machine, &mut record, false).await;
    brought.expect("brought");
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
    assert_eq!(fix(&all), "bcode machine sign-in web agent-key");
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
    let brought = settled.bring(provider, &machine, record, true).await;
    brought.expect("brought");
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

/// What the record on the disk says of the key of `web`.
fn noted() -> Option<Placed> {
    let machine = crate::find::tests::machine("web", "web");
    let record = crate::record::load("one", &machine)?;
    record.sign_ins.get("agent-key").cloned()
}

/// The machine `web`, with what this computer noted of it.
struct Web {
    fleet: Fleet,
    agent: Agent,
    /// Whether the plugin of the agent is disabled.
    is_off: bool,
    record: crate::record::Record,
    chosen: Vec<&'static str>,
    /// How the last attempt ended.
    done: Result<(), String>,
    _records: tempfile::TempDir,
}

impl Web {
    fn new() -> Self {
        let directory = tempfile::tempdir().expect("directory");
        crate::record::use_directory(directory.path().join("machines"));
        let mut fleet = Fleet::new(["web"]);
        fleet.fake.against = Some(Ok(None));
        Self {
            fleet,
            agent: Agent::default(),
            is_off: false,
            record: crate::record::Record::default(),
            chosen: vec!["agent"],
            done: Ok(()),
            _records: directory,
        }
    }

    fn key(&self) -> Option<String> {
        std::fs::read_to_string(self.fleet.home("web").join(".agent/key")).ok()
    }

    fn has(&self, file: &str) -> bool {
        self.fleet.home("web").join(file).exists()
    }

    async fn bring(&mut self, text: &str, again: bool) {
        let fakes = Both::new(&self.agent, &self.fleet);
        let mut providers = fakes.providers();
        if self.is_off {
            let serves = [
                bcode_machine_models::contract::INTERFACE_ID_STR.to_owned(),
                kind::INTERFACE_ID_STR.to_owned(),
            ];
            providers = Providers::new(&fakes, [("plugin.one".to_owned(), serves.into())]);
        }
        let provider = providers.wanted("one").await.expect("provider");
        let settings = Settings::of(text);
        let config = settings.placed(None, "one", provider.info.existing, false);
        let config = config.expect("config");
        let limits = Limits::of(&settings, provider).expect("limits");
        let once = |_: &[crate::sign_ins::consent::Copy], _: &str| Word::Once;
        let chosen = self.chosen.iter().copied();
        let settled = Bringing::settle(provider, &limits, &config, &mut self.record, chosen, once);
        let settled = settled.await.expect("settled");
        let machine = crate::find::tests::machine("web", "web");
        let record = &mut self.record;
        self.done = settled.bring(provider, &machine, record, again).await;
    }
}

const NONE: &str = "sign_ins.agent-key.ways = []";

#[tokio::test]
async fn one_that_may_still_be_there_is_known_whatever_failed() {
    let mut web = Web::new();
    web.bring("", false).await;
    assert_eq!(noted().expect("noted").mark, "copy-one-");

    // Nothing was sent, so nothing changed.
    web.agent.here = Some((SignInState::SignedIn, "two"));
    web.agent.has_none = true;
    web.bring("", false).await;
    assert_eq!(web.record.sign_ins["agent-key"].mark, "copy-one-");
    assert!(web.key().is_some());

    // Nobody knows what became of it.
    web.agent.has_none = false;
    web.fleet.write("web", "unreachable", "");
    web.bring("", false).await;
    let now = noted().expect("noted");
    assert_eq!(now.way, Some(Way::Copy));
    assert_eq!(web.record.sign_ins["agent-key"], now);
    std::fs::remove_file(web.fleet.home("web").join("unreachable")).expect("reachable");
    // It is tried again.
    web.bring("", false).await;
    assert_eq!(noted().expect("noted").mark, "copy-two-");
    // It is taken back later, too.
    web.fleet.write("web", "unreachable", "");
    web.agent.here = None;
    web.bring("", false).await;
    std::fs::remove_file(web.fleet.home("web").join("unreachable")).expect("reachable");
    web.bring(NONE, false).await;
    assert_eq!((web.key(), noted()), (None, None));
}

#[tokio::test]
async fn an_interruption_leaves_a_note_of_what_may_be_there() {
    let mut web = Web::new();
    web.agent.place = Some(
        "mkdir -p ~/.agent; cp \"$SIGN_IN_DIRECTORY/key\" ~/.agent/key; touch ~/placed; sleep 2",
    );
    let placed = web.fleet.home("web").join("placed");
    let is_placed = async {
        while !placed.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    };
    tokio::select! {
        () = web.bring("", false) => panic!("it is not done"),
        () = is_placed => {}
    }
    assert_eq!(noted(), Some(Placed::unfinished(Way::Copy)));
    web.agent.place = None;
    let machine = crate::find::tests::machine("web", "web");
    web.record = crate::record::load("one", &machine).expect("record");
    web.bring(NONE, false).await;
    assert_eq!((web.key(), noted()), (None, None));
}

#[tokio::test]
async fn what_the_rules_forbid_is_taken_back_whatever_is_known_here() {
    let mut web = Web::new();
    let forbids = [
        NONE,
        "sign_ins.\"*\".ways = []",
        "sign_ins.agent-key.ways = [\"relay\"]",
        "sign_ins.agent-key.copy_to = [\"temporary\"]",
    ];
    for state in [
        Some(SignInState::Unknown),
        Some(SignInState::Ended),
        Some(SignInState::SignedOut),
        None,
    ] {
        for rule in forbids {
            (web.agent.here, web.is_off) = (None, false);
            web.bring("", false).await;
            assert!(web.key().is_some());
            web.agent.here = state.map(|state| (state, "one"));
            web.is_off = state.is_none();
            // As long as it is allowed and nobody can say more, it stays.
            if state != Some(SignInState::SignedOut) {
                web.bring("", false).await;
                assert!(web.key().is_some(), "{state:?}");
            }
            web.bring(rule, false).await;
            assert_eq!((web.key(), noted()), (None, None), "{state:?} {rule}");
        }
    }
    // The choice for one machine does the same.
    (web.agent.here, web.is_off) = (None, false);
    web.bring("", false).await;
    web.is_off = true;
    web.record.ways = [("agent-key".to_owned(), Vec::new())].into();
    web.bring("", false).await;
    assert_eq!(web.key(), None);
}

#[tokio::test]
async fn a_choice_of_nothing_for_one_machine_goes_over_what_the_settings_name() {
    let mut web = Web::new();
    let named = "sign_ins.agent-key.ways = [\"copy\"]";
    web.bring(named, false).await;
    assert!(web.key().is_some());
    web.record.ways = [("*".to_owned(), Vec::new())].into();
    web.bring(named, false).await;
    assert_eq!(web.key(), None);
    // But not over what the same command names.
    let ways = &mut web.record.ways;
    ways.insert("agent-key".to_owned(), vec![Way::Copy]);
    web.bring(named, false).await;
    assert!(web.key().is_some());
}

#[tokio::test]
async fn another_account_replaces_a_copy_that_renews_itself() {
    let mut web = Web::new();
    web.agent.is_exclusive = true;
    let named = "sign_ins.agent-key.ways = [\"copy\"]";
    web.bring(named, true).await;
    web.fleet.program("web", "some-agents-cli", "#!/bin/sh\n");
    // The agent there renewed it, so that it is newer than the one here.
    let renewed = "a-secret-renewed-there";
    web.fleet.write("web", ".agent/key", renewed);
    for again in [false, true] {
        web.bring(named, again).await;
        assert_eq!(web.key().as_deref(), Some(renewed));
    }
    std::fs::remove_file(web.fleet.home("web").join(".agent/key")).expect("removed");
    web.agent.here = Some((SignInState::SignedIn, "two"));
    web.bring(named, false).await;
    assert_eq!(web.key(), Some(format!("{SECRET}two")));
}

#[tokio::test]
async fn a_computer_that_the_user_had_is_left_as_it_is() {
    let mut web = Web::new();
    web.fleet.fake.access = crate::find::tests::Access::Own;
    web.chosen.clear();
    let general = "agent.harness = \"agent\"\n";
    let own = [".agent-installed", ".agent/key", ".agent-settings"];
    let has = |web: &Web| own.map(|file| web.has(file));
    for again in [true, false] {
        web.bring(general, again).await;
        assert_eq!(has(&web), [false; 3]);
    }
    // One that was chosen for it is installed, and nothing of this computer goes along.
    let chosen = format!("{general}providers.one.agent.harness = \"agent\"\n");
    web.bring(&chosen, false).await;
    assert_eq!(has(&web), [true, false, false]);
    let shares = format!("{general}providers.one.inherit = true\n");
    web.bring(&shares, false).await;
    assert_eq!(has(&web), [true; 3]);
}

#[tokio::test]
async fn what_needs_a_setup_is_told_once() {
    let mut web = Web::new();
    web.agent.relays = true;
    let broker = COPY_OR_BROKER.replace("\"copy\", ", "");
    web.bring(&broker, false).await;
    assert!(web.record.told_to_set_up.contains("agent-key"));
    let before = web.record.clone();
    web.bring(&broker, false).await;
    assert_eq!(web.record, before);
    // The broker gives the same whoever is signed in here.
    web.bring(&broker, true).await;
    assert!(web.record.told_to_set_up.is_empty());
    let before = web.record.clone();
    web.agent.here = Some((SignInState::SignedIn, "two"));
    web.bring(&broker, false).await;
    assert_eq!(web.record, before);
}

#[tokio::test]
async fn the_broker_is_used_without_setup_where_the_machine_has_access_already() {
    let mut web = Web::new();
    web.agent.relays = true;
    let relay = COPY_OR_BROKER.replace("\"copy\", ", "");
    web.bring(&relay, false).await;
    assert_eq!(noted(), None);
    assert!(web.record.told_to_set_up.contains("agent-key"));
    web.record.brokered = Some(["team".to_owned()].into());
    web.bring(&relay, false).await;
    assert_eq!(noted().expect("noted").way, Some(Way::Relay));
    assert!(web.record.told_to_set_up.is_empty());

    // Whoever goes on with it hears of what could not be taken back.
    let remove = ".config/bcode/machine/sign-ins/agent-key/remove";
    web.fleet.write("web", remove, "exit 1\n");
    web.bring(NONE, false).await;
    let error = web.done.clone().expect_err("it is still there");
    assert!(error.contains("agent-key may still be there"), "{error}");
    assert!(noted().is_some());
}

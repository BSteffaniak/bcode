//! The provider with a stand-in for its service.
mod service;

use crate::{
    OraclePlugin,
    oci::{Failure, UNSUPPORTED},
    oracle::Oracle,
    settings::Settings,
};
use bcode_machine_contract_tests::{Given, Lost, Provider, check, check_lost};
use bcode_machine_models::{
    AttemptRequest, AttemptResult, MachineCreateRequest, MachineState, Refused, RoomRequest,
};
use bcode_machine_ssh::Access;
use serde_json::{Value, json};
use service::{Fake, HOME, TENANCY, instance, signed_out};
use std::{
    process::Command,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const RUNS: &str = "ocid1.instance.oc1.eu-frankfurt-1.runs";
const OFF: &str = "ocid1.instance.oc1.eu-frankfurt-1.off";
const NEW: &str = "ocid1.instance.oc1.eu-frankfurt-1.new";

struct Stage {
    oracle: Arc<Oracle>,
    fake: Arc<Fake>,
    directory: tempfile::TempDir,
}

fn program(path: &std::path::Path, script: &str) {
    // Another process writes it, as one that is open for writing cannot run.
    let written = Command::new("sh")
        .args([
            "-c",
            r#"printf '#!/bin/sh\n%s\n' "$1" >"$0" && chmod 755 "$0""#,
        ])
        .args([path.as_os_str(), script.as_ref()])
        .status();
    assert!(written.expect("shell").success());
}

/// An account in which nothing is yet, and an `ssh` that reaches every machine.
fn empty(settings: Settings) -> Stage {
    let directory = tempfile::tempdir().expect("directory");
    let at = |name: &str| directory.path().join(name);
    program(&at("ssh"), r#"echo "$*" >>"$0.args""#);
    program(&at("oci"), "exit 1");
    let config = format!("[DEFAULT]\ntenancy={TENANCY}\nregion=uk-london-1\n");
    std::fs::write(at("config"), config).expect("written");
    let fake = Arc::new(Fake::default());
    let oracle = Oracle {
        program: at("oci"),
        ssh: at("ssh"),
        config_file: at("config"),
        state: at("state"),
        access: Access::new(at("access")),
        pause: Duration::from_millis(5),
        settings: Some(settings),
        service: Some(fake.clone()),
        ..Oracle::default()
    };
    Stage {
        oracle: Arc::new(oracle),
        fake,
        directory,
    }
}

impl Stage {
    fn tags(&self) -> Value {
        let key = self.oracle.access.public_key().expect("key");
        json!({
            "bcode": "machine", "bcode-attempt": "old", "bcode-host-key": key,
            "bcode-key": key[key.len() - 24..],
        })
    }

    /// With machines that Bcode made and one that it did not.
    fn with_machines(self) -> Self {
        let tags = self.tags();
        let mut account = self.fake.account();
        account.add("instances", instance("runs", "RUNNING", 1, &tags));
        account.add("instances", instance("off", "STOPPED", 1, &tags));
        account.add("instances", instance("own", "STOPPED", 1, &json!({})));
        drop(account);
        self
    }

    /// Its machines take nothing of what is free, as a new one of the usual size takes all.
    fn shrink(&self) {
        let mut account = self.fake.account();
        for machine in account.things.get_mut("instances").expect("some") {
            machine["shapeConfig"] = json!({ "ocpus": 0.0, "memoryInGBs": 0.0 });
        }
    }

    fn make(&self) -> Result<AttemptResult, Failure> {
        self.oracle.create_once(&request("a1", None))
    }

    /// Why none was made for certain.
    fn refused(&self) -> (String, String) {
        let refused = self.make().expect("certain").refused.expect("refused");
        (refused.reason, refused.message)
    }

    fn is_network_gone(&self) -> bool {
        let account = self.fake.account();
        let kinds = ["vcns", "subnets", "internetGateways"];
        kinds.iter().all(|kind| account.all(kind).is_empty())
    }

    fn wait_until(&self, what: &str, is_so: impl Fn(&Self) -> bool) {
        let end = Instant::now() + Duration::from_secs(20);
        while !is_so(self) {
            assert!(Instant::now() < end, "{what} never happened");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

fn request(attempt: &str, size: Option<&str>) -> AttemptRequest {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).expect("clock");
    AttemptRequest {
        attempt: attempt.to_owned(),
        create_before: now.as_secs() + 60,
        machine: MachineCreateRequest {
            name: "contract".to_owned(),
            copy_of: None,
            size: size.map(str::to_owned),
            project: None,
            origin: None,
            address: None,
            lifetime_seconds: 60,
        },
        snapshot: None,
    }
}

fn paid() -> Settings {
    Settings {
        paid: true,
        ..Settings::default()
    }
}

fn provider(given: &Stage) -> Provider {
    let plugin = Arc::new(OraclePlugin {
        oracle: given.oracle.clone(),
    });
    Provider::new(&plugin, crate::PLUGIN_MANIFEST)
        .with_offers(&plugin)
        .with_account(&plugin)
        .with_sign_in(&plugin)
        .with_care(&plugin)
        .with_sizes(&plugin)
        .with_room(&plugin)
        .with_attempts(&plugin)
        .with_reclaim(&plugin)
}

const GIVEN: Given<'_> = Given {
    running: RUNS,
    stopped: Some(OFF),
    gone: "ocid1.instance.oc1.eu-frankfurt-1.gone",
    address: None,
};

#[tokio::test]
async fn it_does_what_every_provider_does() {
    let given = empty(paid()).with_machines();
    check(&provider(&given), GIVEN).await;
    // Nothing was done to the machine that Bcode did not make.
    let changes = given.fake.account().changes.clone();
    assert!(!changes.iter().any(|change| change.contains("own")));
}

#[tokio::test]
async fn it_does_so_too_where_only_what_is_free_is_made() {
    let given = empty(Settings::default()).with_machines();
    given.shrink();
    check(&provider(&given), GIVEN).await;
}

#[tokio::test]
async fn a_lost_answer_makes_no_second_machine_and_a_lost_question_none() {
    for lost in [Lost::Answer, Lost::Question] {
        let given = empty(Settings::default());
        given.fake.account().lost = Some(lost);
        check_lost(&provider(&given), GIVEN, lost).await;
        let changes = given.fake.account().changes.clone();
        let asked = changes.iter().filter(|it| *it == "POST instances");
        assert_eq!(asked.count(), 1);
    }
}

#[test]
fn a_new_machine_is_free_and_only_lets_ssh_in() {
    let given = empty(Settings::default());
    let made = given.make().expect("made").made.expect("machine");
    assert_eq!(
        (made.state, made.size.as_deref()),
        (MachineState::Running, Some("default"))
    );
    let account = given.fake.account();
    let machine = &account.all("instances")[0];
    assert_eq!(machine["shape"], "VM.Standard.A1.Flex");
    assert_eq!(machine["sourceDetails"]["bootVolumeSizeInGBs"], 50);
    assert_eq!(machine["sourceDetails"]["imageId"], "image-new");
    let list = &account.all("securityLists")[0]["ingressSecurityRules"];
    let list = list.as_array().expect("rules");
    let tcp: Vec<_> = list.iter().filter(|rule| rule["protocol"] == "6").collect();
    assert_eq!(tcp.len(), 1);
    let ports = &tcp[0]["tcpOptions"]["destinationPortRange"];
    assert_eq!(*ports, json!({ "min": 22, "max": 22 }));
    // The rules were there before anything could be reached.
    let position = |change: &str| {
        let mut changes = account.changes.iter();
        changes.position(|it| it.starts_with(change)).expect(change)
    };
    assert!(position("PUT securityLists") < position("POST subnets"));
    drop(account);
    // It is reached with the key and the host key that were made for it.
    let args = std::fs::read_to_string(given.directory.path().join("ssh.args")).expect("asked");
    for words in [
        "StrictHostKeyChecking=yes",
        "ubuntu@203.0.113.9",
        "-F /dev/null",
    ] {
        assert!(args.contains(words), "{words} in {args}");
    }
    let command = given.oracle.reach(&made.id, false).expect("reached");
    assert!(command.args.iter().any(|word| word.contains(&made.id)));
}

#[test]
fn nothing_is_made_or_started_that_is_not_free_for_certain() {
    let limit = Refused::Limit.id();
    // Something of the user's own, in another compartment.
    let given = empty(Settings::default());
    let mut own = instance("own", "RUNNING", 1, &json!({}));
    own["compartmentId"] = "ocid1.compartment.oc1..other".into();
    let mut account = given.fake.account();
    account.add(
        "compartments",
        json!({ "id": "ocid1.compartment.oc1..other" }),
    );
    account.add("instances", own);
    drop(account);
    assert_eq!(given.refused().0, limit);
    // A small one still is.
    let small = given.oracle.create_once(&request("b1", Some("small")));
    assert!(small.expect("made").made.is_some());

    let given = empty(Settings::default());
    let disk = json!({ "id": "v", "compartmentId": TENANCY, "sizeInGBs": 151 });
    given.fake.account().add("volumes", disk);
    assert_eq!(given.refused().0, limit);

    let given = empty(Settings::default());
    given.fake.account().hours = (1499.9, 0.0);
    assert_eq!(given.refused().0, limit);

    // What cannot be asked is not known.
    for part in [
        "usage",
        "bootVolumes",
        "volumes",
        "GET instances",
        "compartments",
    ] {
        let given = empty(Settings::default());
        given.fake.account().broken = vec![(part.to_owned(), Failure::failed("no"))];
        let (reason, message) = given.refused();
        assert_eq!(reason, "impossible", "{part}");
        assert!(message.contains("not known"), "{message}");
        assert_eq!(given.fake.account().changes, [""; 0], "{part}");
        let nothing = RoomRequest {
            size: None,
            project: None,
            origin: None,
        };
        let room = given.oracle.room(&nothing).expect("room");
        assert!(room.pools.iter().any(|pool| !pool.complete), "{part}");
    }

    let large = empty(Settings::default())
        .oracle
        .create_once(&request("a1", Some("large")));
    let refused = large.expect("certain").refused.expect("refused");
    assert!(refused.message.contains("costs money"));

    let given = empty(Settings::default()).with_machines();
    given
        .fake
        .account()
        .add("instances", instance("more", "RUNNING", 1, &json!({})));
    let failure = given.oracle.start(OFF).expect_err("not free");
    assert_eq!(failure.refused, Some(Refused::Limit));
    assert_eq!(given.fake.account().changes, [""; 0]);
}

#[test]
fn one_that_is_no_longer_free_when_it_is_there_goes_again() {
    let given = empty(Settings::default());
    let other = instance("own", "RUNNING", 1, &json!({}));
    given.fake.account().starts_meanwhile = Some(other);
    assert_eq!(given.refused().0, "limit");
    assert_eq!(given.oracle.list().expect("list").len(), 0);
    given.wait_until("the network going", Stage::is_network_gone);
    // The other one is not touched.
    let account = given.fake.account();
    assert_eq!(
        account
            .all("instances")
            .iter()
            .filter(|one| one["lifecycleState"] == "RUNNING")
            .count(),
        1
    );
}

#[test]
fn a_region_without_a_place_is_asked_in_each_of_its_parts() {
    let given = empty(Settings::default());
    given.fake.account().full = vec!["x:EU-AD-1".to_owned()];
    assert!(given.make().expect("made").made.is_some());
    let tokens: Vec<_> = given.fake.account().tokens.keys().cloned().collect();
    assert_eq!(tokens, ["a1-EU-AD-2"]);

    let given = empty(Settings::default());
    given.fake.account().full = vec!["x:EU-AD-1".to_owned(), "x:EU-AD-2".to_owned()];
    let (reason, message) = given.refused();
    assert_eq!(reason, "full");
    assert!(message.contains("no free place"));
    given.wait_until("the network going", Stage::is_network_gone);
}

#[test]
fn a_network_that_broke_off_is_finished_and_goes_with_the_last_machine() {
    for part in [
        "PUT securityLists",
        "POST internetGateways",
        "PUT routeTables",
        "POST subnets",
    ] {
        let given = empty(Settings::default());
        given.fake.account().broken = vec![
            (part.to_owned(), Failure::failed("no")),
            // So that what is there stays for the next one.
            ("DELETE".to_owned(), Failure::failed("no")),
        ];
        assert_eq!(given.refused().0, "down", "{part}");
        assert!(!given.is_network_gone());
        given.fake.account().broken.clear();
        let made = given.oracle.create_once(&request("b1", Some("small")));
        let made = made.expect("made").made.expect("machine");
        let second = given.oracle.create_once(&request("c1", Some("small")));
        let second = second.expect("made").made.expect("machine");
        assert_eq!(given.fake.account().all("vcns").len(), 1, "{part}");

        given.oracle.delete(&made.id).expect("deleted");
        std::thread::sleep(Duration::from_millis(50));
        assert!(!given.is_network_gone(), "a machine is still there");
        // The last one is not gone at once.
        given.fake.account().lingers = 6;
        given.oracle.delete(&second.id).expect("deleted");
        given.wait_until("the network going", Stage::is_network_gone);
    }
}

#[test]
fn a_list_goes_on_with_removing_the_network() {
    let given = empty(Settings::default());
    let made = given.make().expect("made").made.expect("machine");
    // It was deleted at the service, or this computer was off.
    let mut account = given.fake.account();
    account.things.get_mut("instances").expect("one")[0]["lifecycleState"] = "TERMINATED".into();
    // Another network of the user's stays.
    account.add("vcns", json!({ "id": "own", "compartmentId": TENANCY }));
    drop(account);
    assert!(made.id.starts_with(NEW));
    assert_eq!(given.oracle.list().expect("list").len(), 0);
    given.wait_until("the network going", |given| {
        given.fake.account().all("vcns").len() == 1
    });
    assert_eq!(given.fake.account().all("vcns")[0]["id"], "own");
}

#[test]
fn a_machine_runs_once_it_answers_with_its_own_key() {
    let given = empty(Settings::default());
    let ssh = given.directory.path().join("ssh");
    program(&ssh, "exit 1");
    let made = given.make().expect("made").made.expect("machine");
    assert_eq!(made.state, MachineState::Starting);
    program(&ssh, "echo 'Host key verification failed.' >&2; exit 255");
    let machine = given.oracle.get(&made.id).expect("there");
    assert_eq!(machine.state, MachineState::Starting);
    assert!(machine.detail.expect("detail").contains("nothing connects"));
    program(&ssh, "exit 0");
    let machine = given.oracle.get(&made.id).expect("there");
    assert_eq!(machine.state, MachineState::Running);
    // After it was turned off and on, it is asked again.
    program(&ssh, "exit 1");
    let running = given.oracle.get(&made.id).expect("there").state;
    assert_eq!(running, MachineState::Running);
    given.oracle.stop(&made.id).expect("stopped");
    let machine = given.oracle.start(&made.id).expect("started");
    assert_eq!(machine.state, MachineState::Starting);
}

#[test]
fn a_machine_of_another_computer_or_place_is_told_as_such() {
    let given = empty(Settings::default()).with_machines();
    let machines = given
        .fake
        .account()
        .things
        .get("instances")
        .expect("some")
        .clone();
    let mut account = given.fake.account();
    account.things.insert("instances".to_owned(), machines);
    account.things.get_mut("instances").expect("some")[0]["freeformTags"]["bcode-key"] = "x".into();
    drop(account);
    let machine = given.oracle.get(RUNS).expect("there");
    assert!(
        machine
            .detail
            .expect("detail")
            .contains("only the computer")
    );
    given.oracle.reach(RUNS, false).expect_err("no key");
    // One that Bcode did not make is not there.
    let own = format!("ocid1.instance.oc1.{HOME}.own");
    assert!(given.oracle.get(&own).expect_err("not ours").is_gone());
    given.oracle.delete(&own).expect("nothing to do");
    assert_eq!(given.fake.account().changes, [""; 0]);

    let mut elsewhere = request("a1", None);
    elsewhere.machine.project = Some("uk-london-1-account2".to_owned());
    let refused = given
        .oracle
        .create_once(&elsewhere)
        .expect("certain")
        .refused;
    assert_eq!(refused.expect("refused").reason, "impossible");
    let mut copy = request("a1", None);
    copy.machine.copy_of = Some(RUNS.to_owned());
    assert_eq!(
        given.oracle.create(&copy.machine).expect_err("copy").code,
        UNSUPPORTED
    );
}

#[test]
fn a_sign_in_that_is_missing_or_over_is_told() {
    let given = empty(Settings::default());
    assert_eq!(given.oracle.describe().problem, None);
    given.fake.account().broken = vec![(String::new(), signed_out())];
    assert_eq!(given.refused().0, "impossible");
    let info = given.oracle.describe();
    assert!(info.problem.is_some() && !info.not_set_up);
    assert!(given.oracle.lacks_sign_in());
    let command = given.oracle.sign_in(false).expect("command");
    assert_eq!(command.args[..2], ["setup", "bootstrap"]);
    assert!(!given.oracle.lacks_sign_in());

    std::fs::remove_file(given.directory.path().join("config")).expect("removed");
    let info = given.oracle.describe();
    assert!(info.problem.is_some() && info.not_set_up);
    assert!(given.oracle.lacks_sign_in());
}

#[test]
fn a_price_is_that_of_the_list_unless_there_is_room_for_free() {
    let given = empty(paid());
    let price = |given: &Stage, name: &str| {
        let list = given.oracle.sizes().expect("sizes").sizes;
        let size = list.into_iter().find(|size| size.value == name);
        size.expect("size")
            .price
            .expect("price")
            .at_most
            .expect("bound")
    };
    assert!(price(&given, "default").abs() < 1e-9);
    assert!((price(&given, "large") - 0.078_856).abs() < 1e-5);
    given
        .fake
        .account()
        .add("instances", instance("own", "RUNNING", 1, &json!({})));
    assert!((price(&given, "default") - 0.040_856).abs() < 1e-5);
    // What is not known might cost money.
    let given = empty(paid());
    given.fake.account().broken = vec![("usage".to_owned(), Failure::failed("no"))];
    assert!(price(&given, "default") > 0.04);
    let free = empty(Settings::default()).oracle.sizes().expect("sizes");
    assert_eq!(free.sizes.len(), 2);
    assert!(
        free.sizes
            .iter()
            .all(|size| size.price.as_ref().is_some_and(|it| it.awake.is_empty()))
    );
}

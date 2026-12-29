//! The provider with a stand-in for its service.
mod service;

use crate::{
    OraclePlugin,
    oci::{Failure, UNSUPPORTED},
    oracle::{Oracle, Started},
    settings::Settings,
};
use bcode_machine_contract_tests::{Given, Lost, Provider, check, check_lost};
use bcode_machine_models::{
    AttemptRequest, AttemptResult, MachineCreateRequest, MachineState, Refused, RoomRequest,
};
use bcode_machine_ssh::Access;
use serde_json::{Value, json};
use service::{AWAY, Fake, HOME, TENANCY, instance, signed_out};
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

/// An account in which nothing is yet, which Bcode may use, and an `ssh` that reaches every machine.
fn empty(settings: Settings) -> Stage {
    stage(Settings {
        is_written: true,
        ..settings
    })
}

fn stage(settings: Settings) -> Stage {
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

    /// The same computer and account with other settings.
    fn with(&self, settings: Settings) -> Arc<Oracle> {
        let at = |name: &str| self.directory.path().join(name);
        Arc::new(Oracle {
            program: at("oci"),
            ssh: at("ssh"),
            config_file: at("config"),
            state: at("state"),
            access: Access::new(at("access")),
            pause: Duration::from_millis(5),
            settings: Some(Settings {
                is_written: true,
                ..settings
            }),
            service: Some(self.fake.clone()),
            ..Oracle::default()
        })
    }

    fn allow_all(&self) {
        let mut account = self.fake.account();
        account.broken.clear();
        account.forbidden.clear();
    }

    fn make(&self) -> Result<AttemptResult, Failure> {
        self.oracle.create_once(&request("a1", None))
    }

    /// Why none was made for certain.
    fn refused(&self) -> (String, String) {
        let refused = self.make().expect("certain").refused.expect("refused");
        (refused.reason, refused.message)
    }

    fn is_tidying(&self) -> bool {
        self.oracle
            .is_tidying
            .load(std::sync::atomic::Ordering::Acquire)
    }

    fn is_network_gone(&self) -> bool {
        let account = self.fake.account();
        let kinds = [
            "vcns",
            "subnets",
            "networkSecurityGroups",
            "securityLists",
            "routeTables",
            "internetGateways",
        ];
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
        .with_resize(&plugin)
        .with_room(&plugin)
        .with_attempts(&plugin)
        .with_kind(&plugin)
        .with_start(&plugin)
        .with_reclaim(&plugin)
}

const GIVEN: Given<'_> = Given {
    running: RUNS,
    stopped: Some(OFF),
    gone: "ocid1.instance.oc1.eu-frankfurt-1.gone",
    may_be_hidden: false,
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
        (MachineState::Starting, Some("default"))
    );
    let state = given.oracle.get(&made.id).expect("there").state;
    assert_eq!(state, MachineState::Running);
    let account = given.fake.account();
    let machine = &account.all("instances")[0];
    assert_eq!(machine["shape"], "VM.Standard.A1.Flex");
    assert_eq!(machine["sourceDetails"]["bootVolumeSizeInGBs"], 50);
    assert_eq!(machine["sourceDetails"]["imageId"], "image-new");
    let group = &account.all("networkSecurityGroups")[0];
    assert_eq!(machine["createVnicDetails"]["nsgIds"], json!([group["id"]]));
    let rules = group["rules"].as_array().expect("rules");
    assert_eq!(rules.len(), 1);
    assert_eq!(
        (&rules[0]["protocol"], &rules[0]["source"]),
        (&json!("6"), &json!("0.0.0.0/0"))
    );
    let ports = &rules[0]["tcpOptions"]["destinationPortRange"];
    assert_eq!(*ports, json!({ "min": 22, "max": 22 }));
    // The list that Oracle makes with a network lets more in, so the subnet has another one.
    let lists = &account.all("subnets")[0]["securityListIds"];
    let list = account
        .all("securityLists")
        .iter()
        .find(|list| *lists == json!([list["id"]]));
    let list = list.expect("its own")["ingressSecurityRules"].as_array();
    assert!(
        list.expect("rules")
            .iter()
            .all(|rule| rule["protocol"] == "1")
    );
    // The rules were there before anything could be reached.
    let position = |change: &str| {
        let mut changes = account.changes.iter();
        changes.position(|it| it.starts_with(change)).expect(change)
    };
    assert!(position("POST securityLists") < position("POST subnets"));
    assert!(position("POST networkSecurityGroups/") < position("POST instances"));
    assert!(
        !account
            .changes
            .iter()
            .any(|change| change.starts_with("PUT"))
    );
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
        assert!(room.pools.iter().any(|pool| pool.used.is_none()), "{part}");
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
    assert_eq!(given.oracle.list().expect("list").machines.len(), 0);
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
        "POST securityLists",
        "POST internetGateways",
        "POST routeTables",
        "POST subnets",
        "POST networkSecurityGroups",
        "addSecurityRules",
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
    assert_eq!(given.oracle.list().expect("list").machines.len(), 0);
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
    let state = given.oracle.get(&made.id).expect("there").state;
    assert_eq!(state, MachineState::Starting);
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

    // Whoever wrote settings wants to know, and nobody else.
    std::fs::remove_file(given.directory.path().join("config")).expect("removed");
    let info = given.oracle.describe();
    assert!(info.problem.is_some() && !info.not_set_up);
    assert!(given.oracle.lacks_sign_in());
    let given = stage(Settings::default());
    std::fs::remove_file(given.directory.path().join("config")).expect("removed");
    let info = given.oracle.describe();
    assert!(info.problem.is_some() && info.not_set_up);
}

/// Run the command of a sign-in with this answer to its question. Tells whether it succeeded, and what
/// it said.
fn sign_in(given: &Stage, token: bool, answer: &str) -> (bool, String) {
    let command = given.oracle.sign_in(token).expect("command");
    let mut child = Command::new(command.program)
        .args(command.args)
        .stdin(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("started");
    // One that asks nothing may have ended.
    let _ = std::io::Write::write_all(&mut child.stdin.take().expect("input"), answer.as_bytes());
    let output = child.wait_with_output().expect("ended");
    let said = String::from_utf8(output.stderr).expect("text");
    (output.status.success(), said)
}

#[test]
fn a_sign_in_of_oci_is_only_used_once_the_user_says_so() {
    let given = stage(Settings::default());
    let info = given.oracle.describe();
    // So it is no place for the automatic choice, and naming it signs in.
    assert!(info.not_set_up && given.oracle.lacks_sign_in());
    assert!(
        info.problem
            .expect("told")
            .contains("bcode machine login oracle")
    );
    assert_eq!(given.refused().0, "impossible");
    assert_eq!(
        given.oracle.list().expect_err("not yet").code,
        "oracle_signed_out"
    );
    // One that works is used as it is, without a question, also where nobody can answer.
    given.oracle.sign_in(false).expect("command");
    assert!(given.oracle.lacks_sign_in(), "only its end counts");
    let (done, said) = sign_in(&given, true, "");
    assert!(done && said.is_empty(), "{said}");
    assert!(!given.directory.path().join("oci.args").exists());
    let info = given.oracle.describe();
    assert!(info.problem.is_none() && !info.not_set_up);
    assert!(given.make().expect("made").made.is_some());

    // That was for this account, and not for the next one.
    let config = given.directory.path().join("config");
    let other = "[DEFAULT]\ntenancy=ocid1.tenancy.oc1..employer\nregion=uk-london-1\n";
    std::fs::write(&config, other).expect("written");
    assert!(given.oracle.describe().not_set_up);
}

#[test]
fn a_profile_is_only_replaced_after_a_question() {
    let given = stage(Settings::default());
    program(
        &given.directory.path().join("oci"),
        r#"echo "$*" >"$0.args""#,
    );
    let args = given.directory.path().join("oci.args");
    given.fake.account().broken = vec![(String::new(), signed_out())];
    for answer in ["", "\n", "n\n"] {
        let (done, said) = sign_in(&given, false, answer);
        assert!(
            !done && said.contains("DEFAULT") && said.contains("[y/N]"),
            "{said}"
        );
        assert!(!args.exists() && given.oracle.describe().not_set_up);
    }
    let (done, said) = sign_in(&given, true, "y\n");
    assert!(!done && said.contains("no token"), "{said}");
    assert!(!args.exists());
    // When it cannot be told whether it works, it is left alone.
    given.fake.account().broken = vec![(String::new(), Failure::failed("no answer"))];
    given.oracle.sign_in(false).expect_err("not known");

    given.fake.account().broken = vec![(String::new(), signed_out())];
    assert!(sign_in(&given, false, "y\n").0);
    let ran = std::fs::read_to_string(&args).expect("ran");
    assert!(ran.starts_with("setup bootstrap --profile-name DEFAULT --config-location "));
    given.allow_all();
    assert!(!given.oracle.describe().not_set_up);

    // Nothing is replaced where there is no such profile.
    std::fs::remove_file(&args).expect("removed");
    std::fs::write(given.directory.path().join("config"), "[work]\n").expect("written");
    let (done, said) = sign_in(&given, false, "");
    assert!(done && said.is_empty() && args.exists(), "{said}");
    // A sign-in that broke off allows nothing.
    program(&given.directory.path().join("oci"), "exit 1");
    let _ = std::fs::remove_file(given.directory.path().join("state/consent"));
    assert!(!sign_in(&given, false, "").0);
    assert!(!given.directory.path().join("state/consent").exists());
}

#[test]
fn a_deletion_without_the_right_to_it_is_no_deletion() {
    let given = empty(Settings::default()).with_machines();
    given.fake.account().forbidden = vec!["DELETE instances".to_owned()];
    let failure = given.oracle.delete(RUNS).expect_err("still there");
    assert!(!failure.is_gone() && failure.message.contains("may not delete"));
    assert_eq!(given.oracle.list().expect("list").machines.len(), 2);
    // Nor is one gone that may be listed and not looked at.
    given.fake.account().forbidden = vec![format!("GET instances/{RUNS}")];
    for failure in [
        given.oracle.delete(RUNS).expect_err("hidden"),
        given.oracle.get(RUNS).expect_err("hidden"),
    ] {
        assert!(!failure.is_gone(), "{}", failure.message);
    }
    // Where nothing may be listed either, nobody knows.
    given.fake.account().forbidden = vec!["instances".to_owned()];
    assert!(!given.oracle.delete(RUNS).expect_err("hidden").is_gone());
    // Another action that lacks its right does not say that the machine is gone.
    given.fake.account().forbidden = vec!["POST instances/".to_owned()];
    assert!(!given.oracle.stop(RUNS).expect_err("no right").is_gone());

    given.allow_all();
    given.oracle.delete(RUNS).expect("deleted");
    given.oracle.delete(RUNS).expect("gone already");
    assert!(given.oracle.get(RUNS).expect_err("gone").is_gone());
}

#[test]
fn a_new_machine_that_may_not_be_deleted_again_is_told() {
    let given = empty(Settings::default());
    let mut account = given.fake.account();
    account.starts_meanwhile = Some(instance("own", "RUNNING", 1, &json!({})));
    account.forbidden = vec!["DELETE instances".to_owned()];
    drop(account);
    // It is there, so this is no refusal.
    let failure = given.make().expect_err("still there");
    assert_eq!(failure.refused, None);
    assert!(failure.message.contains("could not be deleted"));
    assert_eq!(given.oracle.list().expect("list").machines.len(), 1);
}

#[test]
fn machines_in_every_region_count() {
    let given = empty(Settings::default());
    let mut away = instance("away", "RUNNING", 1, &json!({}));
    away["region"] = AWAY.into();
    given.fake.account().add("instances", away);
    assert_eq!(given.refused().0, "limit");
    let small = given.oracle.create_once(&request("b1", Some("small")));
    assert!(small.expect("made").made.is_some());

    // A region that cannot be asked may have some.
    let given = empty(Settings::default());
    given.fake.account().is_away_silent = true;
    let (reason, message) = given.refused();
    assert_eq!(reason, "impossible");
    assert!(message.contains("not known"), "{message}");
    assert_eq!(given.fake.account().changes, [""; 0]);
}

#[test]
fn a_new_machine_only_stays_when_all_can_be_counted_again() {
    // Its own disk does not count twice while it is being made.
    let given = empty(Settings::default());
    let disk = |size: u32| json!({ "id": "v", "compartmentId": TENANCY, "sizeInGBs": size });
    given.fake.account().add("volumes", disk(150));
    assert!(given.make().expect("made").made.is_some());

    let given = empty(Settings::default());
    given.fake.account().disk_meanwhile = Some(disk(151));
    assert_eq!(given.refused().0, "limit");
    assert_eq!(given.oracle.list().expect("list").machines.len(), 0);

    let given = empty(Settings::default());
    // One answer that is missing deletes nothing.
    given.fake.account().breaks_meanwhile = Some(("usage".to_owned(), 2));
    let made = given.make().expect("made").made.expect("machine");
    let detail = given.oracle.get(&made.id).expect("there").detail;
    assert_eq!(detail, None);
}

#[test]
fn a_new_machine_that_cannot_be_checked_stays_and_says_so() {
    let given = empty(Settings::default());
    given.fake.account().breaks_meanwhile = Some(("usage".to_owned(), 4));
    let made = given.make().expect("made").made.expect("machine");
    let says = |given: &Stage| given.oracle.get(&made.id).expect("there").detail;
    for detail in [made.detail.clone(), says(&given)] {
        let detail = detail.expect("told");
        assert!(detail.contains("could not be checked"), "{detail}");
        assert!(detail.contains("bcode machine delete oracle/contract"));
    }
    // The next check fails too, and the one after that does not.
    assert_ne!(given.oracle.check().expect("checked").problems, [""; 0]);
    assert!(says(&given).is_some());
    assert_eq!(given.oracle.check().expect("checked").problems, [""; 0]);
    assert_eq!(says(&given), None);

    // Too much of something that may count twice is no reason either, and one count is enough that
    // sees it once.
    let disk = json!({ "id": "v", "compartmentId": TENANCY, "sizeInGBs": 150 });
    for (early, is_told) in [(1, false), (3, true)] {
        let given = empty(Settings::default());
        given.fake.account().add("volumes", disk.clone());
        given.fake.account().unattached = early;
        let made = given.make().expect("made").made.expect("machine");
        let detail = given.oracle.get(&made.id).expect("there").detail;
        assert_eq!(detail.is_some(), is_told, "{early}");
    }
    // Too much in only some of the counts, while others fail.
    let given = empty(Settings::default());
    let mut account = given.fake.account();
    account.starts_meanwhile = Some(instance("own", "RUNNING", 1, &json!({})));
    account.breaks_meanwhile = Some(("usage".to_owned(), 1));
    drop(account);
    assert!(given.make().expect("made").made.is_some());
    // A check tells that it is too much.
    let problems = given.oracle.check().expect("checked").problems;
    assert!(problems[0].contains("not all is free"), "{problems:?}");
}

#[test]
fn a_machine_that_is_there_starts_without_usage_data_when_the_user_agrees() {
    let given = empty(Settings::default()).with_machines();
    given.fake.account().broken = vec![("usage".to_owned(), Failure::failed("no"))];
    let Started::Asks { why, .. } = given.oracle.start_after(OFF, false).expect("asked") else {
        panic!("started without a word");
    };
    assert!(
        why.contains("might cost money") && why.contains("0.019 USD"),
        "{why}"
    );
    // An older Bcode and a machine that is brought back cannot ask.
    for failure in [
        given.oracle.start(OFF).expect_err("refused"),
        given.oracle.recover(OFF).expect_err("refused"),
    ] {
        let command = "`bcode machine start oracle/off --yes`";
        assert!(failure.message.contains(command), "{}", failure.message);
    }
    assert_eq!(given.fake.account().changes, [""; 0]);
    let started = given.oracle.start_after(OFF, true).expect("started");
    assert!(matches!(started, Started::On(_)));

    // What is too much for certain is not started, whoever agrees.
    let given = empty(Settings::default()).with_machines();
    let mut account = given.fake.account();
    account.add("instances", instance("more", "RUNNING", 1, &json!({})));
    account.broken = vec![("usage".to_owned(), Failure::failed("no"))];
    drop(account);
    let failure = given.oracle.start_after(OFF, true).err().expect("refused");
    assert_eq!(failure.refused, Some(Refused::Limit));
}

#[test]
fn another_size_is_free_as_well_or_is_not_taken() {
    let given = empty(Settings::default()).with_machines();
    let told = given.oracle.sizes_for(OFF).expect("told");
    assert_eq!(told.now.as_deref(), Some("small"));
    assert_eq!(told.sizes, ["default"]);
    assert!(told.why.is_some_and(|why| why.contains("paid = true")));
    // One processor of the two runs already.
    let refused = given.oracle.start_sized(OFF, "default", true);
    assert_eq!(
        refused.err().expect("refused").refused,
        Some(Refused::Limit)
    );
    assert_eq!(given.fake.account().changes, [""; 0]);

    // When only the last step fails, it starts later, with everything on its disk.
    let given = empty(paid()).with_machines();
    given.fake.account().broken = vec![("START".to_owned(), Failure::failed("no room"))];
    let failed = given.oracle.start_sized(OFF, "default", false);
    assert!(failed.is_err());
    given.allow_all();
    let machine = given.oracle.start(OFF).expect("started");
    assert_eq!(machine.size.as_deref(), Some("default"));
}

#[test]
fn tidying_stops_where_it_cannot_look_and_says_why() {
    for part in [
        "GET natGateways",
        "GET privateIps",
        "GET compartments",
        "DELETE subnets",
    ] {
        let given = empty(Settings::default());
        let made = given.make().expect("made").made.expect("machine");
        given.fake.account().forbidden = vec![part.to_owned()];
        given.oracle.delete(&made.id).expect("deleted");
        given.wait_until("an end of tidying", |given| !given.is_tidying());
        assert!(!given.is_network_gone(), "{part}");
        // An empty list tries once more, and leaves it at that.
        assert_eq!(given.oracle.list().expect("list").machines.len(), 0);
        given.wait_until("an end of tidying", |given| !given.is_tidying());
        given.fake.account().forbidden.clear();
        let problems = given.oracle.check().expect("checked").problems;
        assert!(problems[0].contains("the network of the machines is still there"));
        given.oracle.list().expect("list");
        given.wait_until("the network going", Stage::is_network_gone);
        given.wait_until("an end of tidying", |given| !given.is_tidying());
        assert_eq!(given.oracle.check().expect("checked").problems, [""; 0]);
    }
}

#[test]
fn the_network_stays_while_anything_else_is_in_it() {
    let other = "ocid1.compartment.oc1..other";
    let kinds = [
        "instances",
        "subnets",
        "natGateways",
        "securityLists",
        "networkSecurityGroups",
        "subnets elsewhere",
    ];
    for kind in kinds {
        let given = empty(Settings::default());
        let made = given.make().expect("made").made.expect("machine");
        let mut account = given.fake.account();
        let network = account.all("vcns")[0]["id"].clone();
        let mut own = json!({ "id": "own", "compartmentId": TENANCY, "vcnId": network });
        if kind == "instances" {
            own = instance("own", "STOPPED", 1, &json!({}));
            own["createVnicDetails"]["subnetId"] = account.all("subnets")[0]["id"].clone();
        } else if kind == "subnets elsewhere" {
            own["compartmentId"] = other.into();
            account.add("compartments", json!({ "id": other }));
        }
        account.add(kind.split(' ').next().expect("kind"), own.clone());
        drop(account);
        given.oracle.delete(&made.id).expect("deleted");
        given.wait_until("an end of tidying", |given| !given.is_tidying());
        let changes = given.fake.account().changes.clone();
        let deleted = changes.iter().filter(|it| it.starts_with("DELETE"));
        assert_eq!(deleted.count(), 1, "{kind}: only the machine goes");

        // Once it is out, the next list goes on.
        let mut account = given.fake.account();
        for things in account.things.values_mut() {
            things.retain(|one| one["id"] != own["id"]);
        }
        drop(account);
        given.oracle.list().expect("list");
        given.wait_until("the network going", Stage::is_network_gone);
    }
}

#[test]
fn what_the_user_added_to_the_network_stays_and_nothing_comes_twice() {
    let given = empty(Settings::default());
    let small = |attempt| {
        let made = given.oracle.create_once(&request(attempt, Some("small")));
        assert!(made.expect("made").made.is_some());
    };
    small("a1");
    let rule = json!({ "direction": "INGRESS", "protocol": "6", "source": "10.0.0.0/8" });
    let mut account = given.fake.account();
    for (kind, rules) in [
        ("securityLists", "ingressSecurityRules"),
        ("routeTables", "routeRules"),
        ("networkSecurityGroups", "rules"),
    ] {
        for thing in account.things.get_mut(kind).expect("made") {
            let rules = thing[rules].as_array_mut();
            if let Some(rules) = rules {
                rules.push(rule.clone());
            }
        }
    }
    let parts = |account: &service::Account| {
        let mut all = account.things.clone();
        all.remove("instances");
        all.remove("bootVolumes");
        all
    };
    let before = parts(&account);
    drop(account);
    small("b1");
    assert_eq!(parts(&given.fake.account()), before);
}

#[test]
fn another_ssh_from_changes_nothing_for_machines_that_are_there() {
    let given = empty(Settings {
        ssh_from: vec!["203.0.113.7/32".to_owned()],
        ..Settings::default()
    });
    let small = |oracle: &Arc<Oracle>, attempt| {
        let made = oracle.create_once(&request(attempt, Some("small")));
        made.expect("made").made.expect("machine").id
    };
    let lets_in = |id: &str| {
        let things = given.fake.account().things.clone();
        let machine = things["instances"].iter().find(|one| one["id"] == id);
        let groups = &machine.expect("there")["createVnicDetails"]["nsgIds"];
        let mut all = things["networkSecurityGroups"].iter();
        let group = all.find(|group| *groups == json!([group["id"]]));
        let rules = group.expect("group")["rules"].as_array().expect("rules");
        rules
            .iter()
            .map(|rule| rule["source"].to_string())
            .collect::<Vec<_>>()
    };
    let first = small(&given.oracle, "a1");
    let open = given.with(Settings::default());
    let second = small(&open, "b1");
    assert_eq!(lets_in(&first), [r#""203.0.113.7/32""#]);
    assert_eq!(lets_in(&second), [r#""0.0.0.0/0""#]);
    given.oracle.delete(&first).expect("deleted");
    given.oracle.delete(&second).expect("deleted");
    given.wait_until("the network going", Stage::is_network_gone);
}

#[test]
fn machines_that_other_settings_hide_are_told() {
    let given = empty(Settings::default());
    let made = given.make().expect("made").made.expect("machine");
    assert_eq!(given.oracle.list().expect("list").problems, [""; 0]);
    let other = given.with(Settings {
        compartment: Some("ocid1.compartment.oc1..other".to_owned()),
        ..Settings::default()
    });
    let list = other.list().expect("list");
    assert_eq!(list.machines.len(), 0);
    assert!(
        list.problems[0].contains("1 machine is not shown"),
        "{:?}",
        list.problems
    );
    // It is not gone, and it is not deleted from there.
    for failure in [
        other.get(&made.id).expect_err("elsewhere"),
        other.delete(&made.id).expect_err("elsewhere"),
    ] {
        assert!(!failure.is_gone() && failure.message.contains("another account"));
    }
    // With the first settings again, it is there, and once deleted nobody misses it.
    given.oracle.delete(&made.id).expect("deleted");
    assert_eq!(other.list().expect("list").problems, [""; 0]);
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

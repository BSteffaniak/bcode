//! Commands that change several machines.
use super::*;
use crate::{
    find::tests::Fakes,
    fleet::{Fleet, finished, git, limited, session, working},
};

pub(super) async fn does(fakes: &Fakes, words: &[&str]) -> Result<(), String> {
    does_with(&Settings::default(), fakes, words).await
}

pub(super) async fn does_with(
    settings: &Settings,
    fakes: &Fakes,
    words: &[&str],
) -> Result<(), String> {
    let words = std::iter::once("machine").chain(words.iter().copied());
    let command = Cli::try_parse_from(words).expect("command").command;
    let client = BcodeClient::default_endpoint_without_runtime_context();
    run_with(&client, &fakes.providers(), settings, command).await
}

#[tokio::test(flavor = "multi_thread")]
async fn several_machines_are_extended_stopped_and_started_at_once() {
    let mut fleet = Fleet::new(["bm1", "bm2", "bm3", "web"]);
    fleet.fake.machines[2].state = MachineState::Stopped;
    let fakes = fleet.fakes();
    assert_eq!(
        does(&fakes, &["extend", "bm*", "--hours", "4"]).await,
        Ok(())
    );
    assert_eq!(fakes.changes(), ["extend bm1 14400", "extend bm2 14400"]);
    assert_eq!(does(&fakes, &["stop", "bm1", "web"]).await, Ok(()));
    assert_eq!(fakes.changes(), ["stop bm1", "stop web"]);
    assert_eq!(
        does(&fakes, &["start", "--all", "--hours", "1"]).await,
        Ok(())
    );
    assert_eq!(
        fakes.changes(),
        ["start bm1 3600", "start bm3 3600", "start web 3600"]
    );
    // Nothing is left to do.
    assert!(does(&fakes, &["start", "--all"]).await.is_err());
    assert!(does(&fakes, &["stop", "bm1", "bm9"]).await.is_err());
    assert_eq!(fakes.changes(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_runs_on_several_machines_and_fails_when_one_does() {
    let fleet = Fleet::new(["bm1", "bm2"]);
    let fakes = fleet.fakes();
    let note = "echo hi | tee -a ran";
    assert_eq!(does(&fakes, &["run", "bm*", note]).await, Ok(()));
    assert_eq!(
        does(&fakes, &["run", "--all", "--", "sh", "-c", note]).await,
        Ok(())
    );
    for name in ["bm1", "bm2"] {
        let ran = std::fs::read_to_string(fleet.home(name).join("ran")).expect("ran");
        assert_eq!(ran, "hi\nhi\n");
    }
    fleet.write("bm1", "no", "");
    let error = does(&fakes, &["run", "bm1,bm2", "test ! -e no"]).await;
    assert_eq!(error, Err("it failed on 1 of 2 machines".to_owned()));
}

#[tokio::test(flavor = "multi_thread")]
async fn what_would_be_lost_is_asked_about_first() {
    let fleet = Fleet::new(["bm1", "bm2", "web"]);
    fleet.agents("bm1", &[working("Tabs")]);
    fleet.agents("bm2", &[finished("Docs")]);
    let checkout = fleet.home("web").join("site");
    std::fs::create_dir_all(&checkout).expect("directory");
    git(&checkout, &["init", "-q", "-b", "tabs"]);
    std::fs::write(checkout.join("new"), "").expect("file");
    let fakes = fleet.fakes();

    // There is no terminal here, so that a question is an error.
    let error = does(&fakes, &["stop", "--all"]).await.expect_err("asks");
    assert!(
        error.contains("bm1 loses:\n  session “Tabs” is still working"),
        "{error}"
    );
    assert!(
        error.contains("web loses:\n  ~/site on tabs: 1 uncommitted file"),
        "{error}"
    );
    assert!(error.contains("Nothing is lost on bm2.\n"), "{error}");
    assert!(
        !error.contains("bm2 loses") && error.contains("--yes"),
        "{error}"
    );
    assert!(does(&fakes, &["delete", "bm2"]).await.is_err());
    assert!(does(&fakes, &["delete", "bm*"]).await.is_err());
    assert_eq!(fakes.changes(), Vec::<String>::new());

    // Nothing is lost by stopping this one.
    assert_eq!(does(&fakes, &["stop", "bm2"]).await, Ok(()));
    assert_eq!(does(&fakes, &["stop", "--all", "--yes"]).await, Ok(()));
    assert_eq!(fakes.changes(), ["stop bm2", "stop bm1", "stop web"]);
    assert_eq!(does(&fakes, &["delete", "bm*", "--yes"]).await, Ok(()));
    // As it was called before.
    assert_eq!(does(&fakes, &["delete", "web", "--discard"]).await, Ok(()));
    assert_eq!(fakes.changes(), ["delete bm1", "delete bm2", "delete web"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_that_may_go_on_is_not_stopped_without_a_question() {
    use bcode_session_models::SessionActivityState::Unknown;
    let fleet = Fleet::new(["ended", "goes-on", "hidden", "mute"]);
    fleet.agents("ended", &[limited("Docs", false)]);
    fleet.agents("goes-on", &[limited("Tabs", true)]);
    fleet.agents("hidden", &[session("Tests", &[Unknown], None, 1)]);
    fleet.program("mute", "bcode", "#!/bin/sh\nexit 2\n");
    let fakes = fleet.fakes();
    for (name, lost) in [
        ("goes-on", "waits for a usage limit to end"),
        ("hidden", "may still be working"),
        ("mute", "does not tell what all of its agents do"),
    ] {
        let error = does(&fakes, &["stop", name]).await.expect_err("asks");
        assert!(error.contains(lost), "{error}");
    }
    assert_eq!(fakes.changes(), Vec::<String>::new());
    assert_eq!(does(&fakes, &["stop", "ended"]).await, Ok(()));
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_command_that_names_a_sleeping_machine_wakes_it() {
    let mut fleet = Fleet::new(["awake", "naps", "off"]);
    fleet.fake.machines[1].state = MachineState::Stopped;
    fleet.fake.machines[2].state = MachineState::Stopped;
    fleet.fake.asleep = vec!["naps"];
    let fakes = fleet.fakes();
    let ran = |name: &str| fleet.home(name).join("ran").exists();
    let note = "touch ran";
    for words in [
        &["run", "--all", note][..],
        &["run", "*", note],
        &["send", "--all", "Go on"],
        &["sync", "--all"],
        &["status"],
        &["status", "naps"],
        &["sessions"],
        &["list"],
        &["answer"],
        &["stop", "nap*"],
    ] {
        fakes.asked();
        // Some have nothing to do, which is an error.
        let _ = does(&fakes, words).await;
        assert!(!ran("naps") && !ran("off"), "{words:?}");
        let reached = fakes.asked();
        let reached = reached.iter().filter(|it| it.ends_with(" reach")).count();
        assert!(reached <= 1, "{words:?}: {reached}");
        assert_eq!(fakes.changes(), Vec::<String>::new(), "{words:?}");
    }
    assert!(ran("awake"));
    assert_eq!(does(&fakes, &["run", "naps", note]).await, Ok(()));
    assert!(ran("naps"));
    assert!(does(&fakes, &["run", "off", note]).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_one_that_is_off_tells_what_was_last_known() {
    let mut fleet = Fleet::new(["seen-once", "never-seen"]);
    let checkout = fleet.home("seen-once").join("site");
    std::fs::create_dir_all(&checkout).expect("directory");
    git(&checkout, &["init", "-q", "-b", "tabs"]);
    std::fs::write(checkout.join("new"), "").expect("file");
    assert_eq!(does(&fleet.fakes(), &["status", "seen-once"]).await, Ok(()));
    for machine in &mut fleet.fake.machines {
        machine.state = MachineState::Stopped;
    }
    let fakes = fleet.fakes();
    for (name, told) in [
        ("seen-once", "~/site on tabs: 1 uncommitted file"),
        ("never-seen", "nothing is known of it (it is stopped)"),
    ] {
        let error = does(&fakes, &["delete", name]).await.expect_err("asks");
        assert!(error.contains(told), "{error}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn stopping_a_machine_that_is_off_for_a_usage_limit_keeps_it_off() {
    let mut fleet = Fleet::new(["bm1"]);
    fleet.fake.machines[0].state = MachineState::Stopped;
    let fakes = fleet.fakes();
    let machine = &fleet.fake.machines[0];
    let rests = Record {
        resting: Some(rest::Resting {
            until: now() + 60 * 60,
            ..rest::Resting::default()
        }),
        may_rest_until: Some(now() + 60 * 60),
        ..Record::default()
    };
    record::save(fakes.providers().all().await[0], machine, &rests).expect("saved");
    assert_eq!(does(&fakes, &["stop", "bm1"]).await, Ok(()));
    assert_eq!(fakes.changes(), Vec::<String>::new());
    let record = record::load("one", machine).expect("record");
    assert_eq!((record.resting, record.may_rest_until), (None, None));
}

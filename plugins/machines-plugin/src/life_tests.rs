//! Commands for what only some providers can do.
use super::{
    access_tests::IDENTIFIES,
    several_tests::{does, does_with},
    *,
};
use crate::{
    find::tests::{Fake, Fakes, machine},
    fleet::{Fleet, working},
};
use bcode_machine_models::{Ability, MachineAction, MachineChoice, MachineParameter};

async fn error(fakes: &Fakes, words: &[&str]) -> String {
    let error = does(fakes, words).await.expect_err("refused");
    assert_eq!(fakes.changes(), Vec::<String>::new(), "{error}");
    error
}

/// A provider that can do everything, with these machines.
fn able<'n>(names: impl IntoIterator<Item = &'n str>) -> Fleet {
    let mut fleet = Fleet::new(names);
    fleet.fake = fleet.fake.offering(&Ability::ALL);
    fleet
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_of_the_first_contract_goes_on_working_and_says_what_it_cannot() {
    let fleet = Fleet::new(["old"]);
    let fakes = fleet.fakes();
    assert_eq!(does(&fakes, &["providers"]).await, Ok(()));
    assert_eq!(does(&fakes, &["list"]).await, Ok(()));
    assert_eq!(
        does(&fakes, &["extend", "old", "--hours", "1"]).await,
        Ok(())
    );
    assert_eq!(does(&fakes, &["stop", "old"]).await, Ok(()));
    assert_eq!(fakes.changes(), ["extend old 3600", "stop old"]);
    for words in [
        &["recover", "old", "--yes"][..],
        &["rename", "old", "new"],
        &["snapshot", "save", "old"],
        &["login", "one"],
        &["logout", "one", "--yes"],
        &["logs", "old"],
        &["usage", "old"],
    ] {
        let error = error(&fakes, words).await;
        assert!(error.contains("does not offer"), "{words:?}: {error}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn declared_limits_and_reasons_are_told_before_the_provider_is_asked() {
    let mut fleet = able(["web"]);
    let extend = fleet.fake.told(Ability::Extend);
    extend.longest_seconds = Some(6 * 3600);
    extend.limit = Some("its time is short".to_owned());
    fleet.fake.told(Ability::Stop).missing = Some("it only ends".to_owned());
    fleet.fake.told(Ability::Snapshots).missing = Some("disks go with it".to_owned());
    let fakes = fleet.fakes();
    // The reasons of one machine are printed beside its name.
    error(&fakes, &["extend", "web", "--hours", "7"]).await;
    error(&fakes, &["stop", "web"]).await;
    let refused = error(&fakes, &["snapshot", "save", "web"]).await;
    assert!(refused.contains("disks go with it"), "{refused}");
    assert_eq!(
        does(&fakes, &["extend", "web", "--hours", "6"]).await,
        Ok(())
    );
    assert_eq!(fakes.changes(), ["extend web 21600"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn bringing_a_machine_back_asks_only_when_something_is_lost() {
    let mut fleet = able(["busy", "idle"]);
    fleet.agents("busy", &[working("Tabs")]);
    let refused = error(&fleet.fakes(), &["recover", "busy"]).await;
    assert!(
        refused.contains("“Tabs”") && refused.contains("--yes"),
        "{refused}"
    );
    let fakes = fleet.fakes();
    assert_eq!(does(&fakes, &["recover", "idle"]).await, Ok(()));
    assert_eq!(does(&fakes, &["recover", "busy", "--yes"]).await, Ok(()));
    assert_eq!(fakes.changes(), ["recover idle", "recover busy"]);
    let off = fleet.fakes();
    off.set("busy", MachineState::Stopped);
    let refused = error(&off, &["recover", "busy"]).await;
    assert!(refused.contains("bcode machine start busy"), "{refused}");
    // What only the provider knows of counts as well.
    fleet.fake.told(Ability::Recover).loses = Some("what was in memory".to_owned());
    let refused = error(&fleet.fakes(), &["recover", "idle"]).await;
    assert!(refused.contains("what was in memory"), "{refused}");
}

#[tokio::test(flavor = "multi_thread")]
async fn only_those_that_do_not_answer_are_brought_back_together() {
    let mut fleet = able(["well", "silent", "broken", "off"]);
    fleet.write("silent", "unreachable", "");
    fleet.fake.machines[2].state = MachineState::Failed;
    fleet.fake.machines[3].state = MachineState::Stopped;
    let fakes = fleet.fakes();
    assert_eq!(does(&fakes, &["recover", "--all", "--yes"]).await, Ok(()));
    let mut changes = fakes.changes();
    changes.sort();
    assert_eq!(changes, ["recover broken", "recover silent"]);
    let healthy = error(&fakes, &["recover", "w*", "--yes"]).await;
    assert!(healthy.contains("every machine answers"), "{healthy}");
    // The user knows best about one that they name.
    assert_eq!(does(&fakes, &["recover", "well"]).await, Ok(()));
    assert_eq!(fakes.changes(), ["recover well"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn whatever_a_provider_says_is_lost_is_asked_about_first() {
    let commands: [(Ability, &[&str]); 11] = [
        (Ability::Extend, &["extend", "web", "--hours", "1"]),
        (Ability::Start, &["start", "off", "--hours", "1"]),
        (Ability::Stop, &["stop", "web"]),
        (Ability::Rename, &["rename", "web", "new"]),
        (Ability::Recover, &["recover", "web"]),
        (Ability::Create, &["create", "new", "--no-setup"]),
        (
            Ability::Copy,
            &["create", "new", "--no-setup", "--copy-of", "off"],
        ),
        (
            Ability::Snapshots,
            &["create", "new", "--no-setup", "--snapshot", "base"],
        ),
        (Ability::Snapshots, &["snapshot", "save", "web", "new"]),
        (Ability::Snapshots, &["snapshot", "delete", "base"]),
        (Ability::SignOut, &["logout", "one"]),
    ];
    for (ability, words) in commands {
        let mut fleet = able(["web", "off"]);
        fleet.fake.machines[1].state = MachineState::Stopped;
        fleet.fake.told(ability).loses = Some("the paint on it".to_owned());
        let fakes = fleet.fakes();
        let refused = error(&fakes, words).await;
        assert!(
            refused.contains("the paint on it") && refused.contains("--yes"),
            "{words:?}: {refused}"
        );
        // That is all that was in the way.
        let agreed = [words, &["--yes"]].concat();
        assert_eq!(does(&fakes, &agreed).await, Ok(()), "{words:?}");
        assert_eq!(fakes.changes().len(), 1, "{words:?}");
    }
    let mut fleet = able(["web"]);
    fleet.fake.told(Ability::SignIn).loses = Some("the paint on it".to_owned());
    let refused = error(&fleet.fakes(), &["login", "one"]).await;
    assert!(refused.contains("the paint on it"), "{refused}");
    // A command that forgot to ask does nothing.
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let provider = providers.named("one").await.expect("provider");
    let forgot = provider.sign_in(false).await.expect_err("not asked");
    assert!(forgot.contains("nobody was asked"), "{forgot}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_that_the_user_has_to_agree_to_waits_for_that() {
    let mut fleet = able(["web", "off"]);
    fleet.fake.machines[1].state = MachineState::Stopped;
    fleet.fake.asks_first = Some("it might cost money");
    let mut fakes = fleet.fakes();
    for somebody in [false, true] {
        // Even where somebody could answer, nothing starts without an answer.
        fakes.somebody = somebody;
        error(&fakes, &["start", "off"]).await;
        assert_eq!(fakes.changes(), Vec::<String>::new());
    }
    fakes.somebody = false;
    let providers = fakes.providers();
    let provider = providers.named("one").await.expect("provider");
    let off = provider.get("off").await.expect("machine");
    let refused = turn_on(provider, &off, 60, false).await.expect_err("asks");
    assert!(
        refused.contains("it might cost money")
            && refused.contains("`bcode machine start one/off --yes`"),
        "{refused}"
    );
    let words = ["start", "off", "--hours", "1", "--yes"];
    assert_eq!(does(&fakes, &words).await, Ok(()));
    assert_eq!(fakes.changes(), ["start off 3600"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_provider_that_cannot_say_what_it_can_do_changes_nothing() {
    let mut fleet = Fleet::new(["web", "off"]);
    fleet.fake.machines[1].state = MachineState::Stopped;
    fleet.fake.undeclared = true;
    let fakes = fleet.fakes();
    for words in [
        &["create", "new", "--no-setup"][..],
        &["rename", "web", "new"],
        &["snapshot", "save", "web"],
        &["logout", "one", "--yes"],
    ] {
        let refused = error(&fakes, words).await;
        let why = "did not tell what it can do (it lost its list)";
        assert!(refused.contains(why), "{words:?}: {refused}");
    }
    // The reasons of these are printed beside the machine's name.
    for words in [
        &["extend", "web", "--hours", "1"][..],
        &["start", "off", "--yes"],
        &["recover", "web", "--yes"],
    ] {
        error(&fakes, words).await;
    }
    // Looking and ending go on, as a machine costs money. Nobody knows what stopping loses.
    assert_eq!(does(&fakes, &["list"]).await, Ok(()));
    let refused = error(&fakes, &["stop", "web"]).await;
    assert!(
        refused.contains("which nobody knows") && refused.contains("it lost its list"),
        "{refused}"
    );
    assert_eq!(does(&fakes, &["stop", "web", "--yes"]).await, Ok(()));
    assert_eq!(does(&fakes, &["delete", "web", "--yes"]).await, Ok(()));
    assert_eq!(fakes.changes(), ["stop web", "delete web"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_is_not_given_up_for_one_that_its_provider_would_refuse() {
    // Somebody looks at its newest session.
    let session = SessionId::new();
    let fleet = |id: &str| {
        let fleet = able([id]);
        fleet.program(id, "ps", &crate::fleet::ps("echo 'pts/0 bcode'"));
        let sessions = format!(r#"{{"id":"{session}","parent_id":null,"updated_at_ms":1}}"#);
        fleet.write(id, "sessions", &format!("{sessions}\n"));
        fleet
    };
    let remember = |id: &str, hours: Option<f64>| {
        let work = Work {
            provider: "one".to_owned(),
            machine: id.to_owned(),
            name: id.to_owned(),
            ..Work::default()
        };
        let record = Record {
            work: Some(work.clone()),
            moves_on: true,
            hours,
            ..Record::default()
        };
        record::save_for(&work, &record).expect("saved");
    };
    // The new machine is asked for first, and the background finds out that there can be none.
    let refused = async |settings: &str, fakes: &Fakes, id: &str| {
        let settings = Settings::of(settings);
        for words in [&["hand-over", "one", id][..], &["settle"]] {
            assert_eq!(does_with(&settings, fakes, words).await, Ok(()));
        }
        let refused = does_with(&settings, fakes, &["hand-over", "one", id]).await;
        refused.expect_err("refused")
    };
    let is_moving = |id: &str| {
        let record = record::load("one", &machine(id, id)).expect("record");
        record.moving.is_some()
    };

    let mut silent = fleet("over-silent");
    silent.fake.undeclared = true;
    remember("over-silent", None);
    let why = refused("", &silent.fakes(), "over-silent").await;
    assert!(why.contains("did not tell what it can do"), "{why}");
    assert!(!is_moving("over-silent"));

    let mut short = fleet("over-short");
    short.fake.told(Ability::Create).longest_seconds = Some(3 * 3600);
    remember("over-short", Some(4.0));
    let why = refused("", &short.fakes(), "over-short").await;
    assert!(why.contains("at most 3 hours"), "{why}");
    assert!(!is_moving("over-short"));

    // It would copy one, which the provider no longer does.
    let mut fixed = fleet("over-fixed");
    fixed.fake.machines.push(machine("base", "base"));
    fixed.fake.told(Ability::Copy).missing = Some("no copies today".to_owned());
    remember("over-fixed", None);
    let why = refused("copy_of = \"base\"\n", &fixed.fakes(), "over-fixed").await;
    assert!(why.contains("no copies today"), "{why}");
    assert!(!is_moving("over-fixed"));

    // Nothing else held them back. This one has no program that saves its work.
    remember("over-short", Some(3.0));
    let given_up = Starts::here().stays("one", "over-short");
    assert!(given_up.expect("written").is_none(), "nothing was made");
    let hand_over = &["hand-over", "one", "over-short"];
    assert_eq!(does(&short.fakes(), hand_over).await, Ok(()));
    let failed = error(&short.fakes(), &["hand-over", "one", "over-short"]).await;
    assert!(failed.contains("could not save its work"), "{failed}");
    // Agents go on there until their work is saved.
    assert!(!is_moving("over-short"));
    for id in ["over-silent", "over-short", "over-fixed"] {
        record::forget("one", id).expect("forgotten");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_is_only_prepared_where_it_can_be_turned_off_afterwards() {
    let mut fleet = able(["runs", "off"]);
    fleet.fake.machines[1].state = MachineState::Stopped;
    fleet.fake.told(Ability::Stop).missing = Some("it only ends".to_owned());
    let fakes = fleet.fakes();
    for name in ["new", "runs", "off"] {
        let refused = error(&fakes, &["prepare", name, "--yes"]).await;
        assert!(refused.contains("it only ends"), "{name}: {refused}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_that_sleeps_is_prepared_without_being_turned_on_or_off() {
    let mut fleet = able(["runs", "naps", "off"]);
    fleet.fake.machines[1].state = MachineState::Stopped;
    fleet.fake.machines[2].state = MachineState::Stopped;
    fleet.fake.asleep = vec!["naps"];
    for ability in [Ability::Extend, Ability::Stop, Ability::Start] {
        fleet.fake.told(ability).missing = Some("it goes by itself".to_owned());
    }
    fleet.fake.told(Ability::Create).limit = Some("it has no end".to_owned());
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let provider = providers.named("one").await.expect("provider");
    let mut needs = Vec::new();
    for machine in provider.machines().await.expect("list").machines {
        needs.push(preparing(provider, Some(&machine), 3600));
        assert_eq!(
            endless(provider, &machine).as_deref(),
            Some("it has no end")
        );
        let client = BcodeClient::default_endpoint_without_runtime_context();
        finish(&client, provider, &machine)
            .await
            .expect("left alone");
    }
    assert_eq!(needs[..2], [Ok(vec![]), Ok(vec![])]);
    let refused = needs[2].as_ref().expect_err("off");
    assert!(refused.contains("it goes by itself"), "{refused}");
    let made = preparing(provider, None, 3600);
    assert_eq!(made, Ok(vec![Ability::Create]));
    assert_eq!(fakes.changes(), Vec::<String>::new());

    let mut ends = machine("web", "web");
    ends.stops_at = Some(1);
    assert_eq!(endless(provider, &ends), None);
}

#[test]
fn an_agent_begins_no_sign_in() {
    assert!(may_sign_in(true, false));
    assert!(!may_sign_in(true, true));
    assert!(!may_sign_in(false, false));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_has_the_profile_of_its_source_unless_one_is_named() {
    let fakes = able(["copy-web", "copy-bare", "copy-gone", "copy-unknown"]).fakes();
    let providers = fakes.providers();
    let provider = providers.named("one").await.expect("provider");
    for (name, profile) in [
        ("copy-web", Some("web")),
        ("copy-bare", None),
        ("copy-gone", Some("gone")),
    ] {
        let record = Record {
            profile: profile.map(str::to_owned),
            ..Record::default()
        };
        record::save(provider, &machine(name, name), &record).expect("saved");
    }
    let settings = Settings::of("profile = \"usual\"\n[profiles.usual]\n[profiles.web]\n");
    let profile = |source| profile_for(&providers, &settings, None, Some(source));
    assert_eq!(profile("copy-web").await, Ok(Some("web".to_owned())));
    assert_eq!(profile("copy-bare").await, Ok(None));
    assert_eq!(profile("copy-unknown").await, Ok(Some("usual".to_owned())));
    let gone = profile("copy-gone").await.expect_err("gone");
    assert!(gone.contains("--profile"), "{gone}");

    let create = async |more: &[&str]| {
        let words = ["create", "copy-new", "--no-setup", "--copy-of", "copy-gone"];
        does_with(&settings, &fakes, &[&words, more].concat()).await
    };
    assert_eq!(create(&[]).await, Err(gone));
    assert_eq!(create(&["--profile", "web"]).await, Ok(()));
    assert_eq!(fakes.changes(), ["create copy-new"]);
    // The place of its profile is for new machines, not for copies of what is elsewhere.
    let settings = Settings::of("[profiles.web]\nprovider = \"two\"\n");
    let words = ["create", "copy-more", "--no-setup", "--copy-of", "copy-web"];
    assert_eq!(does_with(&settings, &fakes, &words).await, Ok(()));
    assert_eq!(fakes.changes().last().unwrap(), "create copy-more");
    for name in ["copy-web", "copy-bare", "copy-gone"] {
        record::forget("one", name).expect("forgotten");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_log_that_may_be_of_several_machines_asks_which() {
    let each = [("one", able([]).fake), ("two", able([]).fake)];
    let fakes = Fakes::new(each);
    let providers = fakes.providers();
    for name in ["one", "two"] {
        let provider = providers.named(name).await.expect("provider");
        let ended = machine(&format!("log-{name}"), "log-both");
        record::save(provider, &ended, &Record::default()).expect("saved");
    }
    let refused = error(&fakes, &["logs", "log-both"]).await;
    assert!(
        refused.ends_with("name one of one/log-both, two/log-both"),
        "{refused}"
    );
    assert_eq!(does(&fakes, &["logs", "two/log-both"]).await, Ok(()));
    assert_eq!(fakes.changes(), ["logs log-two 100"]);
    let unknown = error(&fakes, &["logs", "log-none"]).await;
    assert!(unknown.contains("log-none"), "{unknown}");
    for name in ["one", "two"] {
        record::forget(name, &format!("log-{name}")).expect("forgotten");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn texts_of_a_provider_do_not_control_the_terminal() {
    let mut fleet = able(["web"]);
    fleet.fake.machines[0].name = "we\u{1b}[2Jb".to_owned();
    fleet.fake.machines[0].detail = Some("not\u{7} well\r\n".to_owned());
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let provider = providers.named("one").await.expect("provider");
    let listed = provider.machines().await.expect("list").machines;
    let found = provider.get("web").await.expect("machine");
    for machine in [&listed[0], &found] {
        assert_eq!(machine.name, "we [2Jb");
        assert_eq!(machine.detail.as_deref(), Some("not  well  "));
    }
    assert!(
        !provider
            .says("a\u{1b}[31m\nb\u{9b}2J")
            .contains(['\u{1b}', '\u{9b}'])
    );
    assert_eq!(provider.says("a\nb"), "ONE: a\nb");
    let broken = Fake {
        fails: Some("no\u{1b}]0;title\u{7}"),
        ..Fake::default()
    };
    let fakes = Fakes::new([("one", broken)]);
    let problem = fakes
        .providers()
        .named("plugin.one")
        .await
        .map(Provider::problem);
    assert_eq!(
        problem.ok().flatten().as_deref(),
        Some("plugin.one: no ]0;title ")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_renamed_machine_keeps_what_this_computer_knows_of_it() {
    let fleet = able(["life-before", "life-other"]);
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let provider = providers.named("one").await.expect("provider");
    let known = Record {
        profile: Some("big".to_owned()),
        ..Record::default()
    };
    record::save(provider, &machine("life-before", "life-before"), &known).expect("saved");
    let taken = error(&fakes, &["rename", "life-before", "life-other"]).await;
    assert!(taken.contains("life-other"), "{taken}");
    error(&fakes, &["rename", "life-before", "no name"]).await;
    let renamed = does(&fakes, &["rename", "life-before", "life-after"]).await;
    assert_eq!(renamed, Ok(()));
    assert_eq!(fakes.changes(), ["rename life-before life-after"]);
    let after = machine("life-before-as-life-after", "life-after");
    let found = record::load("one", &after).expect("record");
    assert_eq!(found.profile.as_deref(), Some("big"));
    assert!(record::load("one", &machine("life-before", "life-before")).is_none());
    record::forget("one", &after.id).expect("forgotten");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_renamed_machine_loses_its_access_when_it_is_deleted() {
    let directory = tempfile::tempdir().expect("directory");
    let bcode = format!("#!/bin/sh\ncase \"$1 $2\" in\n{IDENTIFIES}esac\n");
    let log = directory.path().join("log");
    // It stands in for `bcode auth-broker machines --device FILE`.
    let script = format!("#!/bin/sh\nshift 4\necho \"$1 $2\" >>'{}'\n", log.display());
    let program = directory.path().join("owner.sh");
    std::fs::write(&program, script).expect("program");
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(&program, mode).expect("mode");
    let settings = Settings::of(&format!(
        "inherit = false\nclaude = \"broker\"\n[broker]\nurl = \"https://broker.example\"\n\
         owner_device = \"{}\"\nclaude = \"team\"\n",
        directory.path().join("owner.json").display()
    ));
    let asked = || {
        let asked = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_file(&log);
        asked.lines().map(str::to_owned).collect::<Vec<_>>()
    };
    let fleet = able(["box"]);
    fleet.program("box", "bcode", &bcode);
    let fakes = fleet.fakes();
    let does = async |words: &[&str]| does_with(&settings, &fakes, words).await;
    assert_eq!(does(&["setup", "box"]).await, Ok(()));
    assert_eq!(asked(), ["add box"]);
    assert_eq!(does(&["rename", "box", "web"]).await, Ok(()));
    // It is a computer of its own that comes under the name that is free now.
    let providers = fakes.providers();
    let provider = providers.named("one").await.expect("provider");
    let (new, web) = (machine("box", "box"), machine("box-as-web", "web"));
    assert_eq!(record::broker_name("one", &new), None);
    assert_eq!(record::new_broker_name(provider, &new), "box-2");
    // Whatever is done to it, the first one keeps its access.
    let config = settings
        .placed(None, "one", false, false)
        .expect("settings");
    setup::disconnect(provider, &new, &config)
        .await
        .expect("nothing to end");
    assert_eq!(asked(), Vec::<String>::new());
    assert_eq!(record::broker_name("one", &web).as_deref(), Some("box"));
    assert_eq!(does(&["delete", "web", "--yes"]).await, Ok(()));
    assert_eq!(asked(), ["remove box"]);
    // Now that name is free.
    assert_eq!(record::broker_name("one", &new).as_deref(), Some("box"));

    // It may cost something, so it goes even when the broker does not answer.
    let fleet = able(["silent"]);
    fleet.program("silent", "bcode", &bcode);
    let fakes = fleet.fakes();
    assert_eq!(
        does_with(&settings, &fakes, &["setup", "silent"]).await,
        Ok(())
    );
    let answers = std::fs::read(&program).expect("program");
    std::fs::write(&program, "#!/bin/sh\nexit 1\n").expect("program");
    let done = does_with(&settings, &fakes, &["delete", "silent", "--yes"]).await;
    assert_eq!(done, Ok(()));
    let providers = fakes.providers();
    let provider = providers.named("one").await.expect("provider");
    let left = provider.machines().await.expect("machines").machines;
    assert_eq!(left, []);
    std::fs::write(&program, answers).expect("program");
    asked();

    // One that was not set up to its end has no record that could tell its name later.
    let fakes = able(["half"]).fakes();
    let done = does_with(&settings, &fakes, &["rename", "half", "whole"]).await;
    assert_eq!(done, Ok(()));
    assert_eq!(asked(), ["remove half"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_changes_while_a_machine_is_renamed_is_kept() {
    let mut fleet = able(["race"]);
    let file = |id: &str| record::file_in(&record::directory(), "one", id);
    std::fs::create_dir_all(record::directory()).expect("directory");
    std::fs::write(file("race"), r#"{"name":"race","profile":"small"}"#).expect("record");
    fleet.fake.meanwhile = Some(|| {
        let file = record::file_in(&record::directory(), "one", "race");
        std::fs::write(file, r#"{"name":"race","profile":"big"}"#).expect("record");
    });
    let fakes = fleet.fakes();
    assert_eq!(does(&fakes, &["rename", "race", "won"]).await, Ok(()));
    let found = record::load("one", &machine("race-as-won", "won")).expect("record");
    assert_eq!(found.profile.as_deref(), Some("big"));
    assert_eq!(found.name.as_deref(), Some("won"));
    assert!(!file("race").exists());
    record::forget("one", "race-as-won").expect("forgotten");
}

#[tokio::test(flavor = "multi_thread")]
async fn snapshots_are_saved_used_and_deleted() {
    let mut fleet = able(["web"]);
    let fakes = fleet.fakes();
    assert_eq!(does(&fakes, &["snapshot", "list"]).await, Ok(()));
    assert_eq!(
        does(&fakes, &["snapshot", "save", "web", "clean"]).await,
        Ok(())
    );
    assert_eq!(fakes.changes(), ["save web clean"]);
    let refused = error(&fakes, &["snapshot", "delete", "base"]).await;
    assert!(
        refused.contains("base loses") && refused.contains("--yes"),
        "{refused}"
    );
    let deleted = does(&fakes, &["snapshot", "delete", "one/base", "--yes"]).await;
    assert_eq!(deleted, Ok(()));
    assert_eq!(fakes.changes(), ["delete snapshot base"]);

    let create = ["create", "new", "--no-setup", "--hours", "1", "--snapshot"];
    let with = |snapshot| [&create[..], &[snapshot]].concat();
    assert_eq!(does(&fakes, &with("base")).await, Ok(()));
    assert_eq!(fakes.changes(), ["create new from base 3600"]);
    let none = error(&fakes, &with("none")).await;
    assert!(none.contains("no snapshot called none"), "{none}");
    fleet.fake.told(Ability::Create).longest_seconds = Some(60);
    let long = error(&fleet.fakes(), &with("base")).await;
    assert!(long.contains("at most"), "{long}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_action_of_one_provider_is_checked_as_it_declared() {
    let mut fleet = able(["web"]);
    let choice = |value: &str| MachineChoice {
        value: value.to_owned(),
        label: None,
        about: None,
    };
    let parameter = |id: &str, options, required| MachineParameter {
        id: id.to_owned(),
        title: id.to_owned(),
        about: None,
        options,
        required,
    };
    let action = |id: &str, of_machine, loses: Option<&str>| MachineAction {
        id: id.to_owned(),
        title: format!("Do {id}"),
        about: None,
        parameters: vec![
            parameter("port", Vec::new(), true),
            parameter("who", vec![choice("all"), choice("me")], false),
        ],
        loses: loses.map(str::to_owned),
        of_machine,
    };
    let offers = fleet.fake.offers.as_mut().expect("offers");
    offers.actions = vec![
        action("publish", true, None),
        action("wipe", false, Some("all")),
    ];
    let plain = Fake::default().offering(&[]);
    let fakes = Fakes::new([("one", fleet.fake.clone()), ("two", plain)]);
    assert_eq!(does(&fakes, &["action"]).await, Ok(()));
    let done = does(&fakes, &["action", "publish", "web", "port=80", "who=me"]).await;
    assert_eq!(done, Ok(()));
    let asked = r#"publish Some("web") {"port": "80", "who": "me"}"#;
    assert_eq!(fakes.changes(), [asked]);
    for (words, why) in [
        (
            &["publish", "port=80"][..],
            "publish MACHINE port=VALUE [who=all|me]",
        ),
        (&["publish", "web"], "port is missing"),
        (&["publish", "web", "port=80", "who=you"], "one of all, me"),
        (&["publish", "web", "port=80", "to=x"], "takes no to"),
        (&["publish", "web", "port=80", "port=81"], "twice"),
        (&["other", "web"], "no action other"),
        (
            &["publish", "web", "port=80", "--provider", "two"],
            "no action",
        ),
        (&["wipe", "port=80"], "--yes"),
        // The provider stands where the action belongs.
        (
            &["one", "publish", "web", "port=80", "who=a b"],
            "one is a provider, and the action comes first. Write: \
             bcode machine action publish web port=80 'who=a b'",
        ),
        (
            &["one", "wipe", "port=80", "--yes"],
            "Write: bcode machine action --provider one --yes wipe port=80",
        ),
        (
            &["two"],
            "shows its actions: bcode machine action --provider two",
        ),
        (
            &["publish", "web", "db", "port=80"],
            "web and db are taken for names",
        ),
    ] {
        let error = error(&fakes, &[&["action"], words].concat()).await;
        assert!(error.contains(why), "{words:?}: {error}");
    }
    let done = does(&fakes, &["action", "wipe", "port=80", "--yes"]).await;
    assert_eq!(done, Ok(()));
    assert_eq!(fakes.changes(), [r#"wipe None {"port": "80"}"#]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_that_an_action_turned_on_is_treated_as_one_that_was_started() {
    let mut fleet = able(["web"]);
    fleet.fake.machines[0].state = MachineState::Stopped;
    let action = |id: &str| MachineAction {
        id: id.to_owned(),
        title: format!("Do {id}"),
        about: None,
        parameters: Vec::new(),
        loses: None,
        of_machine: true,
    };
    let offers = fleet.fake.offers.as_mut().expect("offers");
    offers.actions = vec![action("wake"), action("look")];
    let fakes = fleet.fakes();
    assert_eq!(does(&fakes, &["action", "look", "web"]).await, Ok(()));
    assert_eq!(fakes.changes(), [r#"look Some("web") {}"#]);
    assert_eq!(does(&fakes, &["action", "wake", "web"]).await, Ok(()));
    let done = [r#"wake Some("web") {}"#, "extend web 7200"];
    assert_eq!(fakes.changes(), done);
    // One that ran already keeps its time.
    assert_eq!(does(&fakes, &["action", "wake", "web"]).await, Ok(()));
    assert_eq!(fakes.changes(), done[..1]);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_account_is_checked_and_left_only_after_a_question() {
    let mut fleet = able(["web"]);
    let fakes = fleet.fakes();
    assert_eq!(does(&fakes, &["login", "one"]).await, Ok(()));
    assert_eq!(does(&fakes, &["providers", "one", "--check"]).await, Ok(()));
    // A limit that nobody can see is no failure.
    fleet.fake.limit = Some(bcode_machine_models::LimitState {
        told: "nobody can see it".to_owned(),
        ask: None,
    });
    let limited = fleet.fakes();
    let check = ["providers", "one", "--check"];
    assert_eq!(does(&limited, &check).await, Ok(()));
    assert!(limited.asked().contains(&"plugin.one state".to_owned()));
    let refused = error(&fakes, &["logout", "one"]).await;
    assert!(
        refused.contains("sign-in") && refused.contains("--yes"),
        "{refused}"
    );
    assert_eq!(does(&fakes, &["logout", "one", "--yes"]).await, Ok(()));
    assert_eq!(fakes.changes(), ["sign out"]);
    assert_eq!(does(&fakes, &["logs", "web", "--lines", "7"]).await, Ok(()));
    assert_eq!(fakes.changes(), ["logs web 7"]);
    assert_eq!(does(&fakes, &["usage", "web"]).await, Ok(()));
    fleet.fake.problems = vec!["signed out".to_owned()];
    let fakes = fleet.fakes();
    assert!(does(&fakes, &["providers", "--check"]).await.is_err());
    assert!(does(&fakes, &["login", "one"]).await.is_err());
}

/// Two providers: `one` works, and `two` only lacks a sign-in, which succeeds or not.
fn signed_out(directory: &tempfile::TempDir, somebody: bool, works: bool) -> Fakes {
    let file = directory.path().join("signed-in");
    let two = Fake {
        machines: vec![machine("theirs", "theirs")],
        signed_out: Some((file, works)),
        reach: vec!["-c".to_owned(), "exit 1".to_owned()],
        ..Fake::default().offering(&Ability::ALL)
    };
    let one = Fake::default().offering(&Ability::ALL);
    let mut fakes = Fakes::new([("one", one), ("two", two)]);
    fakes.somebody = somebody;
    fakes
}

const EXTEND: [&str; 4] = ["extend", "life-ours", "--hours", "1"];
const CREATE: [&str; 5] = ["create", "new", "--no-setup", "--provider", "two"];

#[tokio::test(flavor = "multi_thread")]
async fn a_provider_that_is_named_gets_its_sign_in_first() {
    let directory = tempfile::tempdir().expect("directory");
    let fakes = signed_out(&directory, true, true);
    assert_eq!(does(&fakes, &CREATE).await, Ok(()));
    assert_eq!(fakes.changes(), ["sign in", "create new"]);
    // Only once.
    assert_eq!(does(&fakes, &CREATE).await, Ok(()));
    assert_eq!(fakes.changes(), ["create new"]);
    // One that the configuration names, and one that was never set up.
    let directory = tempfile::tempdir().expect("directory");
    let mut fakes = signed_out(&directory, true, true);
    fakes.plugins.get_mut("two").expect("two").not_set_up = true;
    let settings = Settings::of("provider = \"two\"\n");
    let done = does_with(&settings, &fakes, &["create", "new", "--no-setup"]).await;
    assert_eq!(done, Ok(()));
    assert_eq!(fakes.changes(), ["sign in", "create new"]);
    // The provider of a target, but not those of a group, which still leaves a choice.
    let targets = "[placement.targets.far]\nprovider = \"two\"\n\
                   [placement.targets.near]\nprovider = \"one\"\n\
                   [placement.groups.all]\nof = [\"far\", \"near\"]\n";
    let settings = Settings::of(targets);
    for (target, changes) in [
        ("far", &["sign in", "create new"][..]),
        ("all", &["create new"]),
    ] {
        let directory = tempfile::tempdir().expect("directory");
        let fakes = signed_out(&directory, true, true);
        let words = ["create", "new", "--no-setup", "--target", target];
        assert_eq!(does_with(&settings, &fakes, &words).await, Ok(()));
        assert_eq!(fakes.changes(), changes);
    }
    // The provider of a machine, whose name is given twice.
    let directory = tempfile::tempdir().expect("directory");
    let fakes = signed_out(&directory, true, true);
    let done = does(
        &fakes,
        &["extend", "two/theirs", "two/theirs", "--hours", "1"],
    )
    .await;
    assert_eq!(done, Ok(()));
    assert_eq!(fakes.changes(), ["sign in", "extend theirs 3600"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_that_is_remembered_gets_the_sign_in_of_its_provider() {
    let directory = tempfile::tempdir().expect("directory");
    let mut fakes = signed_out(&directory, true, true);
    let ours = machine("life-ours", "life-ours");
    fakes.plugins.get_mut("two").expect("two").machines = vec![ours.clone()];
    let providers = fakes.providers();
    let two = providers.named("two").await.expect("two");
    record::save(two, &ours, &Record::default()).expect("saved");
    drop(providers);
    assert_eq!(does(&fakes, &EXTEND).await, Ok(()));
    assert_eq!(fakes.changes(), ["sign in", "extend life-ours 3600"]);
    // One that is no longer set up stands in nobody's way while another has a machine of that name.
    let directory = tempfile::tempdir().expect("directory");
    let two = fakes.plugins.get_mut("two").expect("two");
    two.signed_out = Some((directory.path().join("signed-in"), true));
    two.not_set_up = true;
    assert_eq!(does(&fakes, &EXTEND).await, Ok(()));
    assert_eq!(fakes.changes(), ["sign in", "extend life-ours 3600"]);
    std::fs::remove_file(directory.path().join("signed-in")).expect("signed out");
    let one = fakes.plugins.get_mut("one").expect("one");
    one.machines = vec![machine("other", "life-ours")];
    assert_eq!(does(&fakes, &EXTEND).await, Ok(()));
    assert_eq!(fakes.changes(), ["extend other 3600"]);
    record::forget("two", "life-ours").expect("forgotten");
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_sign_in_nothing_is_created() {
    let directory = tempfile::tempdir().expect("directory");
    let fakes = signed_out(&directory, true, false);
    let refused = does(&fakes, &CREATE).await.expect_err("cancelled");
    assert!(refused.contains("nobody was signed in"), "{refused}");
    // It is tried once, however many need it.
    assert_eq!(fakes.changes(), ["sign in"]);
    let words = ["extend", "two/theirs", "two/others", "--hours", "1"];
    assert!(does(&fakes, &words).await.is_err());
    assert_eq!(fakes.changes(), ["sign in"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn nobody_is_waited_for_and_nobody_is_asked_without_a_need() {
    let directory = tempfile::tempdir().expect("directory");
    // A script is told the one command.
    let fakes = signed_out(&directory, false, true);
    for words in [
        &CREATE[..],
        &["stop", "two/theirs"],
        &["run", "two/theirs", "true"],
    ] {
        let refused = error(&fakes, words).await;
        assert!(refused.contains("`bcode machine login two`"), "{refused}");
    }
    // A provider that is only one of several to choose from stays quiet.
    let mut fakes = signed_out(&directory, true, true);
    assert_eq!(does(&fakes, &["create", "new", "--no-setup"]).await, Ok(()));
    assert_eq!(does(&fakes, &["providers"]).await, Ok(()));
    let _ = does(&fakes, &["extend", "--all", "--hours", "1"]).await;
    assert_eq!(fakes.changes(), ["create new"]);
    // Another problem is none that a sign-in solves.
    fakes.plugins.get_mut("two").expect("two").signed_out = None;
    fakes.plugins.get_mut("two").expect("two").not_set_up = true;
    let refused = error(&fakes, &CREATE).await;
    assert!(refused.contains("install it"), "{refused}");
}

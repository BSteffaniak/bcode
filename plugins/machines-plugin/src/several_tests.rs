//! Commands that change several machines.
use super::*;
use crate::{
    find::tests::Fakes,
    fleet::{Fleet, finished, git, limited, session, working},
};

pub(super) async fn does(fakes: &Fakes, words: &[&str]) -> Result<(), String> {
    does_with(&Settings::default(), fakes, words).await
}

pub async fn does_with(settings: &Settings, fakes: &Fakes, words: &[&str]) -> Result<(), String> {
    exits_with(settings, fakes, words).await.map(drop)
}

/// The exit status.
pub async fn exits_with(settings: &Settings, fakes: &Fakes, words: &[&str]) -> Result<u8, String> {
    exits_on(&fakes.providers(), settings, words).await
}

pub async fn exits_on(
    providers: &Providers<'_>,
    settings: &Settings,
    words: &[&str],
) -> Result<u8, String> {
    let words = std::iter::once("machine").chain(words.iter().copied());
    let cli = Cli::try_parse_from(words).expect("command");
    let client = BcodeClient::default_endpoint_without_runtime_context();
    providers.mean_only(cli.machine_id);
    let command = cli.command.expect("command");
    run_with(&client, providers, settings, command).await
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
async fn a_command_for_one_machine_is_done_to_no_other() {
    let mut fleet = Fleet::new(["bm1", "bm2", "web"]);
    // Its name reads like a pattern, and there are two of the other.
    fleet.fake.machines[0].name = "*".to_owned();
    fleet.fake.machines[1].name = "web".to_owned();
    let fakes = fleet.fakes();
    let to = async |id: &str, words: &[&str]| {
        let id = format!("--machine-id={id}");
        let words: Vec<_> = std::iter::once(&*id).chain(words.iter().copied()).collect();
        does(&fakes, &words).await
    };
    assert_eq!(to("bm2", &["stop", "--yes", "one/web"]).await, Ok(()));
    assert_eq!(fakes.changes(), ["stop bm2"]);
    assert_eq!(to("bm1", &["delete", "--yes", "one/any"]).await, Ok(()));
    let changes = fakes.changes();
    assert_eq!(changes, ["delete bm1"]);

    // It was replaced by one of the same name, or has ended with work that it saved.
    let work = Work {
        provider: "one".to_owned(),
        machine: "old".to_owned(),
        name: "web".to_owned(),
        ..Work::default()
    };
    let record = Record {
        work: Some(work.clone()),
        ..Record::default()
    };
    record::save_for(&work, &record).expect("record");
    for words in [
        &["delete", "--yes", "one/web"][..],
        &["extend", "--hours=1", "one/web"],
        &["shell", "one/web"],
        &["copy", "one/web:a", "b"],
    ] {
        let error = to("old", words).await.expect_err("gone");
        assert!(error.contains("is not there any more"), "{error}");
    }
    assert_eq!(fakes.changes(), Vec::<String>::new());
    let known = record::with_work().into_iter();
    assert_eq!(known.filter(|(it, _)| it.machine == "old").count(), 1);
    record::forget("one", "old").expect("forgotten");
}

#[test]
fn a_machine_without_a_note_gets_one_only_when_nothing_can_go_away_unseen() {
    let noted = |layer: Option<&str>, given: &str, agreed| {
        let mut wares = Wares {
            may_be_sent: true,
            limits: crate::held::Limits::open(crate::providers::UNKNOWN_KIND),
            config: MachinesConfig::default(),
            share: Share::default(),
            sign_in: None,
            record: Record {
                layer: layer.map(str::to_owned),
                ..Record::default()
            },
            given: given.to_owned(),
            harnesses: std::collections::BTreeSet::new(),
            had_github: false,
            sign_ins: None,
        };
        wares.note_none(agreed);
        wares.record.layer
    };
    assert_eq!(noted(None, "a = 1", false), None);
    assert_eq!(noted(None, "a = 1", true).as_deref(), Some(""));
    assert_eq!(noted(None, "", false).as_deref(), Some(""));
    assert_eq!(
        noted(Some("b = 1"), "a = 1", true).as_deref(),
        Some("b = 1")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn settings_that_stay_with_a_machine_can_be_replaced() {
    let fleet = Fleet::new(["kept1"]);
    let directory = tempfile::tempdir().expect("directory");
    let own = directory.path().join("own.toml");
    std::fs::write(&own, "[a]\nkey = \"new-key\"\n").expect("file");
    let settings = Settings::of(&format!(
        "inherit = false\ngithub = \"none\"\ngit_author = false\nconfig = [{:?}]\n",
        own.display().to_string()
    ));
    let fakes = fleet.fakes();
    let does = async |words: &[&str]| does_with(&settings, &fakes, words).await;
    let there = || {
        let path = fleet.home("kept1").join(".config/bcode/bcode.toml");
        std::fs::read_to_string(path).expect("settings")
    };
    std::fs::create_dir_all(fleet.home("kept1").join(".config/bcode")).expect("directory");
    let record = Record {
        layer: Some("[a]\nkey = \"old-key\"\n[rules]\nallow = [\"all\"]\n".to_owned()),
        ..Record::default()
    };
    let providers = fakes.providers();
    let (provider, machine) = find(&providers, "kept1").await.expect("machine");
    record::save(provider, &machine, &record).expect("record");
    let noted = || record::load("one", &machine).expect("record").layer;
    let told = still_kept(provider, &machine).expect("it keeps some");
    assert!(told.contains(": a.key, rules.allow."), "{told}");
    assert!(told.contains("sync kept1 --as-given"), "{told}");
    assert!(!told.contains("old-key"), "{told}");
    assert_eq!(
        kept_briefly("kept1", &record).as_deref(),
        Some("kept1 keeps 2 settings of its own; `bcode machine sync kept1` names them")
    );
    assert_eq!(kept_briefly("kept1", &Record::default()), None);

    // They stay, also over what the user changed since.
    assert_eq!(does(&["sync", "kept1"]).await, Ok(()));
    assert!(there().contains("old-key") && there().contains("allow"));
    assert_eq!(noted(), record.layer);
    // The rule was removed and the key rotated. What goes away is named, and nothing is sent before
    // the user agreed.
    let error = (does(&["sync", "kept1", "--as-given"]).await).expect_err("nobody to ask");
    assert!(error.contains("the setting rules"), "{error}");
    assert!(!error.contains("old-key"), "{error}");
    assert!(there().contains("old-key"));
    assert_eq!(noted(), record.layer);
    assert_eq!(
        does(&["sync", "kept1", "--as-given", "--yes"]).await,
        Ok(())
    );
    assert!(there().contains("new-key"), "{}", there());
    assert!(!there().contains("old-key") && !there().contains("allow"));
    assert_eq!(noted().as_deref(), Some(""));
    assert_eq!(still_kept(provider, &machine), None);
    assert_eq!(does(&["sync", "kept1"]).await, Ok(()));
    assert!(there().contains("new-key"));

    // Without a note, there is one once the user agreed to what goes away.
    record::save(provider, &machine, &Record::default()).expect("record");
    assert_eq!(does(&["sync", "kept1", "--yes"]).await, Ok(()));
    assert_eq!(noted().as_deref(), Some(""));
    record::forget("one", "kept1").expect("forgotten");
}

#[tokio::test(flavor = "multi_thread")]
async fn sending_the_settings_asks_where_something_was_changed_there() {
    let fleet = Fleet::new(["sent1", "sent2"]);
    let directory = tempfile::tempdir().expect("directory");
    let own = directory.path().join("told.md");
    std::fs::write(&own, "Told.").expect("file");
    let settings = Settings::of(&format!(
        "inherit = false\ngithub = \"none\"\ngit_author = false\ninstructions = [{:?}]\n",
        own.display().to_string()
    ));
    let fakes = fleet.fakes();
    let does = async |words: &[&str]| does_with(&settings, &fakes, words).await;
    let file = ".config/bcode/AGENTS.md";
    let read = |name: &str| std::fs::read_to_string(fleet.home(name).join(file)).expect("file");
    for name in ["sent1", "sent2"] {
        std::fs::create_dir_all(fleet.home(name).join(".config/bcode")).expect("directory");
    }
    // Twice, as nothing changed there.
    for _ in 0..2 {
        assert_eq!(does(&["sync", "sent1", "sent2"]).await, Ok(()));
    }
    let told = read("sent1");
    fleet.write("sent1", file, "Changed there.");
    std::fs::write(&own, "Told again.").expect("file");
    let error = does(&["sync", "sent*"]).await.expect_err("nobody to ask");
    assert!(
        error.contains("sent1 loses:\n  ~/.config/bcode/AGENTS.md as it is now\n"),
        "{error}"
    );
    assert!(error.contains("Nothing is lost on sent2."), "{error}");
    assert_eq!(
        (read("sent1"), read("sent2")),
        ("Changed there.".to_owned(), told)
    );
    assert_eq!(does(&["sync", "sent*", "--yes"]).await, Ok(()));
    assert_eq!(read("sent1"), read("sent2"));
    assert!(read("sent1").contains("Told again."));
    for name in ["sent1", "sent2"] {
        record::forget("one", name).expect("forgotten");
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

#[test]
fn a_refused_copy_for_github_is_made_once_it_is_allowed_for_good() {
    let share = || {
        let mut share = Share::default();
        share.is_copy = true;
        share.github = Some(crate::github::Github {
            token: "gho_here".to_owned(),
            login: None,
        });
        share
    };
    let wares = || Wares {
        may_be_sent: true,
        limits: crate::held::Limits::open(crate::providers::UNKNOWN_KIND),
        config: MachinesConfig::default(),
        share: share(),
        sign_in: None,
        record: Record {
            no_copy: ["github".to_owned()].into(),
            ..Record::default()
        },
        given: String::new(),
        harnesses: std::collections::BTreeSet::new(),
        had_github: false,
        sign_ins: None,
    };
    let fleet = Fleet::new(["web"]);
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    let provider = runtime.block_on(providers.named("one")).expect("provider");
    let mut refused = wares();
    refused.agree_to_github(provider).expect("settled");
    assert!(refused.share.github.is_none() && !may_copy_github_now(&refused.record));
    crate::sign_ins::consent::allow(["github".to_owned()]).expect("allowed");
    // So everything is sent again, and it is among that.
    let mut allowed = wares();
    assert!(may_copy_github_now(&allowed.record));
    allowed.agree_to_github(provider).expect("settled");
    assert!(allowed.share.github.is_some() && !may_copy_github_now(&allowed.record));
}

#[tokio::test(flavor = "multi_thread")]
async fn interactive_delete_collects_report_created_during_confirmation_after_empty_export() {
    let sink = crate::feedback::test_support::TestFeedbackSink::install();
    let fleet = Fleet::new(["del-late"]);
    let db_dir = fleet.home("del-late").join(".local/state/bcode/feedback");
    std::fs::create_dir_all(&db_dir).unwrap();
    std::fs::write(db_dir.join("feedback.db"), b"placeholder").unwrap();

    // First export returns empty; once `~/late-report.json` appears during the confirmation
    // prompt, subsequent exports return the newly queued report + transcript.
    fleet.program(
        "del-late",
        "bcode",
        r#"#!/bin/sh
if [ "$1" = "feedback" ] && [ "$2" = "export-reports" ]; then
    if [ -f "$HOME/late-report.json" ]; then
        cat "$HOME/late-report.json"
    else
        printf '{"reports":[],"next_report_id":null,"next_outbox_id":null,"has_more":false}\n'
    fi
    exit 0
fi
exit 1
"#,
    );

    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let chosen = choose(&providers, &Which::new(&["del-late".to_owned()], false)).await;
    let client = BcodeClient::default_endpoint_without_runtime_context();
    let settings = Settings::default();
    let late_payload = serde_json::json!({
        "reports": [{
            "id": null,
            "at_ms": 9_000,
            "delivery_id": "late-during-confirm",
            "report": {
                "app": "bcode",
                "title": "queued while confirming delete",
                "what_happened": "agent reported during prompt"
            },
            "reporter": { "kind": "agent" },
            "transcript": {
                "text": "late transcript snapshot",
                "bytes": 24,
                "truncated": false,
                "events": 2
            },
            "target_origin": "https://broker.example",
            "destination_unknown": false
        }],
        "next_report_id": null,
        "next_outbox_id": null,
        "has_more": false
    })
    .to_string();

    let result = delete_machines_with(&client, &settings, chosen, Vec::new(), false, |lost| {
        assert_eq!(lost.len(), 1);
        assert!(
            lost[0]
                .losses
                .more
                .iter()
                .all(|line| !line.contains("feedback")),
            "initial empty export should not warn: {:?}",
            lost[0].losses.more
        );
        // Simulate a report arriving on the machine while awaiting confirmation.
        fleet.write("del-late", "late-report.json", &late_payload);
        Ok(())
    })
    .await;
    assert_eq!(result, Ok(()));
    assert_eq!(fakes.changes(), ["delete del-late"]);

    let saved = sink.take();
    drop(sink);
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].delivery_id.as_deref(), Some("late-during-confirm"));
    assert_eq!(saved[0].report.title, "queued while confirming delete");
    assert_eq!(
        saved[0].transcript.as_ref().map(|t| t.text.as_str()),
        Some("late transcript snapshot")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn interactive_delete_stops_before_teardown_when_final_feedback_export_fails() {
    let sink = crate::feedback::test_support::TestFeedbackSink::install();
    let fleet = Fleet::new(["del-fail"]);
    let db_dir = fleet.home("del-fail").join(".local/state/bcode/feedback");
    std::fs::create_dir_all(&db_dir).unwrap();
    std::fs::write(db_dir.join("feedback.db"), b"placeholder").unwrap();

    fleet.program(
        "del-fail",
        "bcode",
        r#"#!/bin/sh
if [ "$1" = "feedback" ] && [ "$2" = "export-reports" ]; then
    if [ -f "$HOME/break-export" ]; then
        echo "export broke after confirm" >&2
        exit 1
    fi
    printf '{"reports":[],"next_report_id":null,"next_outbox_id":null,"has_more":false}\n'
    exit 0
fi
exit 1
"#,
    );

    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let chosen = choose(&providers, &Which::new(&["del-fail".to_owned()], false)).await;
    let client = BcodeClient::default_endpoint_without_runtime_context();
    let settings = Settings::default();

    let err = delete_machines_with(&client, &settings, chosen, Vec::new(), false, |lost| {
        assert_eq!(lost.len(), 1);
        assert!(
            lost[0]
                .losses
                .more
                .iter()
                .all(|line| !line.contains("feedback")),
            "{:?}",
            lost[0].losses.more
        );
        // Simulate export breaking after the user confirmed deletion.
        fleet.write("del-fail", "break-export", "1");
        Ok(())
    })
    .await
    .expect_err("must stop before destroying machine when final feedback collection fails");
    assert!(
        err.contains("could not be fetched") && err.contains("stopped before tearing down"),
        "unexpected error: {err}"
    );
    assert_eq!(
        fakes.changes(),
        Vec::<String>::new(),
        "machine must not be deleted when newly discovered final export fails"
    );
    let saved = sink.take();
    drop(sink);
    assert_eq!(saved.len(), 0);
}

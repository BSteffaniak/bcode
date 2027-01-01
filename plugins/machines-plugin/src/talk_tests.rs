use super::*;
use crate::fleet::{Fleet, asking, finished, working};

fn words(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| (*word).to_owned()).collect()
}

fn to(names: &[&str], now: bool) -> Send {
    Send {
        words: words(names),
        file: None,
        session: None,
        all: false,
        now,
    }
}

#[test]
fn the_last_word_is_the_text() {
    let id = SessionId::new();
    let named = format!("boat/web/{id}");
    let given = words(&[&named, "api", "Go on."]);
    let found = letter(given, None, false, false).expect("letter");
    assert_eq!(found.names, [&*named, "api"]);
    assert_eq!(found.text.as_deref(), Some("Go on."));
    let found = letter(words(&["web", "api"]), None, false, true).expect("letter");
    assert_eq!((found.names.len(), found.text), (2, None));
    assert!(letter(words(&["Go on."]), None, true, false).is_ok());
    for (named, all, file) in [
        (&["web"][..], false, false),
        (&[], false, true),
        (&["Go", "on."], true, false),
        (&["web"], true, true),
    ] {
        assert!(letter(words(named), None, all, file).is_err(), "{named:?}");
    }
    let found = letter(words(&["web", "Go on."]), Some("1a2b3c4d"), false, false);
    assert_eq!(found.expect("letter").names, ["web/1a2b3c4d"]);
    for named in [
        &["web", "api", "Go on."][..],
        &["web,api", "Go on."],
        &["web,", "Go on."],
        &["", "Go on."],
    ] {
        let found = letter(words(named), Some("1a2b3c4d"), false, false);
        assert!(found.is_err(), "{named:?}");
    }
}

#[tokio::test]
async fn a_message_reaches_the_newest_session_unless_one_is_named() {
    let fleet = Fleet::new(["web", "api"]);
    let (newest, older) = (working("Tabs"), finished("Docs"));
    fleet.agents("web", &[older.clone(), newest.clone()]);
    fleet.agents("api", std::slice::from_ref(&older));
    let (newest, older) = (newest.glance.session_id, older.glance.session_id);
    let fakes = fleet.fakes();
    let providers = fakes.providers();

    let text = "Say \"$HOME\"\nand 'that'";
    assert_eq!(send(&providers, to(&["*", text], false)).await, Ok(()));
    let expected = |id| format!("send {id} --stdin --json\n{text}\n");
    assert_eq!(fleet.asked("web"), expected(newest));
    assert_eq!(fleet.asked("api"), expected(older));

    // It is interrupted first, and other machines are left alone.
    let named = format!("web/{older}");
    assert_eq!(send(&providers, to(&[&named, "Stop."], true)).await, Ok(()));
    let now = format!("cancel {older} --json\nsend {older} --stdin --json\nStop.\n");
    assert_eq!(fleet.asked("web"), expected(newest) + &now);
    assert_eq!(fleet.asked("api"), expected(older));

    // The beginning of its identifier names it as well.
    let short = &older.to_string()[..30];
    for named in [
        to(&[&format!("web/{short}"), "More."], false),
        Send {
            session: Some(short.to_uppercase()),
            ..to(&["web", "More."], false)
        },
    ] {
        let before = fleet.asked("web");
        assert_eq!(send(&providers, named).await, Ok(()));
        let more = format!("send {older} --stdin --json\nMore.\n");
        assert_eq!(fleet.asked("web"), before + &more);
    }
    let before = fleet.asked("web");
    for wrong in ["web/00000000", "w*/00000000"] {
        let error = send(&providers, to(&[wrong, "More."], false)).await;
        assert!(error.is_err(), "{wrong}");
    }
    assert_eq!(fleet.asked("web"), before);
}

#[tokio::test]
async fn a_message_that_did_not_arrive_is_told_with_the_reason() {
    let fleet = Fleet::new(["web", "new"]);
    let session = working("Tabs");
    let id = session.glance.session_id;
    fleet.agents("web", &[session]);
    fleet.write("web", "refuses", "the harness cannot be interrupted");
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let error = send(&providers, to(&["web", "Stop."], true)).await;
    let error = error.expect_err("refused");
    assert!(error.contains("cannot be interrupted"), "{error}");
    assert!(error.contains("nothing was sent"), "{error}");
    assert_eq!(fleet.asked("web"), format!("cancel {id} --json\n"));

    let error = send(&providers, to(&["new", "Go on."], false)).await;
    assert!(error.expect_err("no session").contains("no session yet"));
    fleet.write("web", "unreachable", "");
    let fakes = fleet.fakes();
    let error = send(&fakes.providers(), to(&["web", "Go on."], false)).await;
    assert!(error.is_err());
}

#[tokio::test]
async fn agents_that_a_limit_stopped_go_on_everywhere() {
    let fleet = Fleet::new(["web", "api", "old"]);
    let one = SessionId::new();
    let went_on =
        format!(r#"{{"sessions":[{{"session_id":"{one}","queued":false,"problem":null}}]}}"#);
    fleet.write("web", "goes-on", &went_on);
    fleet.write("api", "goes-on", r#"{"sessions":[]}"#);
    fleet.write("old", "goes-on", r#"{"sessions":[]}"#);
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let client = BcodeClient::default_endpoint();
    let settings = Settings::default();
    let to = |names: &[&str], text: Option<&str>| GoOn {
        which: Which::new(&words(names), names.is_empty()),
        text: text.map(str::to_owned),
        file: None,
    };
    let told = go_on(&client, &providers, &settings, to(&[], None)).await;
    assert_eq!(told, Ok(()));
    for name in ["web", "api", "old"] {
        assert_eq!(fleet.asked(name), "session go-on --all --json\n");
    }
    let told = go_on(
        &client,
        &providers,
        &settings,
        to(&["web"], Some("It's \"on\".")),
    )
    .await;
    assert_eq!(told, Ok(()));
    assert!(
        fleet
            .asked("web")
            .ends_with("session go-on --all --json --stdin\nIt's \"on\".\n"),
        "{}",
        fleet.asked("web")
    );
    let empty = go_on(&client, &providers, &settings, to(&["web"], Some(" "))).await;
    assert!(empty.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_that_is_off_for_the_limit_runs_again_for_its_hours() {
    use crate::{find::tests::machine, record::Record};
    let fleet = Fleet::new(["off", "stops", "mine", "given-up"]);
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let provider = providers.all().await[0];
    let rests = Record {
        hours: Some(3.0),
        resting: Some(rest::Resting {
            until: crate::cli::now() + 60 * 60,
            ..rest::Resting::default()
        }),
        ..Record::default()
    };
    for (name, state) in [
        ("off", MachineState::Stopped),
        ("stops", MachineState::Stopping),
        ("mine", MachineState::Stopped),
        ("given-up", MachineState::Stopping),
    ] {
        fleet.write(name, "goes-on", r#"{"sessions":[]}"#);
        fakes.set(name, state);
        if name != "mine" {
            record::save(provider, &machine(name, name), &rests).expect("saved");
        }
    }
    let client = BcodeClient::default_endpoint();
    let settings = Settings::default();
    let all = GoOn {
        which: Which::new(&[], true),
        text: None,
        file: None,
    };
    let stops = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(fleet.asked("stops"), "");
        fakes.set("stops", MachineState::Stopped);
        // The user wants this one off for good.
        rest::stays_off(provider, &machine("given-up", "given-up")).expect("noted");
        fakes.set("given-up", MachineState::Stopped);
    };
    let (told, ()) = tokio::join!(go_on(&client, &providers, &settings, all), stops);
    assert!(told.is_err());
    assert_eq!(fleet.asked("given-up"), "");
    let mut changes = fakes.changes();
    changes.sort();
    assert_eq!(changes, ["start off 10800", "start stops 10800"]);
    for name in ["off", "stops"] {
        assert!(fleet.asked(name).contains("session go-on --all"));
    }
}

#[test]
fn it_is_told_which_agents_go_on_and_why_others_do_not() {
    let ended = |output: &str, status: u8| went_on(&format!("{output}\n{STATUS}{status}\n"));
    let session =
        |problem: &str| format!(r#"{{"session_id":"s","queued":false,"problem":{problem}}}"#);
    let list = |sessions: &[String]| format!(r#"{{"sessions":[{}]}}"#, sessions.join(","));
    let good = session("null");
    let told = |sessions: &[String]| ended(&list(sessions), 0).expect("an answer");
    assert_eq!(
        told(&[]),
        Ok("no agent is stopped by a usage limit".to_owned())
    );
    assert_eq!(
        told(std::slice::from_ref(&good)),
        Ok("one agent goes on".to_owned())
    );
    assert_eq!(
        told(&[good.clone(), good.clone()]),
        Ok("2 agents go on".to_owned())
    );
    // Somebody cancelled the wait of another one meanwhile.
    let cancelled = r#"{"session_id":"c","went_on":false,"queued":false,"problem":null}"#;
    assert_eq!(
        told(&[good.clone(), cancelled.to_owned()]),
        Ok("one agent goes on".to_owned())
    );
    // One was faster than the text that the user gave.
    let without = r#"{"session_id":"w","went_on":true,"problem":null,"text_sent":false}"#;
    let told_without = told(&[good.clone(), without.to_owned()]).expect("they go on");
    assert!(
        told_without.starts_with("2 agents go on\nw: ")
            && told_without.contains("without your message"),
        "{told_without}"
    );
    let failed = ended(&list(&[good, session("\"its tool is not signed in\"")]), 1);
    assert_eq!(
        failed,
        Some(Err(
            "one agent goes on\ns: its tool is not signed in".to_owned()
        ))
    );
    let old = ended("error: unrecognized subcommand 'go-on'", 2).expect("an answer");
    assert!(old.expect_err("old").contains("too old"));
    // Nobody knows what happened.
    assert_eq!(went_on("welcome"), None);
}

#[tokio::test]
async fn a_booting_machine_only_has_to_answer_when_named() {
    let mut fleet = Fleet::new(["web", "db"]);
    fleet.fake.machines[0].state = MachineState::Starting;
    fleet.agents("db", &[asking("Tabs", "p1", "Run ls")]);
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    for file in ["status", "unreachable"] {
        fleet.write("web", file, "invalid");
        let found = all_asked(&providers, &Which::new(&[], true)).await.unwrap();
        assert!(found.problems.is_empty(), "{found:?}");
        assert_eq!(found.asks.len(), 1);
        assert_eq!(found.asks[0].machine, "db");
        let named = all_asked(&providers, &Which::new(&["web".into()], false))
            .await
            .unwrap();
        assert_eq!(named.problems.len(), 1, "{named:?}");
    }
}

#[tokio::test]
async fn what_an_agent_asks_is_answered_while_starting() {
    let mut fleet = Fleet::new(["web"]);
    fleet.fake.machines[0].state = MachineState::Starting;
    fleet.agents("web", &[asking("Tabs", "p1", "Run ls")]);
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let found = all_asked(&providers, &Which::new(&[], true)).await.unwrap();
    assert_eq!(found.asks.len(), 1);
    answer(
        &providers,
        Answer {
            name: Some("web".into()),
            id: Some("p1".into()),
            reply: Reply {
                deny: true,
                ..Reply::default()
            },
            json: false,
        },
    )
    .await
    .unwrap();
    assert!(fleet.asked("web").contains("permission deny p1"));
}

#[tokio::test]
async fn what_an_agent_asks_is_answered_there() {
    let fleet = Fleet::new(["web"]);
    fleet.agents("web", &[asking("Tabs", "it's p1", "Run ls")]);
    fleet.write(
        "web",
        "permissions",
        r#"[{"permission_id":"it's p1","tool":"ls"}]"#,
    );
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let with = |reply| Answer {
        name: Some("web".to_owned()),
        id: Some("it's p1".to_owned()),
        reply,
        json: false,
    };
    let everything = Answer {
        name: None,
        id: None,
        ..with(Reply::default())
    };
    assert_eq!(answer(&providers, everything).await, Ok(()));
    assert_eq!(answer(&providers, with(Reply::default())).await, Ok(()));
    let approve = Reply {
        approve: true,
        remember: true,
        ..Reply::default()
    };
    assert_eq!(answer(&providers, with(approve)).await, Ok(()));
    let payload = tempfile::NamedTempFile::new().expect("file");
    std::fs::write(payload.path(), r#"{"a":1}"#).expect("written");
    let question = Reply {
        payload: Some(payload.path().to_owned()),
        ..Reply::default()
    };
    assert_eq!(answer(&providers, with(question)).await, Ok(()));
    let asked = fleet.asked("web");
    assert!(
        asked.ends_with(
            "permission approve it's p1 --remember --json\n\
             interaction respond it's p1 --payload - --json\n{\"a\":1}\n"
        ),
        "{asked}"
    );
    fleet.write("web", "refuses", "nothing waits for that");
    let deny = Reply {
        deny: true,
        ..Reply::default()
    };
    let error = answer(&providers, with(deny)).await.expect_err("gone");
    assert_eq!(error, "web: Error: nothing waits for that");
}

#[test]
fn a_request_is_found_among_other_output() {
    let output = "Hi [you] {there}\n[\n {\"permission_id\": \"a\", \"x\": {\"exchange_id\": \"b\"}},\n \
                  {\"permission_id\": \"c\"}\n]\n{\"request\": {\"exchange_id\": \"d\"}}\n";
    for id in ["a", "c", "d"] {
        assert!(request(output, id).is_some(), "{id}");
    }
    assert_eq!(request(output, "b"), None);
}

#[tokio::test]
async fn each_session_of_a_machine_is_told_with_its_result() {
    let fleet = Fleet::new(["web"]);
    let (gets, refuses) = (SessionId::new(), SessionId::new());
    fleet.program(
        "web",
        "bcode",
        &format!("#!/bin/sh\ncat >/dev/null\ncase \"$2\" in {refuses}) echo busy; exit 1 ;; esac\necho '{{\"session_id\": 1, \"queued\": false}}'\n"),
    );
    let fakes = fleet.fakes();
    let names = [refuses, gets].map(|session| format!("web/{session}"));
    let error = send(
        &fakes.providers(),
        to(&[&names[0], &names[1], "Go on."], false),
    )
    .await;
    assert_eq!(
        error,
        Err(format!(
            "{refuses}: busy\n{gets}: the agent has the message"
        ))
    );
}

#[tokio::test]
async fn what_is_asked_of_a_machine_is_listed_without_an_agent_and_while_it_is_off() {
    let fleet = Fleet::new(["web", "off", "gone"]);
    fleet.agents("web", &[]);
    fleet.write("gone", "unreachable", "");
    let mut fakes = fleet.fakes();
    for fake in fakes.plugins.values_mut() {
        for machine in &mut fake.machines {
            if machine.name == "off" {
                machine.state = MachineState::Stopped;
            }
        }
    }
    let providers = fakes.providers();
    let all = choose(&providers, &Which::new(&[], true)).await;
    for one in all.found().expect("machines").machines {
        let name = &one.machine.name;
        let mut record = record::Record::default();
        record.sizing.asks = Some(sizing::Asked {
            id: format!("size-up-{name}"),
            text: format!("Give {name} the size large?"),
            ..sizing::Asked::default()
        });
        record::save(one.provider, &one.machine, &record).expect("noted");
    }
    for names in [vec![], words(&["web", "off", "gone"])] {
        let which = Which::new(&names, names.is_empty());
        let asked = all_asked(&providers, &which).await.expect("asked");
        let mut lines: Vec<_> = asked.asks.iter().map(line).collect();
        lines.sort();
        let expected = ["gone", "off", "web"].map(|name| {
            format!("{name}\tsize-up-{name}\tpermission\t-\tGive {name} the size large?")
        });
        assert_eq!(lines, expected);
        assert_eq!(asked.problems.len(), 1, "{:?}", asked.problems);
        let text = serde_json::to_string(&asked).expect("json");
        let read: MachinesAsks = serde_json::from_str(&text).expect("asks");
        assert_eq!(read, asked);
    }
}

#[tokio::test]
async fn one_that_only_its_window_can_answer_is_no_silence() {
    let fleet = Fleet::new(["web", "gone"]);
    let mut hidden = asking("Tabs", "p1", "Run ls");
    hidden.asks.clear();
    fleet.agents("web", &[hidden.clone()]);
    fleet.write("gone", "unreachable", "");
    let fakes = fleet.fakes();
    let asked = all_asked(&fakes.providers(), &Which::new(&[], true)).await;
    let asked = asked.expect("asked");
    let text = serde_json::to_string(&asked).expect("json");
    let read: MachinesAsks = serde_json::from_str(&text).expect("asks");
    assert_eq!((read.version, &read), (MACHINE_STATUS_VERSION, &asked));
    let [ask] = &asked.asks[..] else {
        panic!("{asked:?}");
    };
    assert_eq!(
        (ask.session_id, &ask.ask),
        (Some(hidden.glance.session_id), &None)
    );
    assert!(line(ask).contains("only its own window can answer"));
    assert_eq!(asked.problems.len(), 1);
}

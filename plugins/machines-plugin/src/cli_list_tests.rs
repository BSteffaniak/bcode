use super::*;
use crate::{
    find::tests::{Fake, Fakes, machine},
    fleet::{Fleet, failed, finished, limited, session, working},
};
use bcode_session_models::{SessionActivityState, SessionGlanceOutcome};

#[tokio::test]
async fn a_list_that_may_not_be_whole_fails() {
    let mut stopped = machine("b", "web");
    stopped.state = MachineState::Stopped;
    let works = Fake {
        machines: vec![stopped],
        ..Fake::default()
    };
    let fails = Fake {
        fails: Some("API rate limit exceeded"),
        ..Fake::default()
    };
    let not_set_up = Fake {
        not_set_up: true,
        ..Fake::default()
    };
    for (other, is_whole) in [(fails, false), (not_set_up, true)] {
        let fakes = Fakes::new([("one", other), ("two", works.clone())]);
        for json in [true, false] {
            let providers = fakes.providers();
            assert_eq!(
                list(&providers, &Settings::default(), json).await.is_ok(),
                is_whole
            );
            assert_eq!(sessions(&providers, None, json).await.is_ok(), is_whole);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_list_tells_what_was_seen_last_by_the_rule_of_the_status() {
    let directory = tempfile::tempdir().expect("directory");
    record::use_directory(directory.path().join("machines"));
    let mut fleet = Fleet::new(["a-new", "b-again", "c-fixed", "d-off", "e-beside"]);
    fleet.agents("b-again", &[working("Now"), failed("Before", "cut off")]);
    fleet.agents("c-fixed", &[failed("Before", "cut off"), finished("After")]);
    // The one that failed worked beside the other.
    let mut beside = working("Now");
    beside.created_at_ms = Some(1);
    fleet.agents("e-beside", &[beside, failed("Before", "cut off")]);
    fleet.fake.machines[3].state = MachineState::Stopped;
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let provider = providers.all().await[0];
    for machine in [1, 2, 4].map(|at| &fleet.fake.machines[at]) {
        let looked = look::look(provider, machine, look::At::Agents, look::LIMIT).await;
        look::keep(provider, machine, &looked.expect("look"));
    }
    fakes.asked();
    let machines = all_machines(&providers).await.machines;
    let listed: Vec<_> = with_looks(machines)
        .into_iter()
        .map(|(_, machine, look)| (machine.name, look.map(|look| did(&look))))
        .collect();
    let told = |at: usize| (&*listed[at].0, listed[at].1.as_deref().unwrap_or_default());
    // The age is that of the look, not of what was seen.
    let seen = |at: usize, name: &str, does: &str| {
        let (machine, did) = told(at);
        assert_eq!(machine, name);
        assert!(did.starts_with(&format!(", {does}, seen ")), "{did}");
    };
    seen(0, "e-beside", "working and failed");
    // Nobody knows yet what is on this one, which may need somebody.
    assert_eq!(told(1), ("a-new", ""));
    seen(2, "c-fixed", "finished");
    seen(3, "b-again", "working");
    assert_eq!(told(4), ("d-off", ""));
    // It connects to none of them.
    assert!(!fakes.asked().iter().any(|it| it.ends_with(" reach")));
}

#[test]
fn the_panel_does_not_wait_for_the_daemon() {
    let registration = registration();
    let needs = |words: &[&str]| {
        let words = std::iter::once(&"machine").chain(words);
        let matches = (registration.command)().try_get_matches_from(words);
        (registration.requires_daemon)(&matches.expect("command"))
    };
    assert!(!needs(&[]) && !needs(&["claude-token", "--forget"]));
    assert!(needs(&["list"]) && needs(&["claude-token"]));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_at_a_usage_limit_is_not_listed_as_working() {
    let fleet = Fleet::new(["web"]);
    let outcome = SessionGlanceOutcome::UsageLimit {
        reason: None,
        until_ms: Some(now() * 1000 + 125 * 60_000 + 30_000),
        goes_on: false,
    };
    let running = [SessionActivityState::Running];
    let open = session("Open", &running, Some(outcome), 1);
    fleet.agents("web", &[working("Works"), open, limited("Waits", true)]);
    let fakes = fleet.fakes();
    let found = find_sessions(&fakes.providers(), Some("web")).await;
    let found = found.expect("sessions").running;
    let told = |title: &str| {
        let one = found
            .iter()
            .find(|one| one.session.display_title() == title);
        let one = one.expect("session");
        (
            one.label(),
            one.json()["doing"].clone(),
            one.json()["limit"]["goes_on"].clone(),
        )
    };
    let null = serde_json::Value::Null;
    // The `bcode` here does not tell what runs, so nothing is said of the first.
    assert_eq!(told("Works"), (None, null.clone(), null));
    let (label, doing, goes_on) = told("Open");
    assert_eq!(label.as_deref(), Some("at a usage limit, ends in 2h05m"));
    assert_eq!((doing, goes_on), ("limited".into(), false.into()));
    let label = told("Waits").0.expect("label");
    assert!(
        label.starts_with("waits for a usage limit, ends in 1h"),
        "{label}"
    );
}

#[tokio::test]
async fn sessions_that_wait_are_listed_while_their_machine_is_off() {
    let directory = tempfile::tempdir().expect("directory");
    record::use_directory(directory.path().join("machines"));
    let mut machines = ["rests", "off"].map(|name| machine(name, name));
    for machine in &mut machines {
        machine.state = MachineState::Stopped;
    }
    let fake = Fake {
        machines: machines.to_vec(),
        ..Fake::default()
    };
    let fakes = Fakes::new([("one", fake)]);
    let providers = fakes.providers();
    let provider = providers.all().await[0];
    let resting = |until| rest::Resting {
        until,
        sessions: vec![Limited {
            id: SessionId::new(),
            until,
        }],
        unconfirmed: false,
    };
    let until = now() + 60 * 60;
    let rests = Record {
        resting: Some(resting(until)),
        ..Record::default()
    };
    record::save(provider, &machines[0], &rests).expect("saved");
    // Its machine was deleted, and the work goes on elsewhere after the reset.
    let work = Work {
        provider: "one".to_owned(),
        machine: "gone".to_owned(),
        name: "gone".to_owned(),
        ..Work::default()
    };
    let moved = Record {
        work: Some(work.clone()),
        moving: Some(work::InUse::default()),
        ..rests
    };
    record::save_for(&work, &moved).expect("saved");

    for name in ["rests", "gone"] {
        let found = find_sessions(&providers, Some(name)).await;
        let found = found.expect("sessions");
        assert!(found.running.is_empty());
        let [(on, limited)] = &found.off[..] else {
            panic!("one session on {name}");
        };
        assert_eq!(on, name);
        let label = limit_label(&limited.state());
        assert!(label.starts_with("waits for a usage limit, ends in "));
        let mut json = serde_json::json!({});
        add_limit(&mut json, &limited.state());
        let limit = serde_json::json!({"until_ms": until * 1000, "goes_on": true});
        assert_eq!(
            json,
            serde_json::json!({"doing": "limited", "limit": limit})
        );
    }
    let off = find_sessions(&providers, Some("off")).await;
    assert_eq!(off.err().as_deref(), Some("off is stopped"));
    let all = find_sessions(&providers, None).await.expect("sessions");
    assert_eq!(all.off.len(), 2);
}

#[test]
fn settings_that_cannot_be_used_stop_only_commands_that_use_them() {
    let run = |words: &[&str]| {
        let words = std::iter::once(&"machine").chain(words);
        let command = Cli::try_parse_from(words).expect("command").command;
        let refused = Err("unknown field `not_yet`".to_owned());
        settings_for(&command.expect("one"), refused).is_ok()
    };
    for words in [
        &["claude-token"][..],
        &["list"],
        &["stop", "web"],
        &["queue", "release", "web"],
        &["settle"],
    ] {
        assert!(run(words), "{words:?}");
    }
    for words in [&["sync", "web"][..], &["create", "web"], &["open", "web"]] {
        assert!(!run(words), "{words:?}");
    }
}

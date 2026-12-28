//! Starts that wait, and those whose command ended.
use super::place_tests::{seller, size};
use super::several_tests::does_with;
use super::*;
use crate::{
    find::tests::{Attempts, Fake, Fakes, machine},
    fleet::Fleet,
    placement::{
        limits::Commitment,
        starts::{Clock, State},
    },
};

/// Takes tasks, and notes each.
const BCODE: &str = r#"#!/bin/sh
case "$*" in
*--help*) ;;
"session start "*)
    if [ -e "$HOME/refuses" ]; then cat "$HOME/refuses"; exit 1; fi
    { cat; echo; } >>"$HOME/tasks"
    echo '{"session_id":"6e1d0c1a-0a55-4a52-8a3c-0d9f6f3b7a10"}' ;;
esac
"#;

/// Machines that take tasks once a provider made them.
fn homes<const N: usize>(names: [&'static str; N]) -> Fleet {
    let mut fleet = Fleet::new(names);
    for name in names {
        fleet.program(name, "bcode", BCODE);
    }
    fleet.fake = Fake {
        reach: std::mem::take(&mut fleet.fake.reach),
        ..seller(vec![size("a", 4, 0.1)])
    };
    fleet
}

fn tasks(fleet: &Fleet, name: &str) -> String {
    std::fs::read_to_string(fleet.home(name).join("tasks")).unwrap_or_default()
}

/// A start with a task whose command ended when it was so far.
fn left(name: &str, state: State, change: impl FnOnce(&mut Start)) -> String {
    let mut start = Start {
        commitment: Commitment {
            provider: "one".to_owned(),
            awake: vec![(now(), now() + 7200)],
            keeps_disk: true,
            ..Commitment::default()
        },
        wanted: Some(Box::new(Create {
            name: Some(name.to_owned()),
            task: Some("Do it.".to_owned()),
            no_setup: true,
            ..Create::default()
        })),
        set_up: Some(SetUp::default()),
        ..Start::new(name, now())
    };
    if state != State::Chosen {
        start.ask(Clock::now(), None, true);
    }
    start.state = state;
    if matches!(state, State::Made | State::Giving) {
        start.machine = Some(name.to_owned());
    }
    change(&mut start);
    let id = start.id.clone();
    drop(
        Starts::here()
            .reserve(0, |_| ((), Some(start)))
            .expect("written"),
    );
    id
}

fn start(name: &str) -> Start {
    let mut starts = Starts::here().read().starts.into_iter();
    starts.rfind(|start| start.name == name).expect("start")
}

async fn does(fakes: &Fakes, words: &[&str]) -> Result<(), String> {
    does_with(&Settings::default(), fakes, words).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_whose_command_ended_is_finished_and_its_task_given_once() {
    let fleet = homes(["made", "asked", "giving", "chosen"]);
    let mut fakes = fleet.fakes();
    fakes.plugins.get_mut("one").expect("one").machines =
        vec![machine("made", "made"), machine("giving", "giving")];
    left("made", State::Made, |_| {});
    let asked = left("asked", State::Asked, |_| {});
    fakes.appear("one", &asked, machine("asked", "asked"));
    left("giving", State::Giving, |_| {});
    left("chosen", State::Chosen, |_| {});
    assert!(Starts::here().need_care(now()));
    for _ in 0..3 {
        assert_eq!(does(&fakes, &["settle"]).await, Ok(()));
    }
    for name in ["made", "asked"] {
        assert_eq!(tasks(&fleet, name), "Do it.\n", "{name}");
        let start = start(name);
        assert_eq!((start.state, start.wanted.is_none()), (State::Done, true));
    }
    // Nobody knows whether an agent has it.
    assert_eq!(tasks(&fleet, "giving"), "");
    let told: BTreeMap<_, _> = Starts::here().notes().into_iter().collect();
    assert!(
        told["giving"].contains("does not send it twice"),
        "{told:?}"
    );
    assert!(told["made"].contains("has the task"), "{told:?}");
    assert_eq!(Starts::here().notes(), [], "it is told once");
    // The provider was not asked for this one, so that there is nothing to go on with.
    assert_eq!(start("chosen").state, State::Refused);
    assert_eq!(fakes.changes(), Vec::<String>::new());
    assert!(!Starts::here().need_care(now()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_that_cannot_be_finished_alone_waits_for_the_user() {
    let fleet = homes(["web"]);
    let mut fakes = fleet.fakes();
    fakes.plugins.get_mut("one").expect("one").machines = vec![machine("web", "web")];
    let id = left("web", State::Made, |_| {});
    let refuses = r#"{"error":"nobody is signed in","message_may_have_arrived":false}"#;
    fleet.write("web", "refuses", refuses);
    let settle = async || does(&fakes, &["settle"]).await.expect("settled");
    settle().await;
    settle().await;
    assert_eq!(start("web").tries, 1, "the next try takes a moment");
    let file = Starts::here().directory().join(format!("{id}.json"));
    let earlier = |start: &mut Start| start.tried -= 100;
    let mut kept = start("web");
    earlier(&mut kept);
    std::fs::write(&file, serde_json::to_string(&kept).expect("start")).expect("written");
    settle().await;
    let kept = start("web");
    assert_eq!((kept.state, kept.tries), (State::Made, 2));
    assert!(kept.note.expect("note").contains("nobody is signed in"));
    assert!(
        !Starts::here().need_care(now()),
        "the user has to see to it"
    );
    // Its task is still there, and is given once the reason is gone.
    assert!(does(&fakes, &["queue", "start", "web"]).await.is_err());
    std::fs::remove_file(fleet.home("web").join("refuses")).expect("removed");
    assert_eq!(does(&fakes, &["queue", "start", "web"]).await, Ok(()));
    assert_eq!(tasks(&fleet, "web"), "Do it.\n");
    assert!(does(&fakes, &["queue", "start", "web"]).await.is_err());
    assert_eq!(start("web").state, State::Done);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_that_is_given_up_leaves_no_machine() {
    let fleet = homes(["made", "asked", "late", "giving"]);
    let mut fakes = fleet.fakes();
    let one = fakes.plugins.get_mut("one").expect("one");
    one.machines = vec![machine("made", "made")];
    one.attempts = Attempts::Kept;
    left("chosen", State::Chosen, |_| {});
    left("made", State::Made, |_| {});
    left("giving", State::Giving, |_| {});
    let asked = left("asked", State::Asked, |_| {});
    let late = left("late", State::Asked, |_| {});
    fakes.appear("one", &asked, machine("asked", "asked"));
    for name in ["chosen", "made", "asked", "late"] {
        assert_eq!(does(&fakes, &["queue", "cancel", name]).await, Ok(()));
    }
    for name in ["chosen", "made", "asked"] {
        assert_eq!(start(name).state, State::Cancelled, "{name}");
    }
    assert_eq!(fakes.changes(), ["delete made", "delete asked"]);
    // It shows up later.
    fakes.appear("one", &late, machine("late", "late"));
    assert_eq!(does(&fakes, &["settle"]).await, Ok(()));
    assert_eq!(start("late").state, State::Cancelled);
    assert_eq!(fakes.changes(), ["delete late"]);
    assert!(
        ["made", "asked", "late"]
            .iter()
            .all(|name| tasks(&fleet, name).is_empty())
    );
    for name in ["giving", "made", "nothing"] {
        assert!(does(&fakes, &["queue", "cancel", name]).await.is_err());
    }
}

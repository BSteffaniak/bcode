//! Starts that wait, and those whose command ended.
use super::place_tests::{full, seller, size};
use super::several_tests::{does_with, exits_with};
use super::*;
use crate::{
    ending::tests::ANSWER,
    find::tests::{Attempts, Fake, Fakes, machine},
    fleet::Fleet,
    placement::{
        limits::Commitment,
        limits::Later,
        starts::{Clock, State},
    },
    sign_ins::{
        found,
        place::tests::{Agent, Both},
    },
};
use bcode_machine_models::{QueuedState, Refused};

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
pub(super) fn homes<const N: usize>(names: [&'static str; N]) -> Fleet {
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

pub(super) fn tasks(fleet: &Fleet, name: &str) -> String {
    std::fs::read_to_string(fleet.home(name).join("tasks")).unwrap_or_default()
}

/// A start with a task whose command ended when it was so far.
pub(super) fn left(name: &str, state: State, change: impl FnOnce(&mut Start)) -> String {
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

pub(super) fn start(name: &str) -> Start {
    let mut starts = Starts::here().read().starts;
    starts.retain(|start| start.name == name);
    // Those that made nothing stay as records, or were tried once more.
    starts.sort_by_key(|start| (start.state != State::Refused, start.again.is_none()));
    starts.pop().expect("start")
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

#[tokio::test]
async fn a_command_that_ends_while_somebody_signs_in_leaves_no_task_to_the_background() {
    let agent = Agent::made_there("touch ~/.agent-asks && sleep 5", Some("[ -e ~/.agent-in ]"));
    let fleet = Fleet::new(["web"]);
    fleet.program("web", "bcode", BCODE);
    let both = Both::new(&agent, &fleet);
    let mut providers = both.providers();
    providers.offers_there = true;
    let provider = providers.wanted("one").await.expect("provider");
    let machine = machine("web", "web");
    left("web", State::Made, |_| {});
    let (host, plugins) = providers.sign_ins();
    let found = found::ask(host, plugins).await.sign_ins.remove(0);
    let lacks = String::new();
    provider.offer_later(
        "web",
        there::ToOffer {
            found,
            own: None,
            lacks,
            is_private: false,
        },
    );
    let mut made = Made {
        provider,
        machine,
        claim: None,
        is_again: false,
        keeps: false,
        held: Starts::here().left("web"),
    };
    assert!(made.held.is_some());
    let settings = Settings::default();
    ANSWER.set(Some("\n"));
    let asks = async {
        while !fleet.home("web").join(".agent-asks").exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::select! {
        given = made.give(&settings, AgentConfig::default(), "Do it.", None) => {
            panic!("it ended: {given:?}");
        }
        () = asks => {}
    }
    ANSWER.set(None);
    drop(made);
    let client = BcodeClient::default_endpoint_without_runtime_context();
    queue::look(&client, &providers, &settings).await;
    assert_eq!(tasks(&fleet, "web"), "");
    assert_eq!(start("web").state, State::Done);
    let notes = Starts::here().notes();
    assert!(notes[0].1.contains("no agent has the task"), "{notes:?}");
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

/// Change what is noted of a start.
pub(super) fn change(name: &str, change: impl FnOnce(&mut Start)) {
    let mut start = start(name);
    change(&mut start);
    let file = Starts::here()
        .directory()
        .join(format!("{}.json", start.id));
    std::fs::write(file, serde_json::to_string(&start).expect("start")).expect("written");
}

/// Time goes by for one that waits.
fn later(name: &str, seconds: u64) {
    change(name, |start| {
        start.at -= seconds;
        start.waits.as_mut().expect("waits").looked -= seconds;
    });
}

/// Whether the service has a place.
fn has_room(fakes: &mut Fakes, has_room: bool) {
    let mut room = full();
    room.pools[0].used = Some(if has_room { 0.0 } else { 20.0 });
    placement::told::forget_room("one");
    fakes.plugins.get_mut("one").expect("one").room = Some(room);
}

/// Rules with one target, which has this.
fn near(rule: &str) -> Settings {
    Settings::of(&format!(
        "target = \"near\"\n[placement.targets.near]\nprovider = \"one\"\n{rule}"
    ))
}

/// A start in the queue that asks for a machine of this name, with a task.
async fn waits(settings: &Settings, fakes: &Fakes, words: &[&str]) {
    let words = [&["create", "--no-setup"], words].concat();
    assert_eq!(exits_with(settings, fakes, &words).await, Ok(WAITS));
}

/// Have the background look, as several processes at once.
pub(super) async fn looks(settings: &Settings, fakes: &Fakes) {
    let words = &["settle"];
    let (one, two, three) = tokio::join!(
        Box::pin(does_with(settings, fakes, words)),
        Box::pin(does_with(settings, fakes, words)),
        Box::pin(does_with(settings, fakes, words)),
    );
    assert_eq!((one, two, three), (Ok(()), Ok(()), Ok(())));
}

fn queue_now() -> Vec<String> {
    let queue = queue::view(&Starts::here().read(), now()).starts;
    let waiting = queue.into_iter();
    let waiting = waiting.filter(|one| one.state == QueuedState::Waiting);
    waiting.map(|one| one.name).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn what_waits_begins_by_itself_in_order_and_once() {
    let fleet = homes(["web", "api"]);
    let mut fakes = fleet.fakes();
    let settings = near("");
    has_room(&mut fakes, false);
    let give = async |name: &str| {
        // `create` gives a task only to a machine that it set up.
        waits(&settings, &fakes, &[name]).await;
        change(name, |start| {
            start.wanted.as_mut().expect("wanted").task = Some(format!("Do {name}."));
        });
    };
    give("web").await;
    give("api").await;
    assert_eq!(queue_now(), ["web", "api"]);
    let view = queue::view(&Starts::here().read(), now());
    assert_eq!(view.starts[0].task.as_deref(), Some("Do web."));
    assert!(view.starts[0].waits_for[0].why.contains("20 of 20"));
    assert_eq!(does_with(&settings, &fakes, &["queue"]).await, Ok(()));
    assert_eq!(does_with(&settings, &fakes, &["list"]).await, Ok(()));
    // Its name is taken, and nothing is reserved for it.
    let twice = does_with(&settings, &fakes, &["create", "web"]).await;
    assert!(twice.expect_err("taken").contains("waits in the queue"));
    assert_eq!(Starts::here().read().commitments(), []);

    // Too early, and then still without a place.
    has_room(&mut fakes, true);
    looks(&settings, &fakes).await;
    assert_eq!(queue_now(), ["web", "api"]);
    has_room(&mut fakes, false);
    later("web", 70);
    later("api", 70);
    fakes.asked();
    looks(&settings, &fakes).await;
    assert_eq!(queue_now(), ["web", "api"]);
    let asked = fakes.asked();
    assert!(asked.contains(&"plugin.one room".to_owned()), "{asked:?}");
    let pause = |name| start(name).waits.expect("waits").pause;
    assert_eq!((pause("web"), pause("api")), (120, 120), "asked less often");

    has_room(&mut fakes, true);
    later("web", 130);
    later("api", 130);
    for _ in 0..3 {
        looks(&settings, &fakes).await;
    }
    assert_eq!(fakes.changes(), ["create web None", "create api None"]);
    for name in ["web", "api"] {
        assert_eq!(tasks(&fleet, name), format!("Do {name}.\n"));
        assert_eq!(start(name).state, State::Done);
    }
    assert!(queue_now().is_empty() && !Starts::here().need_care(now()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_that_waited_begins_once_whenever_its_process_ends() {
    let fleet = homes(["chosen", "asked", "made", "lost"]);
    let mut fakes = fleet.fakes();
    let settings = near("");
    has_room(&mut fakes, true);
    let waited = |start: &mut Start| {
        start.waits = Some(Waits {
            looked: now(),
            pause: 60,
            ..Waits::default()
        });
    };
    left("chosen", State::Chosen, waited);
    let asked = left("asked", State::Asked, waited);
    left("made", State::Made, waited);
    // The answer was lost, and there is no machine.
    left("lost", State::Asked, |start| {
        waited(start);
        let attempt = start.attempt.as_mut().expect("attempt");
        attempt.asked.steady -= 2000;
        attempt.create_before -= 2000;
    });
    fakes.appear("one", &asked, machine("asked", "asked"));
    let one = fakes.plugins.get_mut("one").expect("one");
    one.machines = vec![machine("made", "made")];
    looks(&settings, &fakes).await;
    for _ in 0..3 {
        looks(&settings, &fakes).await;
    }
    for name in ["chosen", "asked", "made", "lost"] {
        assert_eq!(tasks(&fleet, name), "Do it.\n", "{name}");
        assert_eq!(start(name).state, State::Done);
    }
    let mut made = fakes.changes();
    made.sort();
    assert_eq!(made, ["create chosen None", "create lost None"]);
}

/// So much time went by that a machine would be in the list of its provider.
pub(super) fn is_shown_by_now(name: &str) {
    change(name, |start| {
        start.since.steady -= 2000;
        start.since.wall -= 2000;
    });
}

/// How a start is shown, with what is said of it.
fn shown(name: &str) -> (QueuedState, String) {
    let queue = queue::view(&Starts::here().read(), now());
    let mut starts = queue.starts.into_iter();
    let one = starts.rfind(|one| one.name == name).expect("start");
    (one.state, one.problem.unwrap_or_default())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_queued_start_whose_machine_is_unclear_is_tried_once_more() {
    let fleet = homes(["web", "api"]);
    let mut fakes = fleet.fakes();
    let settings = near("");
    has_room(&mut fakes, false);
    for name in ["web", "api"] {
        waits(&settings, &fakes, &[name]).await;
        change(name, |start| {
            start.wanted.as_mut().expect("wanted").task = Some("Do it.".to_owned());
        });
        later(name, 70);
    }
    has_room(&mut fakes, true);
    let one = fakes.plugins.get_mut("one").expect("one");
    one.attempts = Attempts::Unknown;
    one.create_fails = 3;
    looks(&settings, &fakes).await;
    for name in ["web", "api"] {
        let (state, why) = shown(name);
        assert_eq!(state, QueuedState::Unclear);
        assert!(why.contains("tried once more"), "{why}");
        assert_eq!(start(name).state, State::Asked);
    }
    assert!(Starts::here().need_care(now()), "somebody has to try it");
    // Too early: it may still show up.
    looks(&settings, &fakes).await;
    assert_eq!(fakes.changes(), Vec::<String>::new());
    let ids = ["web", "api"].map(|name| start(name).id);
    for name in ["web", "api"] {
        is_shown_by_now(name);
    }
    looks(&settings, &fakes).await;
    // One is made now, and the other one failed again.
    let given = ["web", "api"].map(|name| tasks(&fleet, name));
    assert_eq!(given.concat(), "Do it.\n");
    assert_eq!(fakes.changes().len(), 1);
    let starts = Starts::here().read().starts;
    assert_eq!(starts.len(), 4);
    let of = |id: &String| starts.iter().find(|start| start.id == *id).expect("start");
    assert!(
        ids.iter()
            .all(|id| of(id).wanted.is_none() && of(id).counts()),
        "limits still count what may be there"
    );
    // That one is left to the user, however long it takes.
    let left = if given[0].is_empty() { "web" } else { "api" };
    let is_left = |start: &&Start| start.name == left && start.may_try_again();
    let id = starts.iter().find(is_left).expect("left").id.clone();
    let file = Starts::here().directory().join(format!("{id}.json"));
    let mut second = of(&id).clone();
    second.since.steady -= 2000;
    std::fs::write(file, serde_json::to_string(&second).expect("start")).expect("written");
    looks(&settings, &fakes).await;
    assert_eq!(fakes.changes(), Vec::<String>::new());
    assert!(!Starts::here().need_care(now()));
    let words = ["queue", "start", &id];
    assert_eq!(exits_with(&settings, &fakes, &words).await, Ok(0));
    assert_eq!(tasks(&fleet, left), "Do it.\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_whose_machine_may_be_there_is_not_tried_again_and_can_be_given_up() {
    let mut fake = seller(vec![size("a", 4, 0.1)]);
    fake.attempts = Attempts::Unknown;
    fake.create_fails = 9;
    let mut fakes = Fakes::new([("one", fake)]);
    let settings = Settings::default();
    // Whoever is told at once decides, so that nothing begins by itself.
    let words = ["create", "--no-setup", "told"];
    let error = exits_with(&settings, &fakes, &words).await;
    assert!(error.expect_err("unclear").contains("Nobody knows"));
    assert!(!Starts::here().need_care(now()));
    let unclear = |start: &mut Start| {
        start.attempt = None;
        start.waits = Some(Waits::default());
    };
    for name in ["there", "none", "free"] {
        left(name, State::Asked, unclear);
    }
    fakes.changes();
    let words = ["queue", "start", "there"];
    let error = exits_with(&settings, &fakes, &words).await;
    assert!(error.expect_err("early").contains("tried once more"));
    let one = fakes.plugins.get_mut("one").expect("one");
    one.machines = vec![machine("m1", "there")];
    is_shown_by_now("there");
    looks(&settings, &fakes).await;
    assert_eq!(fakes.changes(), Vec::<String>::new());
    let (state, why) = shown("there");
    assert!(state == QueuedState::Unclear && why.contains("which may be the one"));
    for name in ["there", "none"] {
        let words = ["queue", "cancel", name];
        assert_eq!(does_with(&settings, &fakes, &words).await, Ok(()));
        let start = start(name);
        assert!(start.wanted.is_none() && start.counts());
        assert!(does_with(&settings, &fakes, &words).await.is_err());
    }
    // The user looked, and says that there is none.
    assert_eq!(release("free"), Ok(true));
    assert_eq!(queue_now(), ["free"], "its task is not lost");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_service_that_is_full_is_waited_for_with_a_new_attempt() {
    let mut fake = seller(vec![size("a", 4, 0.1)]);
    fake.refuses = Some(Refused::Full);
    let mut fakes = Fakes::new([("one", fake)]);
    let settings = Settings::default();
    waits(&settings, &fakes, &["full1"]).await;
    let id = start("full1").id;
    later("full1", 70);
    looks(&settings, &fakes).await;
    assert_eq!(queue_now(), ["full1"]);
    assert_eq!(start("full1").attempt, None);
    // Another reason is told at once.
    fakes.plugins.get_mut("one").expect("one").refuses = Some(Refused::Impossible);
    let words = ["create", "--no-setup", "full2"];
    let error = exits_with(&settings, &fakes, &words).await;
    assert!(error.expect_err("impossible").contains("it says no"));
    fakes.plugins.get_mut("one").expect("one").refuses = None;
    later("full1", 130);
    looks(&settings, &fakes).await;
    assert_eq!(fakes.changes(), ["create full1 None"]);
    assert_eq!(start("full1").id, id);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_what_passes_by_itself_is_waited_for() {
    let fakes = Fakes::new([("one", seller(vec![size("a", 4, 0.5)]))]);
    let create = async |settings: &Settings, words: &[&str]| {
        let words = [&["create", "--no-setup"], words].concat();
        exits_with(settings, &fakes, &words).await
    };
    // Half of what two hours cost is too much already, as a new month may begin meanwhile.
    let dear = near("limits = [{ most = 3, urgent = 2.6, unit = \"USD\", per = \"month\" }]");
    let error = create(&dear, &["only1"]).await.expect_err("too dear");
    assert!(error.contains("`--urgent` may use those"), "{error}");
    // More than that in one month, also when the next one begins meanwhile.
    let error = create(&dear, &["only1", "--hours", "40"]).await;
    let error = error.expect_err("too dear");
    assert!(
        error.contains(" alone") && !error.contains("--urgent"),
        "{error}"
    );
    let elsewhere = near("repositories = [\"github.com/nobody/*\"]");
    assert!(create(&elsewhere, &["only1"]).await.is_err());
    // Both have to pass, and one never does.
    let both = near("within_plan = true\nlimits = [{ most = 1, unit = \"machines\" }]");
    assert!(create(&both, &["only1"]).await.is_err());
    let fails =
        near("limits = [{ most = 1, unit = \"machines\" }]\n[placement]\nwhen_full = \"fail\"");
    assert_eq!(create(&fails, &["only1"]).await, Ok(0));
    assert!(create(&fails, &["only2"]).await.is_err());
    assert_eq!(queue_now(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_period_a_machine_that_ends_and_new_settings_let_it_begin() {
    let fakes = Fakes::new([("one", seller(vec![size("a", 4, 0.5)]))]);
    let day = near("limits = [{ most = 2, unit = \"hours\", per = \"day\" }]");
    let create = async |settings: &Settings, name: &str| {
        let words = ["create", "--no-setup", "--hours", "2", name];
        exits_with(settings, &fakes, &words).await
    };
    // Two hours may reach into the next day, which is a period of its own.
    assert_eq!(create(&day, "per1").await, Ok(0));
    assert_eq!(create(&day, "per2").await, Ok(WAITS));
    let until = |name: &str| match start(name).waits.expect("waits").at[0].later {
        Later::Period { until } => until,
        other => panic!("{other:?}"),
    };
    assert!(until("per2") > now());
    looks(&day, &fakes).await;
    assert_eq!(queue_now(), ["per2"], "nothing changed");
    // The next day.
    change("per1", |start| {
        for span in &mut start.commitment.awake {
            *span = (span.0 - 3 * 86_400, span.1 - 3 * 86_400);
        }
    });
    change("per2", |start| {
        let waits = start.waits.as_mut().expect("waits");
        waits.looked -= 100;
        waits.at[0].later = Later::Period { until: now() - 10 };
    });
    looks(&day, &fakes).await;
    assert_eq!(start("per2").state, State::Done);

    // The limit is of machines at once now.
    let few = near("limits = [{ most = 1, unit = \"machines\" }]");
    assert_eq!(create(&few, "per3").await, Ok(WAITS));
    looks(&few, &fakes).await;
    assert_eq!(queue_now(), ["per3"]);
    later("per3", 5);
    let view = queue::view(&Starts::here().read(), now()).starts;
    assert_eq!(view[0].expected_after.as_deref(), Some("per2"));
    assert_eq!(
        does_with(&few, &fakes, &["delete", "per2", "--yes"]).await,
        Ok(())
    );
    looks(&few, &fakes).await;
    assert_eq!(start("per3").state, State::Done);

    assert_eq!(create(&few, "per4").await, Ok(WAITS));
    let more = near("limits = [{ most = 2, unit = \"machines\" }]");
    later("per4", 70);
    looks(&more, &fakes).await;
    assert_eq!(start("per4").state, State::Done);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_does_not_begin_by_itself_after_a_day() {
    let mut fakes = Fakes::new([("one", seller(vec![size("a", 4, 0.1)]))]);
    let settings = near("");
    has_room(&mut fakes, false);
    for name in ["old", "month", "new"] {
        waits(&settings, &fakes, &[name]).await;
    }
    // Whatever it waits for.
    change("month", |start| {
        let until = now() - 10;
        start.waits.as_mut().expect("waits").at[0].later = Later::Period { until };
    });
    for name in ["old", "month"] {
        later(name, 25 * 3600);
    }
    later("new", 23 * 3600);
    has_room(&mut fakes, true);
    looks(&settings, &fakes).await;
    assert_eq!(fakes.changes(), ["create new None"]);
    assert!(!Starts::here().need_care(now()), "nothing begins any more");
    for name in ["old", "month"] {
        let (state, why) = shown(name);
        assert_eq!(state, QueuedState::Expired);
        for command in ["start", "cancel"] {
            let command = format!("bcode machine queue {command} {name}");
            assert!(why.contains(&command), "{why}");
        }
    }
    let view = queue::view(&Starts::here().read(), now());
    assert!(queue::shown(&view, false).contains("does not begin any more"));
    // Also when nobody looked since, as while this computer was off.
    change("old", |start| {
        start.waits.as_mut().expect("waits").over = None;
    });
    assert_eq!(does_with(&settings, &fakes, &["list"]).await, Ok(()));
    assert_eq!(shown("old").0, QueuedState::Expired);
    // The next command says so once.
    let told = Starts::here().notes().into_iter();
    let told = told.filter(|(_, note)| note.contains("too long"));
    assert_eq!(told.count(), 2);
    assert_eq!(Starts::here().notes(), []);
    let twice = does_with(&settings, &fakes, &["create", "old"]).await;
    assert!(twice.is_err(), "it still has its name");
    let first = ["queue", "move", "old", "--first"];
    assert!(does_with(&settings, &fakes, &first).await.is_err());
    // It waits for as long again once the user says so.
    fakes.plugins.get_mut("one").expect("one").refuses = Some(Refused::Full);
    let words = ["queue", "start", "old"];
    assert_eq!(exits_with(&settings, &fakes, &words).await, Ok(WAITS));
    assert_eq!(queue_now(), ["old"]);
    later("old", 130);
    fakes.plugins.get_mut("one").expect("one").refuses = None;
    looks(&settings, &fakes).await;
    assert_eq!(start("old").state, State::Done);
    let words = ["queue", "cancel", "month"];
    assert_eq!(does_with(&settings, &fakes, &words).await, Ok(()));
    assert_eq!(start("month").state, State::Cancelled);

    // As it is configured, also for a command that waits.
    let few = "limits = [{ most = 1, unit = \"machines\" }]\n[placement]\nwait_hours = 0.0001";
    let few = near(few);
    let words = ["create", "--no-setup", "here", "--wait"];
    let error = exits_with(&few, &fakes, &words).await;
    assert!(error.expect_err("too long").contains("`wait_hours`"));
    assert_eq!(start("here").state, State::Cancelled);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_clock_that_was_ahead_holds_nothing_up() {
    let fleet = homes(["made"]);
    let mut fakes = fleet.fakes();
    let settings = near("");
    has_room(&mut fakes, false);
    waits(&settings, &fakes, &["ahead"]).await;
    change("ahead", |start| {
        start.at += 90_000;
        let waits = start.waits.as_mut().expect("waits");
        waits.looked += 90_000;
        waits.pause = 900;
    });
    has_room(&mut fakes, true);
    fakes.plugins.get_mut("one").expect("one").machines = vec![machine("made", "made")];
    left("made", State::Made, |start| {
        start.tries = 1;
        start.tried = now() + 90_000;
    });
    looks(&settings, &fakes).await;
    for name in ["ahead", "made"] {
        assert_eq!(start(name).state, State::Done, "{name}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_place_that_was_typed_passes_no_limit_in_the_background() {
    let mut fakes = Fakes::new([("one", seller(vec![size("a", 4, 0.1)]))]);
    let few = near("limits = [{ most = 1, unit = \"machines\" }]");
    has_room(&mut fakes, true);
    let create = async |fakes: &Fakes, name: &str| {
        let words = ["create", "--no-setup", name, "--on", "near"];
        exits_with(&few, fakes, &words).await
    };
    assert_eq!(create(&fakes, "on1").await, Ok(0));
    assert_eq!(
        create(&fakes, "on2").await,
        Ok(0),
        "whoever types it means it"
    );
    let refuses = |fakes: &mut Fakes, why| {
        fakes.plugins.get_mut("one").expect("one").refuses = why;
    };
    refuses(&mut fakes, Some(Refused::Full));
    assert_eq!(create(&fakes, "on3").await, Ok(WAITS));
    later("on3", 70);
    refuses(&mut fakes, None);
    looks(&few, &fakes).await;
    assert_eq!(queue_now(), ["on3"]);
    let why = &start("on3").waits.expect("waits").at[0].why;
    assert!(why.contains("the limit is 1 machines"), "{why}");
    let words = ["queue", "start", "on3"];
    assert_eq!(exits_with(&few, &fakes, &words).await, Ok(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_that_was_renamed_and_deleted_is_not_told_about() {
    let fleet = homes(["web", "api"]);
    let mut fakes = fleet.fakes();
    let one = fakes.plugins.get_mut("one").expect("one");
    one.machines = vec![machine("web", "web"), machine("api", "api")];
    // Their commands ended, with something left to do for one of them.
    left("web", State::Made, |start| start.wanted = None);
    left("api", State::Made, |_| {});
    let starts = Starts::here();
    for (id, name) in [("web", "web2"), ("api", "api2")] {
        starts.is_now("one", id, id, name).expect("renamed");
        starts.is_gone("one", id, now()).expect("deleted");
    }
    assert!(!starts.need_care(now()) && !starts.has_left(now()));
    for _ in 0..2 {
        let providers = fakes.providers();
        starts.settle(&providers, false).await;
        assert_eq!(starts.notes(), []);
    }
    for name in ["web2", "api2"] {
        let start = start(name);
        assert_eq!((start.state, start.wanted.is_none()), (State::Done, true));
    }
    assert_eq!(fakes.changes(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn urgent_work_and_what_the_user_moves_go_first() {
    let mut fakes = Fakes::new([("one", seller(vec![size("a", 4, 0.1)]))]);
    let settings = near("");
    has_room(&mut fakes, false);
    for words in [&["o1"][..], &["o2"], &["o3", "--urgent"], &["o4"]] {
        waits(&settings, &fakes, words).await;
    }
    assert_eq!(queue_now()[0], "o3");
    for name in ["o4", "o2"] {
        let words = ["queue", "move", name, "--first"];
        assert_eq!(does_with(&settings, &fakes, &words).await, Ok(()));
    }
    assert_eq!(queue_now(), ["o2", "o4", "o3", "o1"]);
    let gone = does_with(&settings, &fakes, &["queue", "cancel", "o4"]).await;
    assert_eq!(gone, Ok(()));
    assert!(
        does_with(&settings, &fakes, &["queue", "move", "o4", "--first"])
            .await
            .is_err()
    );
    has_room(&mut fakes, true);
    for name in ["o1", "o2", "o3"] {
        later(name, 70);
    }
    looks(&settings, &fakes).await;
    let made = fakes.changes();
    assert_eq!(made, ["create o2 None", "create o3 None", "create o1 None"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_large_start_is_passed_by_small_ones_but_not_for_ever() {
    let mut fakes = Fakes::new([("one", seller(vec![size("a", 4, 0.1)]))]);
    let settings = near("");
    let free = |fakes: &mut Fakes, takes: f64| {
        let mut room = full();
        room.pools[0].used = Some(14.0);
        room.pools[0].takes = takes;
        placement::told::forget_room("one");
        fakes.plugins.get_mut("one").expect("one").room = Some(room);
    };
    // The service counts processors, and this one needs eight of the six that are free.
    free(&mut fakes, 8.0);
    waits(&settings, &fakes, &["large"]).await;
    free(&mut fakes, 1.0);
    let small = async |fakes: &Fakes, name: &str| {
        exits_with(&settings, fakes, &["create", "--no-setup", name]).await
    };
    assert_eq!(small(&fakes, "small1").await, Ok(0));
    later("large", 3700);
    free(&mut fakes, 8.0);
    looks(&settings, &fakes).await;
    assert_eq!(queue_now(), ["large"], "there is no place for it yet");
    free(&mut fakes, 1.0);
    assert_eq!(small(&fakes, "small2").await, Ok(WAITS));
    let why = &start("small2").waits.expect("waits").at[0].why;
    assert!(why.contains("for large, which has waited"), "{why}");
    // Whoever types the place means it.
    let words = ["create", "--no-setup", "small3", "--on", "near"];
    assert_eq!(exits_with(&settings, &fakes, &words).await, Ok(0));
    // One that waits for a period holds nobody up.
    change("large", |start| {
        let until = now() + 9000;
        start.waits.as_mut().expect("waits").at[0].later = Later::Period { until };
    });
    assert_eq!(small(&fakes, "small4").await, Ok(0));
}

async fn wait_until_queued(name: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while queue_now() != [name] {
        assert!(
            tokio::time::Instant::now() < deadline,
            "{name} never queued; queue={:?}",
            queue_now()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_that_waits_gives_its_place_up_when_it_ends() {
    let mut fakes = Fakes::new([("one", seller(vec![size("a", 4, 0.1)]))]);
    let settings = near("");
    has_room(&mut fakes, false);
    let words = ["create", "--no-setup", "here1", "--wait"];
    {
        let waits = exits_with(&settings, &fakes, &words);
        tokio::select! {
            ended = waits => panic!("it did not wait: {ended:?}"),
            () = wait_until_queued("here1") => {}
        }
    }
    // As when its process is gone.
    looks(&settings, &fakes).await;
    assert_eq!(start("here1").state, State::Cancelled);
    assert!(!Starts::here().need_care(now()));

    // The background leaves one alone whose command is there, and the command goes on by itself.
    let words = ["create", "--no-setup", "here2", "--wait"];
    let waits = exits_with(&settings, &fakes, &words);
    let others = async {
        wait_until_queued("here2").await;
        looks(&settings, &fakes).await;
        assert_eq!(queue_now(), ["here2"]);
        does_with(&settings, &fakes, &["queue", "cancel", "here2"]).await
    };
    let (ended, cancelled) = tokio::join!(waits, others);
    assert_eq!(cancelled, Ok(()));
    assert!(ended.expect_err("given up").contains("cancelled"));
    assert_eq!(fakes.changes(), Vec::<String>::new());

    let few = near("limits = [{ most = 1, unit = \"machines\" }]");
    has_room(&mut fakes, true);
    let first = exits_with(&few, &fakes, &["create", "--no-setup", "first"]).await;
    assert_eq!(first, Ok(0));
    let words = ["create", "--no-setup", "here3", "--wait"];
    let waits = exits_with(&few, &fakes, &words);
    let others = async {
        wait_until_queued("here3").await;
        does_with(&few, &fakes, &["delete", "first", "--yes"]).await
    };
    assert_eq!(tokio::join!(waits, others), (Ok(0), Ok(())));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_user_starts_one_past_a_limit_and_an_agent_does_not() {
    let fakes = Fakes::new([("one", seller(vec![size("a", 4, 0.1)]))]);
    let few = near("limits = [{ most = 1, unit = \"machines\" }]");
    let words = ["create", "--no-setup", "now1"];
    assert_eq!(exits_with(&few, &fakes, &words).await, Ok(0));
    waits(&few, &fakes, &["now2"]).await;
    change("now2", |start| {
        start.wanted.as_mut().expect("wanted").by.is_agent = true;
    });
    let start_now = async || exits_with(&few, &fakes, &["queue", "start", "now2"]).await;
    assert_eq!(start_now().await, Ok(WAITS));
    change("now2", |start| {
        start.wanted.as_mut().expect("wanted").by.is_agent = false;
    });
    assert_eq!(start_now().await, Ok(0));
    assert_eq!(start("now2").state, State::Done);
    assert!(start_now().await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn what_the_background_cannot_do_is_told_and_waits_on() {
    let mut fakes = Fakes::new([("one", seller(vec![size("a", 4, 0.1)]))]);
    has_room(&mut fakes, false);
    waits(&near(""), &fakes, &["odd"]).await;
    later("odd", 70);
    // Its profile is no longer in the settings.
    change("odd", |start| {
        start.wanted.as_mut().expect("wanted").fresh.profile = Some("gone".to_owned());
    });
    has_room(&mut fakes, true);
    looks(&near(""), &fakes).await;
    let view = queue::view(&Starts::here().read(), now());
    let problem = view.starts[0].problem.as_deref().expect("problem");
    assert!(problem.contains("gone"), "{problem}");
    assert!(queue::shown(&view, false).contains("queue start odd"));
    let again = near("[profiles.gone]");
    later("odd", 130);
    looks(&again, &fakes).await;
    assert_eq!(start("odd").state, State::Done);
}

fn boats(fleet: &Fleet) -> Fakes {
    let fake = fleet
        .fake
        .clone()
        .offering(&[Ability::Create, Ability::SetupDiskProbe]);
    Fakes::new([("boat", fake)])
}

#[tokio::test]
async fn boat_handoff_waits_for_disk_and_never_replays_work() {
    let fleet = Fleet::new(["pilot"]);
    fleet.program("pilot", "bcode", BCODE);
    let home = fleet.home("pilot");
    let runs = home.join(".local/state/bcode/runs");
    std::fs::create_dir_all(&runs).unwrap();
    std::fs::write(runs.join("existing"), "keep").unwrap();
    // A deferred layer writes until the disk is full. Even with free blocks,
    // a delayed write error can still be reported when the probe is flushed.
    fleet.program(
        "pilot",
        "df",
        r#"#!/bin/sh
if test -e "$HOME/full"; then echo 'disk 102400 102400 0 100% /'
else echo 'disk 102400 1024 101376 1% /'; fi
"#,
    );
    fleet.program(
        "pilot",
        "sync",
        r#"#!/bin/sh
echo probe >>"$HOME/probes"
if test -e "$HOME/full" || test -e "$HOME/last-write"; then
    rm -f "$HOME/last-write"
    echo 'No space left on device' >&2
    exit 1
fi
"#,
    );
    let fakes = boats(&fleet);
    let providers = fakes.providers();
    let provider = providers.named("boat").await.unwrap();
    let pilot = &fleet.fake.machines[0];
    assert_eq!(pilot.state, MachineState::Running);
    let settings = Settings::default();
    let give = || {
        start_task(
            &settings,
            provider,
            pilot,
            AgentConfig::default(),
            "once",
            None,
        )
    };
    let layer = async {
        fleet.write("pilot", "full", "");
    };
    let failure = readiness::transfer(provider, pilot, layer)
        .await
        .unwrap_err();
    assert!(
        failure.contains("pilot")
            && failure.contains("cleanup")
            && failure.contains("0 MiB available"),
        "{failure}"
    );
    assert!(give().await.is_err());
    assert_eq!(tasks(&fleet, "pilot"), "");
    assert_eq!(
        std::fs::read_to_string(home.join("probes"))
            .unwrap()
            .lines()
            .count(),
        22
    );
    std::fs::remove_file(home.join("full")).unwrap();
    fleet.write("pilot", "last-write", "");
    assert!(give().await.is_ok());
    assert_eq!(tasks(&fleet, "pilot"), "once\n");
    assert_eq!(std::fs::read_dir(&runs).unwrap().count(), 1);
    assert_eq!(
        std::fs::read_to_string(runs.join("existing")).unwrap(),
        "keep"
    );
    assert_eq!(fakes.changes(), Vec::<String>::new());
}

#[tokio::test]
async fn boat_cannot_dispatch_until_setup_and_requested_layers_finish() {
    let fleet = Fleet::new(["pilot"]);
    fleet.program("pilot", "bcode", BCODE);
    let fakes = boats(&fleet);
    let providers = fakes.providers();
    let provider = providers.named("boat").await.unwrap();
    let pilot = &fleet.fake.machines[0];
    let mut record = Record::default();
    let mut settings = Settings::default();
    settings.layers.insert(
        "web".into(),
        crate::config::LayerConfig {
            run: Some("echo applied >> \"$HOME/layers\"".into()),
            ..crate::config::LayerConfig::default()
        },
    );
    let give = || {
        start_task(
            &settings,
            provider,
            pilot,
            AgentConfig::default(),
            "once",
            None,
        )
    };
    for needs_settings in [true, false] {
        record.setup = Some(Box::new(record::Setup {
            before_settings: false,
            needs_settings,
            layers: vec!["web".into()],
        }));
        record::save(provider, pilot, &record).unwrap();
        let error = give().await.unwrap_err();
        assert!(error.text.contains(if needs_settings {
            "setup pilot"
        } else {
            "apply pilot --with web"
        }));
        assert_eq!(tasks(&fleet, "pilot"), "");
    }
    does_with(&settings, &fakes, &["apply", "pilot", "--with", "web"])
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(fleet.home("pilot").join("layers")).unwrap(),
        "applied\n"
    );
    assert!(give().await.is_ok());
    assert_eq!(tasks(&fleet, "pilot"), "once\n");
    assert_eq!(fakes.changes(), Vec::<String>::new());
}

#[tokio::test]
async fn boat_recovery_does_not_repeat_an_uncertain_sign_in_or_dispatch() {
    let fleet = Fleet::new(["setup", "giving", "ready"]);
    let fakes = boats(&fleet);
    let providers = fakes.providers();
    let provider = providers.named("boat").await.unwrap();
    for pilot in &fleet.fake.machines {
        let name = &pilot.name;
        fleet.program(name, "bcode", BCODE);
        let state = if name == "giving" {
            State::Giving
        } else {
            State::Made
        };
        left(name, state, |start| {
            start.commitment.provider = "boat".into();
            start.wanted.as_mut().unwrap().no_setup = false;
            start.set_up.as_mut().unwrap().record = Some(Record::default());
        });
        let record = Record {
            setup: Some(Box::new(record::Setup {
                before_settings: false,
                needs_settings: name == "setup",
                layers: Vec::new(),
            })),
            ..Record::default()
        };
        record::save(provider, pilot, &record).unwrap();
    }
    for _ in 0..2 {
        does(&fakes, &["settle"]).await.unwrap();
    }
    assert!(start("setup").note.unwrap().contains("setup incomplete"));
    assert_eq!(tasks(&fleet, "setup"), "");
    assert_eq!(tasks(&fleet, "giving"), "");
    assert_eq!(tasks(&fleet, "ready"), "Do it.\n");
    assert_eq!(fakes.changes(), Vec::<String>::new());
}

#[tokio::test]
async fn boat_can_work_through_a_slow_deferred_layer_with_free_space() {
    let fleet = Fleet::new(["pilot"]);
    fleet.program("pilot", "bcode", BCODE);
    let state = fleet.home("pilot").join(".local/state/bcode");
    std::fs::create_dir_all(&state).unwrap();
    let arriving = std::fs::File::create(state.join("arriving")).unwrap();
    arriving.lock().unwrap();
    let fakes = boats(&fleet);
    let providers = fakes.providers();
    let provider = providers.named("boat").await.unwrap();
    let pilot = &fleet.fake.machines[0];
    let settings = Settings::default();
    let give = || {
        start_task(
            &settings,
            provider,
            pilot,
            AgentConfig::default(),
            "once",
            None,
        )
    };
    readiness::transfer(provider, pilot, async {})
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    give().await.map_err(|error| error.text).unwrap();
    assert_eq!(tasks(&fleet, "pilot"), "once\n");
    drop(arriving);
}

#[tokio::test]
async fn boat_queue_resumes_preflight_after_deferred_disk_pressure() {
    let fleet = Fleet::new(["pilot"]);
    fleet.program("pilot", "bcode", BCODE);
    fleet.program(
        "pilot",
        "df",
        "#!/bin/sh\necho 'disk 102400 102400 0 100% /'\n",
    );
    let state = fleet.home("pilot").join(".local/state/bcode");
    std::fs::create_dir_all(&state).unwrap();
    let arriving = std::fs::File::create(state.join("arriving")).unwrap();
    arriving.lock().unwrap();
    let fakes = boats(&fleet);
    left("pilot", State::Made, |start| {
        start.commitment.provider = "boat".into();
        start.wanted.as_mut().unwrap().no_setup = false;
        start.set_up.as_mut().unwrap().record = Some(Record::default());
    });
    does(&fakes, &["settle"]).await.unwrap();
    let why = start("pilot").note.unwrap();
    assert!(why.contains("waiting for layer transfer"), "{why}");
    assert_eq!(tasks(&fleet, "pilot"), "");
    std::fs::remove_file(fleet.home("pilot").join("bin/df")).unwrap();
    drop(arriving);
    change("pilot", |start| start.tried -= 100);
    does(&fakes, &["settle"]).await.unwrap();
    does(&fakes, &["settle"]).await.unwrap();
    assert_eq!(tasks(&fleet, "pilot"), "Do it.\n");
    assert_eq!(fakes.changes(), Vec::<String>::new());
}

#[tokio::test]
async fn boat_local_credential_failure_leaves_ready_machine_usable() {
    let fleet = Fleet::new(["pilot"]);
    fleet.program("pilot", "bcode", BCODE);
    let fakes = boats(&fleet);
    let providers = fakes.providers();
    let provider = providers.named("boat").await.unwrap();
    let pilot = &fleet.fake.machines[0];
    let record = Record {
        setup: Some(Box::default()),
        ..Record::default()
    };
    record::save(provider, pilot, &record).unwrap();
    let settings = Settings::of(
        r#"
        github = "none"
        git_author = false
        [credentials.dummy]
        from = { command = "false" }
        to = { env = "DUMMY" }
    "#,
    );
    let wares = Wares::read(&settings, provider, record, Some(pilot), true)
        .await
        .unwrap();
    let why = Box::pin(wares.set_up(provider, pilot)).await.unwrap_err();
    assert!(why.contains("credential dummy gave none"), "{why}");
    start_task(
        &Settings::default(),
        provider,
        pilot,
        AgentConfig::default(),
        "once",
        None,
    )
    .await
    .map_err(|error| error.text)
    .unwrap();
    assert_eq!(tasks(&fleet, "pilot"), "once\n");
}

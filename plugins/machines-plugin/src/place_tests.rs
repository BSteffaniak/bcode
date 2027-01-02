//! Making machines without saying where.
use super::several_tests::does_with;
use super::*;
use crate::{
    find::tests::{Attempts, Fake, Fakes, machine},
    placement::{
        limits::Commitment,
        starts::{Clock, Start, State},
    },
};
use bcode_machine_models::{Pool, Price, Rate, Room, Size, SizeList};
use serde_json::json;

#[must_use]
pub fn size(value: &str, processors: u32, hour: f64) -> Size {
    Size {
        value: value.to_owned(),
        processors: Some(processors),
        memory_bytes: Some(8_000_000_000),
        disk_bytes: Some(100_000_000_000),
        system: Some("linux".to_owned()),
        architecture: Some("x86_64".to_owned()),
        price: Some(Price {
            unit: "USD".to_owned(),
            awake: vec![Rate {
                what: "time".to_owned(),
                amount: hour,
            }],
            asleep: Some(Vec::new()),
            plan_per_hour: None,
            not_included: None,
            at_most: None,
            step_seconds: None,
            least_seconds: None,
            holds_until: None,
        }),
        may_end_early: None,
    }
}

/// A provider with these sizes that makes a machine at most once.
pub(super) fn seller(sizes: Vec<Size>) -> Fake {
    let mut fake = Fake::default().offering(&[Ability::Create, Ability::Copy]);
    fake.attempts = Attempts::Kept;
    fake.sizes = Some(SizeList {
        sizes,
        ends: Some("stops".to_owned()),
        project: None,
        only_for: None,
    });
    fake
}

pub(super) fn full() -> Room {
    Room {
        pools: vec![Pool {
            id: "all".to_owned(),
            title: "jobs of me".to_owned(),
            unit: "machines".to_owned(),
            takes: 1.0,
            most: Some(20.0),
            used: Some(20.0),
            complete: true,
            free: None,
            others: Vec::new(),
        }],
        wait_seconds: None,
    }
}

async fn create(settings: &str, fakes: &Fakes, words: &[&str]) -> Result<Vec<String>, String> {
    let settings = Settings::of(settings);
    let words = [&["create", "--no-setup"], words].concat();
    does_with(&settings, fakes, &words).await?;
    Ok(fakes.changes())
}

#[tokio::test(flavor = "multi_thread")]
async fn without_rules_the_cheapest_place_is_taken_and_the_only_one_as_before() {
    let fakes = Fakes::new([
        ("dear", seller(vec![size("a", 4, 0.5)])),
        ("cheap", seller(vec![size("b", 4, 0.1)])),
        ("silent", Fake::default().offering(&[Ability::Create])),
    ]);
    assert_eq!(
        create("", &fakes, &["w1"]).await,
        Ok(vec!["create w1 None".to_owned()])
    );
    assert!(
        fakes
            .asked()
            .contains(&"plugin.cheap create-once".to_owned())
    );
    // One that was named, or is configured, is it.
    let made = create("", &fakes, &["w2", "--provider", "dear", "--size", "a"]).await;
    assert_eq!(made, Ok(vec!["create w2 Some(\"a\")".to_owned()]));
    let made = create("provider = \"dear\"\nsize = \"a\"", &fakes, &["w3"]).await;
    assert_eq!(made, Ok(vec!["create w3 Some(\"a\")".to_owned()]));
    let made = create("", &fakes, &["w4", "--on", "silent"]).await;
    assert_eq!(made, Ok(vec!["create w4".to_owned()]));
    assert!(
        create("", &fakes, &["w5", "--on", "nothing"])
            .await
            .is_err()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_provider_has_its_say_before_a_machine_is_made() {
    for attempts in [Attempts::Kept, Attempts::Unknown] {
        let mut fake = seller(vec![size("a", 4, 0.5)]);
        fake.attempts = attempts;
        fake.notice = Some("it gets your secret TOKEN");
        let fakes = Fakes::new([("one", fake)]);
        create("", &fakes, &["w1"]).await.expect("made");
        let asked = fakes.asked();
        let at = |what: &str| asked.iter().position(|asked| asked.ends_with(what));
        let made = at("create-once").or_else(|| at(" create"));
        assert!(at("before-create").expect("told") < made.expect("made"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_size_is_chosen_by_what_the_work_needs() {
    let sizes = vec![
        size("usual", 4, 0.1),
        size("huge", 32, 2.0),
        size("large", 8, 0.2),
    ];
    let fakes = Fakes::new([("one", seller(sizes))]);
    let made = create("", &fakes, &["n1", "--processors", "6"]).await;
    assert_eq!(made, Ok(vec!["create n1 Some(\"large\")".to_owned()]));
    let made = create("need = { processors = 20 }", &fakes, &["n2"]).await;
    assert_eq!(made, Ok(vec!["create n2 Some(\"huge\")".to_owned()]));
    // It is the only place, so that this is a warning.
    let made = create("", &fakes, &["n3", "--processors", "64"]).await;
    assert_eq!(made.map(|made| made.len()), Ok(1));
}

const RULES: &str = r#"
target = "usual"
[placement]
when_full = "fail"
[placement.groups.usual]
of = ["runners", "plan"]
[placement.targets.runners]
provider = "free"
keep_free = 5
[placement.targets.plan]
provider = "paid"
size = ["b", "c"]
limits = [{ most = 1, unit = "machines" }]
"#;

#[tokio::test(flavor = "multi_thread")]
async fn a_group_is_gone_through_in_order_until_there_is_room() {
    let mut runners = seller(vec![size("a", 4, 0.0)]);
    runners.room = Some(full());
    let paid = seller(vec![
        size("a", 4, 0.1),
        size("b", 4, 0.1),
        size("c", 4, 0.1),
    ]);
    let fakes = Fakes::new([("free", runners), ("paid", paid)]);
    let made = create(RULES, &fakes, &["g1"]).await;
    assert_eq!(made, Ok(vec!["create g1 Some(\"b\")".to_owned()]));
    // The second one would pass the limit, and both reasons are told.
    let error = create(RULES, &fakes, &["g2"]).await.expect_err("full");
    assert!(
        error.contains("20 of 20") && error.contains("the limit is 1 machines"),
        "{error}"
    );
    assert_eq!(fakes.changes(), Vec::<String>::new());
    // Whoever types the target means it.
    let made = create(RULES, &fakes, &["g3", "--target", "plan"]).await;
    assert_eq!(made.map(|made| made.len()), Ok(1));
    // A group that is typed leaves the choice to the rules.
    assert!(
        create(RULES, &fakes, &["g4", "--on", "usual"])
            .await
            .is_err()
    );
    // What is deleted no longer counts.
    let rules = Settings::of(RULES);
    for name in ["g1", "g3"] {
        assert_eq!(
            does_with(&rules, &fakes, &["delete", name, "--yes"]).await,
            Ok(())
        );
    }
    fakes.changes();
    let made = create(RULES, &fakes, &["g5"]).await;
    assert_eq!(made.map(|made| made.len()), Ok(1));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_leads_to_the_next_place_and_a_lost_answer_does_not() {
    let mut refusing = seller(vec![size("a", 4, 0.0)]);
    refusing.refuses = Some(bcode_machine_models::Refused::Full);
    let fakes = Fakes::new([
        ("free", refusing),
        ("paid", seller(vec![size("b", 4, 0.1)])),
    ]);
    let made = create("", &fakes, &["r1"]).await;
    assert_eq!(made, Ok(vec!["create r1 None".to_owned()]));

    let mut losing = seller(vec![size("a", 4, 0.0)]);
    losing.attempts = Attempts::Lost;
    let fakes = Fakes::new([("free", losing), ("paid", seller(vec![size("b", 4, 0.1)]))]);
    // It is looked for and found, and nothing else is made.
    let made = create("", &fakes, &["r2"]).await;
    assert_eq!(made, Ok(vec!["create r2 None".to_owned()]));
    let asked = fakes.asked();
    assert!(asked.contains(&"plugin.free find-attempt".to_owned()));
    assert!(!asked.contains(&"plugin.paid create-once".to_owned()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_that_does_not_start_makes_way() {
    let mut slow = seller(vec![size("a", 4, 0.0)]);
    slow.stays = Some(MachineState::Starting);
    let fakes = Fakes::new([
        ("free", slow),
        ("paid", seller(vec![size("b", 4, 0.1), size("c", 4, 0.1)])),
    ]);
    let rules = RULES.replace("keep_free = 5", "start_within = 0");
    let made = create(&rules, &fakes, &["s1"]).await;
    let expected = ["create s1 None", "delete s1", "create s1 Some(\"b\")"];
    assert_eq!(made, Ok(expected.map(str::to_owned).to_vec()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_without_a_name_gets_one_that_is_free() {
    let mut fake = seller(vec![size("a", 4, 0.0)]);
    // The tests run in a checkout of this repository, whose name nobody here knows.
    fake.machines = vec![machine("x", "machine-1")];
    let fakes = Fakes::new([("one", fake)]);
    let first = create("", &fakes, &[]).await.expect("made");
    let second = create("", &fakes, &[]).await.expect("made");
    assert_ne!(first, second);
    assert!(!first.contains(&"create machine-1 None".to_owned()));
}

#[tokio::test(flavor = "multi_thread")]
async fn place_makes_nothing() {
    let fakes = Fakes::new([("one", seller(vec![size("a", 4, 0.1)]))]);
    let settings = Settings::default();
    for words in [&["place"][..], &["place", "--why", "--hours", "8"]] {
        assert_eq!(does_with(&settings, &fakes, words).await, Ok(()));
    }
    let error = does_with(&settings, &fakes, &["place", "--target", "x"]).await;
    assert!(error.expect_err("unknown").contains("none is configured"));
    assert_eq!(fakes.changes(), Vec::<String>::new());
    assert!(!fakes.asked().contains(&"plugin.one create-once".to_owned()));
}

#[tokio::test(flavor = "multi_thread")]
async fn what_providers_told_a_moment_ago_is_not_asked_for_again() {
    let mut one = seller(vec![size("a", 4, 0.1)]);
    one.room = Some(Room {
        pools: Vec::new(),
        wait_seconds: None,
    });
    let mut other = one.clone();
    other.sizes = seller(vec![size("b", 4, 0.2)]).sizes;
    let mut fakes = Fakes::new([("one", one), ("two", other)]);
    let count = |asked: &[String], what: &str| {
        let asked = asked.iter().filter(|asked| asked.ends_with(what));
        asked.count()
    };
    let settings = Settings::default();
    for _ in 0..2 {
        assert_eq!(does_with(&settings, &fakes, &["place"]).await, Ok(()));
    }
    let asked = fakes.asked();
    assert_eq!(
        (count(&asked, "one sizes"), count(&asked, "one room")),
        (1, 1)
    );
    // One that has no room after all is asked again.
    fakes.plugins.get_mut("one").expect("one").refuses = Some(bcode_machine_models::Refused::Full);
    let made = create("", &fakes, &["told1"]).await;
    assert_eq!(made, Ok(vec!["create told1 None".to_owned()]));
    assert_eq!(does_with(&settings, &fakes, &["place"]).await, Ok(()));
    let asked = fakes.asked();
    assert_eq!(
        (count(&asked, "one room"), count(&asked, "two room")),
        (1, 0)
    );
}

#[test]
fn a_machine_tells_what_is_in_use_there() {
    let there = tempfile::tempdir().expect("directory");
    let write = |name: &str, text: &str| {
        std::fs::write(there.path().join(name), text).expect("written");
    };
    write(
        "meminfo",
        "MemTotal: 8000 kB\nMemFree: 1 kB\nMemAvailable: 6000 kB\n",
    );
    write("loadavg", "1.25 0.5 0.1 1/200 999\n");
    write("uptime", "3600.55 100.0\n");
    write("memory.events", "low 0\noom 2\noom_kill 1\n");
    let tell = |proc: &Path| {
        let script = format!("{}\nused", placement::used::SCRIPT);
        let output = std::process::Command::new("sh")
            .args(["-c", &script])
            .env("BCODE_PROC", proc)
            .env("BCODE_CGROUP", proc)
            .env("HOME", there.path())
            .output()
            .expect("shell");
        String::from_utf8(output.stdout).expect("text")
    };
    let told = tell(there.path());
    let words: Vec<_> = told.split_whitespace().collect();
    assert_eq!(words.len(), 11, "{told}");
    assert_eq!(words[3..6], ["8000", "2000", "1.25"]);
    assert_eq!(words[7..], ["-", "3600", "1", "-"], "{told}");
    // Where there is nothing of this, as on a Mac.
    let told = tell(&there.path().join("none"));
    let words: Vec<_> = told.split_whitespace().collect();
    assert_eq!((words.len(), words[3], words[9]), (11, "-", "-"), "{told}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_project_whose_tasks_need_little_gets_a_smaller_size() {
    let small = Size {
        memory_bytes: Some(4_000_000_000),
        ..size("small", 2, 0.1)
    };
    let fakes = Fakes::new([("one", seller(vec![size("usual", 4, 0.2), small]))]);
    // The repository of the checkout that the tests run in.
    let repository = origin().await.as_deref().and_then(placement::repository);
    let line = "used 1000000 1000 7812500 400000 0.5 4 36000 3600 0";
    for at in 0..3 {
        let name = format!("small{at}");
        started("one", &name, State::Done);
        change(&name, |start| start["repository"] = json!(repository));
        let providers = fakes.providers();
        let provider = providers.named("one").await.expect("one");
        // What was used before a task is not what a task used.
        provider.note_use(
            &name,
            "used 1000000 1000 7812500 7812500 0.5 4 36000 3600 9",
        );
        provider.note_task(&name);
        for _ in 0..3 {
            provider.note_use(&name, line);
        }
        let made = create("", &fakes, &[&format!("next{at}")]).await;
        let expected = if at == 2 && repository.is_some() {
            format!("create next{at} Some(\"small\")")
        } else {
            format!("create next{at} None")
        };
        assert_eq!(made, Ok(vec![expected]));
    }
    // A size that is named holds.
    let made = create("", &fakes, &["next9", "--size", "usual"]).await;
    assert_eq!(made, Ok(vec!["create next9 Some(\"usual\")".to_owned()]));
}

/// A start of an hour ago that made this machine, or of which nobody knows.
fn started(provider: &str, name: &str, state: State) {
    let at = now() - 3600;
    let start = Start {
        commitment: Commitment {
            provider: provider.to_owned(),
            awake: vec![(at, at + 7200)],
            keeps_disk: true,
            ..Commitment::default()
        },
        since: earlier(3600),
        state,
        machine: (state == State::Done).then(|| name.to_owned()),
        ..Start::new(name, at)
    };
    let reserved = Starts::here().reserve(0, |_| ((), Some(start)));
    drop(reserved.expect("reserved"));
}

fn earlier(seconds: u64) -> Clock {
    let Clock { wall, steady } = Clock::now();
    Clock {
        wall: wall - seconds,
        steady: steady - seconds,
    }
}

/// Change the files of the starts of this name.
fn change(name: &str, change: impl Fn(&mut serde_json::Value)) {
    for start in Starts::here().read().starts {
        if start.name == name {
            let file = record::directory().join("placement");
            let file = file.join(format!("{}.json", start.id));
            let mut start = serde_json::to_value(&start).expect("start");
            change(&mut start);
            std::fs::write(file, start.to_string()).expect("written");
        }
    }
}

fn start_of(name: &str) -> Start {
    let mut starts = Starts::here().read().starts;
    starts.retain(|start| start.name == name && start.state != State::Refused);
    starts.pop().expect("start")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_name_is_given_once_wherever_the_machine_is() {
    // It was made on the first place, which is full by now.
    let mut runners = seller(vec![size("a", 4, 0.0)]);
    runners.room = Some(full());
    runners.machines = vec![machine("t1", "twice1")];
    let fakes = Fakes::new([
        ("free", runners.clone()),
        ("paid", seller(vec![size("b", 4, 0.1)])),
    ]);
    for settings in ["", RULES] {
        let error = create(settings, &fakes, &["twice1"]).await;
        let error = error.expect_err("it is there");
        assert!(
            error.contains("already a machine called twice1 on free"),
            "{error}"
        );
    }
    // A place that is named has names of its own.
    let made = create("", &fakes, &["twice1", "--on", "paid"]).await;
    assert_eq!(made.map(|made| made.len()), Ok(1));
    // Another command is at it, or nobody knows what became of it.
    started("free", "twice2", State::Asked);
    change("twice2", |start| start["since"] = json!(Clock::now()));
    for words in [&["twice2"][..], &["twice2", "--on", "paid"]] {
        let error = create("", &fakes, words).await.expect_err("asked for");
        assert!(error.contains("queue release twice2"), "{error}");
    }
    assert_eq!(fakes.changes(), Vec::<String>::new());
    assert_eq!(release("twice2"), Ok(true));
    let made = create("", &fakes, &["twice2"]).await;
    assert_eq!(made.map(|made| made.len()), Ok(1));
}

#[tokio::test(flavor = "multi_thread")]
async fn two_commands_at_once_make_one_machine_of_a_name() {
    let mut fake = seller(vec![size("a", 4, 0.0)]);
    fake.slow = Duration::from_millis(200);
    let fakes = Fakes::new([("one", fake.clone()), ("two", fake)]);
    let (one, other) = tokio::join!(
        create("", &fakes, &["race1"]),
        create("", &fakes, &["race1"])
    );
    assert!(one.is_ok() != other.is_ok(), "{one:?} {other:?}");
    let made: Vec<_> = [one, other].into_iter().flatten().flatten().collect();
    let made = [made, fakes.changes()].concat();
    assert_eq!(made, ["create race1 None"]);
}

/// Settings with a target at the provider `one`, which has this rule.
fn near(rule: &str) -> String {
    format!(
        "target = \"near\"\n[placement]\nwhen_full = \"fail\"\n\
         [placement.targets.near]\nprovider = \"one\"\n{rule}"
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn a_configured_target_is_not_used_for_other_work_or_beyond_its_plan() {
    let fakes = Fakes::new([("one", seller(vec![size("a", 4, 0.1)]))]);
    let elsewhere = near("repositories = [\"github.com/nobody/*\"]");
    let planned = near("within_plan = true");
    // The tests run in a checkout, which may have no remote.
    let elsewhere_says = if origin().await.is_some() {
        "it is not for"
    } else {
        "none is known here"
    };
    for (settings, why) in [(&elsewhere, elsewhere_says), (&planned, "is not known")] {
        let error = create(settings, &fakes, &["own1"]).await;
        let error = error.expect_err("refused");
        assert!(error.contains(why), "{error}");
    }
    assert_eq!(fakes.changes(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_place_that_did_not_tell_its_project_is_asked_again() {
    let mut fake = seller(vec![size("a", 4, 0.0)]);
    fake.sizes.as_mut().expect("sizes").project = Some("me/runners".to_owned());
    fake.sizes_fail = 1;
    let fakes = Fakes::new([("one", fake.clone())]);
    let made = create("", &fakes, &["late1"]).await;
    assert_eq!(made.map(|made| made.len()), Ok(1));
    let attempt = start_of("late1").attempt.expect("attempt");
    assert_eq!(attempt.project.as_deref(), Some("me/runners"));
    // Its own error says why there is no machine, when there is no other place.
    fake.sizes_fail = usize::MAX;
    let fakes = Fakes::new([("one", fake.clone())]);
    let error = create("", &fakes, &["late2", "--on", "one"]).await;
    let error = error.expect_err("no sizes");
    assert!(error.contains("sizes are not known"), "{error}");
    let fakes = Fakes::new([("one", fake), ("two", seller(vec![size("b", 4, 0.1)]))]);
    let made = create("", &fakes, &["late2"]).await;
    assert_eq!(made.map(|made| made.len()), Ok(1));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_snapshot_names_its_provider_when_nothing_else_does() {
    let one = Fake::default().offering(&[Ability::Create, Ability::Snapshots]);
    let fakes = Fakes::new([("one", one), ("two", seller(vec![size("b", 4, 0.0)]))]);
    let words = ["snap1", "--snapshot", "one/base"];
    let made = create("provider = \"two\"", &fakes, &words).await;
    assert_eq!(made, Ok(vec!["create snap1 from base 7200".to_owned()]));
    // Another place that is typed is a mistake.
    let words = ["snap2", "--snapshot", "one/base", "--on", "two"];
    assert!(create("", &fakes, &words).await.is_err());
    // Where the settings lead there, their rules hold.
    let words = ["snap3", "--snapshot", "one/base"];
    let error = create(
        &near("limits = [{ most = 0, unit = \"machines\" }]"),
        &fakes,
        &words,
    )
    .await;
    let error = error.expect_err("full");
    assert!(error.contains("the limit is 0 machines"), "{error}");
    assert_eq!(fakes.changes(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_to_copy_counts_for_limits() {
    let fake = seller(vec![size("a", 4, 0.5)]);
    let fakes = Fakes::new([("one", fake)]);
    let providers = fakes.providers();
    let owner = providers.named("one").await.expect("provider");
    // Its limit is passed over, and counts it from then on.
    let limited = near("limits = [{ most = 0, unit = \"machines\" }]");
    let settings = Settings::of(&limited);
    let config = MachinesConfig::default();
    let made = Box::pin(make_to_prepare(
        &providers, &settings, None, owner, "base1", &config, 7200,
    ))
    .await;
    assert_eq!(made.map(|machine| machine.name), Ok("base1".to_owned()));
    let start = start_of("base1");
    assert_eq!(start.state, State::Done);
    assert_eq!(start.commitment.hour, Some(0.5));
    assert_eq!(start.commitment.target.as_deref(), Some("near"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_that_was_deleted_elsewhere_no_longer_counts() {
    let counts = |name: &str| start_of(name).may_exist(now());
    started("one", "far1", State::Done);
    started("one", "far2", State::Done);
    started("two", "far3", State::Done);
    let mut fake = seller(Vec::new());
    fake.machines = vec![machine("far2", "far2")];
    fake.problems = vec!["there are more".to_owned()];
    let partly = Fakes::new([("one", fake.clone())]);
    all_machines(&partly.providers()).await;
    assert!(counts("far1"), "the list is not whole");
    fake.problems.clear();
    let whole = Fakes::new([("one", fake)]);
    // A new one may show late.
    assert_eq!(
        create("", &whole, &["far4"]).await.map(|made| made.len()),
        Ok(1)
    );
    // Choosing its place may have taken long.
    change("far4", |start| start["at"] = (now() - 3600).into());
    let mut fake = seller(Vec::new());
    fake.machines = vec![machine("far2", "far2")];
    let without = Fakes::new([("one", fake.clone())]);
    all_machines(&without.providers()).await;
    assert!(!counts("far1"));
    assert!(counts("far2") && counts("far3") && counts("far4"));
    // It was of another account, to which the user signed in again.
    fake.machines.push(machine("far1", "far1"));
    let again = Fakes::new([("one", fake)]);
    all_machines(&again.providers()).await;
    assert!(counts("far1"));
    // One that was deleted here stays so, whatever a list shows a moment later.
    let gone = Starts::here().is_gone("one", "far1", now());
    assert_eq!(gone, Ok(()));
    all_machines(&again.providers()).await;
    assert!(!counts("far1"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_that_is_there_is_not_released() {
    let counts = |name: &str| start_of(name).may_exist(now());
    for (provider, name) in [
        ("one", "rel1"),
        ("two", "rel2"),
        ("one", "rel3"),
        ("two", "rel3"),
    ] {
        started(provider, name, State::Done);
    }
    let mut fake = seller(Vec::new());
    fake.machines = vec![machine("rel1", "rel1"), machine("rel3", "rel3")];
    // The other one cannot tell.
    let failing = Fake {
        fails: Some("no answer"),
        ..Fake::default()
    };
    let fakes = Fakes::new([("one", fake), ("two", failing)]);
    let providers = fakes.providers();
    let stop = async |name: &str| {
        assert_eq!(release(name), Ok(false));
        stop_counting(&providers, name).await
    };
    let error = stop("rel1").await.expect_err("there");
    assert!(error.contains("still there on one"), "{error}");
    assert!(counts("rel1"));
    let told = stop("rel2").await.expect("nobody can tell");
    assert!(
        told.contains("could not tell") && told.contains("no answer"),
        "{told}"
    );
    assert!(!counts("rel2"));
    assert!(stop("rel2").await.is_err());
    let error = stop("rel3").await.expect_err("several");
    assert!(error.ends_with("name one of one/rel3, two/rel3"), "{error}");
    assert!(stop("two/rel3").await.is_ok());
    assert!(stop("rel3").await.is_err(), "the other one is there");
    // It was there after all.
    let mut fake = seller(Vec::new());
    fake.machines = vec![machine("rel2", "rel2")];
    let again = Fakes::new([("two", fake)]);
    all_machines(&again.providers()).await;
    assert!(counts("rel2"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_that_cannot_be_deleted_is_told_of() {
    let mut slow = seller(vec![size("a", 4, 0.0)]);
    slow.stays = Some(MachineState::Starting);
    slow.keeps_all = Some("not now");
    let fakes = Fakes::new([("free", slow), ("paid", seller(vec![size("b", 4, 0.1)]))]);
    let rules = RULES.replace("keep_free = 5", "start_within = 0");
    let error = create(&rules, &fakes, &["stuck1"])
        .await
        .expect_err("stuck");
    assert!(
        error.contains("still there and costs money") && error.contains("delete free/stuck1"),
        "{error}"
    );
    assert_eq!(
        fakes.changes(),
        ["create stuck1 None"],
        "nothing else is made"
    );
    assert_eq!(start_of("stuck1").state, State::Done, "it counts");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_panel_keeps_to_the_limits_of_a_group_at_the_provider_it_shows() {
    let fakes = Fakes::new([
        ("free", seller(vec![size("a", 4, 0.0)])),
        ("paid", seller(vec![size("b", 4, 0.1), size("c", 4, 0.2)])),
        ("other", seller(vec![size("d", 4, 0.1)])),
    ]);
    // Only the group has a limit.
    let rules = RULES.replace("limits = [{ most = 1, unit = \"machines\" }]", "");
    let rules = rules.replace(
        "of = [\"runners\", \"plan\"]",
        "of = [\"runners\", \"plan\"]\nlimits = [{ most = 1, unit = \"machines\" }]",
    );
    // As the form names it: the second of the group, and not the first that has room.
    let made = create(&rules, &fakes, &["panel1", "--at-provider", "paid"]).await;
    assert_eq!(made, Ok(vec!["create panel1 Some(\"b\")".to_owned()]));
    let counted = start_of("panel1").commitment.target;
    assert_eq!(
        counted.as_deref(),
        Some("plan"),
        "the group counts its targets"
    );
    for at in ["paid", "free"] {
        let error = create(&rules, &fakes, &["panel2", "--at-provider", at]).await;
        let error = error.expect_err("the group is full");
        assert!(
            error.contains("the group usual: 1 run, and the limit is 1"),
            "{error}"
        );
    }
    assert_eq!(fakes.changes(), Vec::<String>::new());
    // The settings do not lead there, so that it is as if the user had typed it.
    let made = create(&rules, &fakes, &["panel2", "--at-provider", "other"]).await;
    assert_eq!(made.map(|made| made.len()), Ok(1));
    assert_eq!(start_of("panel2").commitment.target, None);
    let made = create("", &fakes, &["panel3", "--at-provider", "paid"]).await;
    assert_eq!(made.map(|made| made.len()), Ok(1));
}

#[test]
fn only_what_asks_no_provider_works_without_the_daemon() {
    let needs = |words: &[&str]| {
        let words = std::iter::once("machine").chain(words.iter().copied());
        let matches = Cli::command().try_get_matches_from(words).expect("command");
        (registration().requires_daemon)(&matches)
    };
    assert!(needs(&["queue", "release", "web"]));
    assert!(!needs(&["watch"]));
}

#[tokio::test(flavor = "multi_thread")]
async fn work_moves_on_after_a_failure_that_nobody_can_look_into() {
    let mut fake = Fake::default().offering(&[Ability::Create]);
    fake.create_fails = 1;
    let mut partly = fake.clone();
    partly.problems = vec!["there are more".to_owned()];
    let mut has_one = fake.clone();
    has_one.machines = vec![machine("late", "moved1")];
    let settings = Settings::default();
    let client = BcodeClient::default_endpoint_without_runtime_context();
    // As the background does it for work whose machine ended.
    let moves = async |fakes: &Fakes| {
        let work = Work {
            provider: "one".to_owned(),
            ..Work::default()
        };
        let asked = Continue {
            yes: true,
            ..Continue::default()
        };
        let record = Record::default();
        let mut new = carry::like(&settings, &record, &work, asked, "moved1".to_owned());
        new.no_setup = true;
        Box::pin(super::create(&client, &fakes.providers(), &settings, new)).await
    };
    let fakes = Fakes::new([("one", fake)]);
    let error = moves(&fakes).await.expect_err("it fails once");
    assert!(
        error.contains("Nobody knows whether moved1 was made"),
        "{error}"
    );
    let error = moves(&fakes).await.expect_err("too early");
    assert!(error.contains("queue release moved1"), "{error}");
    change("moved1", |start| {
        start["since"] = json!(earlier(660));
    });
    // It may be among those that are not listed, or it is there.
    for other in [partly, has_one] {
        let error = moves(&Fakes::new([("one", other)])).await;
        assert!(
            error
                .expect_err("not certain")
                .contains("queue release moved1")
        );
    }
    assert_eq!(moves(&fakes).await, Ok(0));
    assert_eq!(fakes.changes(), ["create moved1"]);
    // Limits still count the first one, and whoever makes another one is told of it.
    let ledger = Starts::here().read();
    let counted = ledger.starts.iter().filter(|start| start.may_exist(now()));
    assert_eq!(counted.count(), 2);
    let told = ledger.may_turn_up("moved1", now()).expect("told");
    assert!(told.contains("cost money"), "{told}");
    assert_eq!(ledger.may_turn_up("moved2", now()), None);
}

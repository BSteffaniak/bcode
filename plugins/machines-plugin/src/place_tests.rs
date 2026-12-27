//! Making machines without saying where.
use super::several_tests::does_with;
use super::*;
use crate::find::tests::{Attempts, Fake, Fakes, machine};
use bcode_machine_models::{Pool, Price, Rate, Room, Size, SizeList};

fn size(value: &str, processors: u32, hour: f64) -> Size {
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
fn seller(sizes: Vec<Size>) -> Fake {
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

fn full() -> Room {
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

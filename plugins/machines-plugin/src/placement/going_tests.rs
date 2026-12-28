use super::*;
use crate::{
    fleet::Fleet,
    placement::starts::{Clock, State},
    rest,
};
use bcode_machine_models::MachineState;

const HOUR: u64 = 3600;

/// A machine that was made here, awake from and until these seconds from now.
fn made(name: &str, ends: &str, awake: (i64, i64)) {
    let at = |seconds: i64| now().saturating_add_signed(seconds);
    let start = Start {
        commitment: Commitment {
            provider: "one".to_owned(),
            target: Some("near".to_owned()),
            hour: Some(1.0),
            asleep: Some(0.0),
            unit: "USD".to_owned(),
            awake: vec![(at(awake.0), at(awake.1))],
            keeps_disk: true,
            ..Commitment::default()
        },
        since: Clock::now(),
        state: State::Done,
        machine: Some(name.to_owned()),
        ends: Some(ends.to_owned()),
        until: Some(at(awake.1)),
        ..Start::new(name, now())
    };
    let written = Starts::here().reserve(0, |_| ((), Some(start)));
    drop(written.expect("written"));
}

fn start(name: &str) -> Start {
    Starts::here().of_machine("one", name).expect("start")
}

/// At most so many machines run at the target `near`.
fn at_most(count: u32) -> Settings {
    Settings::of(&format!(
        "[placement.targets.near]\nprovider = \"one\"\n\
         limits = [{{ most = {count}, unit = \"machines\" }}]"
    ))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_reserves_a_few_minutes_and_an_agent_its_hours() {
    let fleet = Fleet::new(["web"]);
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let provider = providers.named("one").await.expect("one");
    let web = provider.get("web").await.expect("web");
    let goes_on = async |reached_for| {
        let settings = Ok(at_most(1));
        go_on_with(settings, provider, &web, start("web"), reached_for).await
    };
    let told = || {
        let file = fleet.home("web").join(".local/state/bcode/ends");
        let text = std::fs::read_to_string(file).expect("told");
        text.trim().parse::<u64>().expect("seconds")
    };
    made("web", SLEEPS, (-7200, -3600));
    let moment = goes_on(For::Moment).await.expect("goes on");
    let ends = start("web").commitment.ends();
    assert!((now() + MOMENT).abs_diff(ends) < 20);
    assert!(told().abs_diff(ends) < 20, "the machine knows it");
    drop(moment);
    let is_awake = start("web").commitment.is_awake(now() + 1);
    assert!(!is_awake, "it is given back");

    let none = goes_on(For::Agent).await.expect("goes on");
    assert!(none.is_none(), "nothing has to renew that");
    let ends = start("web").commitment.ends();
    assert!((now() + 2 * HOUR).abs_diff(ends) < 20);
    assert!(told().abs_diff(ends) < 20);
    // It falls asleep and is woken: its end is as it was.
    let starts = Starts::here();
    starts.sleeps("one", "web", now()).expect("noted");
    assert!(!start("web").commitment.is_awake(now() + 1));
    goes_on(For::Agent).await.expect("goes on");
    assert_eq!(start("web").commitment.ends(), ends);
    // What a command gives back is not the agent's.
    let given_back = starts.ends_moment("one", "web", now(), 3 * HOUR);
    given_back.expect("noted");
    assert_eq!(start("web").commitment.ends(), ends);
}

#[tokio::test(flavor = "multi_thread")]
async fn no_agent_begins_where_the_end_cannot_be_told() {
    let fleet = Fleet::new(["web"]);
    fleet.write("web", "unreachable", "");
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let provider = providers.named("one").await.expect("one");
    let web = provider.get("web").await.expect("web");
    made("web", SLEEPS, (-7200, -3600));
    let settings = Ok(Settings::default());
    let done = go_on_with(settings, provider, &web, start("web"), For::Agent).await;
    let error = done.err().expect("it is not told");
    assert!(error.contains("does not know when it ends"), "{error}");
    let is_awake = start("web").commitment.is_awake(now());
    assert!(!is_awake, "nothing is reserved");
}

#[tokio::test(flavor = "multi_thread")]
async fn going_on_obeys_the_limits_and_a_person_may_pass_them() {
    let fakes = Fleet::new(["web"]).fakes();
    let providers = fakes.providers();
    let provider = providers.named("one").await.expect("one");
    let web = provider.get("web").await.expect("web");
    made("web", STOPS, (-7200, -3600));
    made("other", STOPS, (-3600, 3600));
    let ledger = Starts::here().read();
    let mut new = start("web").commitment;
    new.run(now(), now() + HOUR);
    let of = |most| {
        let config = at_most(most).placement;
        against(&config, &ledger, &start("web"), &new, None, now())
    };
    assert_eq!(
        of(2),
        Vec::<String>::new(),
        "it does not count itself twice"
    );
    let rules = of(1);
    assert!(rules[0].contains("the limit is 1 machines"), "{rules:?}");
    assert_eq!(judged("web", rules.clone(), true), Ok(()));
    let error = judged("web", rules, false).expect_err("an agent obeys");
    assert!(error.contains("web cannot go on"), "{error}");

    // A person goes on, and what the provider then refuses is given back.
    let before = start("web").commitment.awake;
    let config = at_most(1).placement;
    let reserved = reserve(&config, provider, &web, now() + HOUR).await;
    assert!(start("web").commitment.is_awake(now()));
    reserved.expect("warned").take_back();
    assert_eq!(start("web").commitment.awake, before);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_ended_before_does_not_count_against_going_on() {
    // It ran in earlier days for longer than is allowed in one.
    made("web", STOPS, (-60 * 86_400, -50 * 86_400));
    let settings = Settings::of(
        "[placement.targets.near]\nprovider = \"one\"\n\
         limits = [{ most = 5, unit = \"USD\", per = \"day\" }]",
    );
    let ledger = Starts::here().read();
    let mut new = start("web").commitment;
    new.run(now(), now() + HOUR);
    let config = &settings.placement;
    let against = against(config, &ledger, &start("web"), &new, None, now());
    assert_eq!(against, Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_that_nobody_ends_is_stopped_at_its_time() {
    let mut fleet = Fleet::new(["silent", "stops", "used", "early"]);
    fleet.fake = fleet.fake.offering(&[bcode_machine_models::Ability::Stop]);
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    made("silent", "", (-7200, -60));
    made("used", "", (-7200, -60));
    made("early", "", (-7200, 600));
    made("stops", STOPS, (-7200, -60));
    let due = Starts::here().to_end(now());
    assert_eq!(due.len(), 3, "{due:?}");
    let has_service = |one: &crate::placement::starts::Ending| one.machine == "stops";
    assert!(!due.iter().any(has_service), "its service does that");
    let used = rest::using("one", "used", "web").await;
    for name in ["silent", "used", "early", "stops"] {
        assert_eq!(rest::end(&providers, "one", name, now()).await, Ok(()));
    }
    assert_eq!(fakes.changes(), ["stop silent"]);
    drop(used);
    assert_eq!(rest::end(&providers, "one", "used", now()).await, Ok(()));
    assert_eq!(fakes.changes(), ["stop used"]);
    // Once is enough.
    assert_eq!(rest::end(&providers, "one", "used", now()).await, Ok(()));
    assert_eq!(fakes.changes(), Vec::<String>::new());
    let one = providers.named("one").await.expect("one");
    let silent = one.get("silent").await.expect("silent");
    assert_eq!(silent.state, MachineState::Stopped);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_that_cannot_be_stopped_goes_on_and_the_user_is_told_once() {
    let mut fleet = Fleet::new(["web"]);
    fleet.fake.disposable = true;
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let starts = Starts::here();
    made("web", "", (-7200, -60));
    assert_eq!(starts.to_end(now()).len(), 1);
    assert_eq!(rest::end(&providers, "one", "web", now()).await, Ok(()));
    assert_eq!(fakes.changes(), Vec::<String>::new());
    assert_eq!(starts.to_end(now()), [], "nothing is left to do");
    let notes = starts.notes();
    assert!(notes[0].1.contains("goes on and costs money"), "{notes:?}");
    // With more time, there is another end.
    starts
        .runs("one", "web", now() - 60, now() - 30)
        .expect("noted");
    assert_eq!(starts.to_end(now()).len(), 1);
}

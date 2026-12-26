use super::*;
use crate::{
    find::tests::machine,
    fleet::{Fleet, asking, failed, finished, session, silent, working},
};
use bcode_session_models::{SessionActivityState, SessionGlanceOutcome, SessionStatus};

fn all() -> Which {
    Which::new(&[], true)
}

/// One machine for each state of a session, one that is slow, one that cannot be reached, one that
/// is off, and many that work.
fn fleet() -> Fleet {
    let mut names: Vec<_> = (0..30).map(|at| format!("many{at}")).collect();
    let limited = SessionGlanceOutcome::UsageLimit {
        reason: Some("weekly limit".to_owned()),
        until_ms: Some(current_unix_timestamp_ms() + 90 * MINUTE),
    };
    let idle = &[SessionActivityState::Idle][..];
    let interrupted = Some(SessionGlanceOutcome::Interrupted);
    let states: Vec<(&str, Vec<SessionStatus>)> = vec![
        ("asks", vec![asking("Tabs", "p1", "Run rm -r build")]),
        ("fails", vec![failed("Tabs", "the stream broke")]),
        ("limited", vec![session("Tabs", idle, Some(limited), 5)]),
        ("silent", vec![silent("Tabs")]),
        ("works", vec![working("Tabs"), finished("Docs")]),
        ("interrupted", vec![session("Tabs", idle, interrupted, 5)]),
        ("done", vec![finished("Tabs")]),
        ("idle", vec![session("Tabs", idle, None, 5)]),
        ("empty", vec![]),
    ];
    names.extend(states.iter().map(|(name, _)| (*name).to_owned()));
    names.extend(["slow", "unreachable"].map(str::to_owned));
    let mut fleet = Fleet::new(names.iter().map(|name| &**name));
    for name in &names[..30] {
        fleet.agents(name, &[working("Many")]);
    }
    for (name, agents) in states {
        fleet.agents(name, &agents);
    }
    fleet.write("slow", "slow", "");
    fleet.write("unreachable", "unreachable", "");
    let mut off = machine("off", "off");
    off.state = MachineState::Stopped;
    fleet.fake.machines.push(off);
    fleet.fake.machines[0].stops_at = Some(crate::cli::now() + 3 * 3600 + 30);
    fleet.fake.allowance = Some((30.0, 12.0));
    fleet
}

#[tokio::test(flavor = "multi_thread")]
async fn those_that_need_somebody_come_first_and_nobody_holds_up_the_others() {
    let fleet = fleet();
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    // The slow machine needs 20 seconds.
    let began = Instant::now();
    let found = gather(&providers, &all(), look::LIMIT).await;
    assert!(began.elapsed() < Duration::from_secs(19));
    assert_eq!(found.machines.len(), 42);
    assert_eq!(found.problems, Vec::<String>::new());

    let text = shown(&found);
    let lines: Vec<_> = text.lines().collect();
    let states: Vec<_> = lines[1..]
        .iter()
        .map(|line| {
            let mut words = line.split("  ").filter(|word| !word.is_empty());
            (
                words.next().expect("state"),
                words.next().unwrap_or("").trim(),
            )
        })
        .collect();
    assert_eq!(
        states[..10],
        [
            ("waits for an answer", "asks"),
            ("failed", "fails"),
            ("at a usage limit", "limited"),
            ("silent", "silent"),
            ("no answer", "slow"),
            ("no answer", "unreachable"),
            ("interrupted", "interrupted"),
            ("finished", "done"),
            ("working", "many0"),
            ("working", "many1"),
        ],
        "{text}"
    );
    let line = |name: &str| {
        let found = lines
            .iter()
            .find(|line| line.contains(&format!("  {name} ")));
        *found.unwrap_or_else(|| panic!("{name} in {text}"))
    };
    assert!(line("asks").ends_with("some-harness large · Run rm -r build"));
    assert!(line("fails").ends_with("the stream broke"));
    assert!(line("limited").contains("ends in 1h") && line("limited").contains("weekly limit"));
    assert!(line("silent").contains("50m"));
    // What a machine says does not control the terminal.
    assert!(line("done").ends_with("Said last in Tabs [2J"));
    assert!(line("many0").contains("3h00m"));
    assert!(line("slow").contains("did not answer within 1"));
    assert!(line("empty").starts_with("no agent"));
    assert!(line("off").starts_with("stopped"));
    assert_eq!(
        *lines.last().expect("allowance"),
        "one: 30.0 hours left, 12.0 used in an hour now, which lasts 2h30m"
    );

    // Scripts read what was written.
    let json = serde_json::to_string(&found).expect("json");
    let read: MachinesStatus = serde_json::from_str(&json).expect("status");
    assert_eq!(read, found);
}

#[tokio::test]
async fn an_old_look_is_shown_with_its_age() {
    let mut fleet = Fleet::new(["seen-before"]);
    fleet.agents("seen-before", &[working("Tabs")]);
    let look = async |fleet: &Fleet| {
        let fakes = fleet.fakes();
        gather(&fakes.providers(), &all(), look::LIMIT).await
    };
    assert_eq!(look(&fleet).await.machines[0].problem, None);
    fleet.write("seen-before", "unreachable", "");
    let mut found = look(&fleet).await;
    assert!(found.machines[0].problem.is_some());
    found.observed_at_ms += 5 * MINUTE;
    let text = shown(&found);
    assert!(
        text.contains("no answer") && text.contains("as of 5m ago"),
        "{text}"
    );
    assert!(text.contains("working"), "{text}");
    fleet.fake.machines[0].state = MachineState::Stopped;
    let text = shown(&look(&fleet).await);
    assert!(
        text.contains("\nstopped") && !text.contains("working"),
        "{text}"
    );
    record::forget("one", "seen-before").expect("forgotten");
    assert!(look(&fleet).await.machines[0].look.is_none());
}

#[test]
fn a_checkout_is_told_with_what_is_only_there() {
    let mut checkout = CheckoutStatus {
        directory: "web".to_owned(),
        branch: Some("tabs".to_owned()),
        uncommitted_files: 2,
        unpushed_commits: 1,
        stashes: 0,
        pull_request: None,
    };
    assert_eq!(branch(&checkout), "tabs +2 ^1");
    checkout.uncommitted_files = 0;
    checkout.pull_request = Some(bcode_machine_models::PullRequestStatus {
        number: 7,
        url: String::new(),
    });
    assert_eq!(branch(&checkout), "tabs ^1 #7");
}

const SOON: Duration = Duration::from_millis(50);

fn after(limit: Duration) -> Instant {
    Instant::now() + limit
}

/// The machine and the state of the first event.
fn first(waited: &Waited) -> (&str, &'static str) {
    let Waited::Happened(events) = waited else {
        panic!("nothing happened: {waited:?}");
    };
    let state = events[0]
        .agent
        .as_ref()
        .map_or("", |agent| word(&agent.state));
    (&events[0].machine, state)
}

#[tokio::test(flavor = "multi_thread")]
async fn waiting_ends_when_an_agent_ends_its_turn() {
    for (ends, state) in [
        (finished("Tabs"), "finished"),
        (failed("Tabs", "the stream broke"), "failed"),
        (asking("Tabs", "p1", "Run ls"), "waits for an answer"),
    ] {
        let fleet = Fleet::new(["web", "done", "gone"]);
        let begun = working("Tabs");
        let mut ends = ends;
        ends.glance.session_id = begun.glance.session_id;
        fleet.agents("web", &[begun]);
        fleet.agents("done", &[finished("Docs"), failed("Old", "long ago")]);
        fleet.write("gone", "unreachable", "");
        let fakes = fleet.fakes();
        let providers = fakes.providers();
        let which = all();
        let waited = wait_for(
            &providers,
            &which,
            Some(after(Duration::from_secs(30))),
            SOON,
        );
        let change = async {
            tokio::time::sleep(Duration::from_millis(700)).await;
            fleet.agents("web", &[ends]);
        };
        let (waited, ()) = join(waited, change).await;
        assert_eq!(first(&waited.expect("waited")), ("web", state));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn waiting_does_not_last_when_nothing_works_or_the_time_is_up() {
    let fleet = Fleet::new(["web"]);
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    fleet.agents("web", &[finished("Tabs")]);
    let waited = wait_for(&providers, &all(), None, SOON).await;
    let Ok(Waited::NothingWorks(newest)) = waited else {
        panic!("{waited:?}");
    };
    assert_eq!(newest.len(), 1);
    // A silent agent may go on.
    fleet.agents("web", &[silent("Tabs")]);
    let waited = wait_for(&providers, &all(), Some(after(SOON)), SOON).await;
    assert_eq!(waited, Ok(Waited::TimeIsUp));
    // One that asks already is told at once.
    fleet.agents("web", &[asking("Tabs", "p1", "Run ls")]);
    let waited = wait_for(&providers, &all(), None, SOON).await;
    assert_eq!(first(&waited.expect("waited")).0, "web");
    let nobody = Which::new(&["wbe".to_owned()], false);
    assert!(wait_for(&providers, &nobody, None, SOON).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_that_ends_while_its_agent_works_is_told() {
    let fleet = Fleet::new(["web"]);
    fleet.agents("web", &[working("Tabs")]);
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let which = all();
    let waited = wait_for(
        &providers,
        &which,
        Some(after(Duration::from_secs(30))),
        SOON,
    );
    let change = async {
        tokio::time::sleep(Duration::from_millis(700)).await;
        fakes.set("web", MachineState::Stopped);
        // As when the connection ends with the machine.
        fleet.write("web", ".profile", "exit 255\n");
        fleet.write("web", "unreachable", "");
    };
    let (waited, ()) = join(waited, change).await;
    let Ok(Waited::Happened(events)) = waited else {
        panic!("{waited:?}");
    };
    assert!(events[0].agent.is_none());
    assert!(events[0].told().contains("stopped"), "{}", events[0].told());
}

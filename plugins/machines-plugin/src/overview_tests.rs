use super::*;
use crate::{
    find::tests::{Fakes, machine},
    fleet::{Fleet, asking, failed, finished, limited, session, silent, working},
    placement::starts::{Start, Starts, State},
};
use bcode_machine_models::runs::RunMachine;
use bcode_session_models::{SessionActivityState, SessionGlanceOutcome, SessionStatus};
use futures_util::future::join;

fn all() -> Which {
    Which::new(&[], true)
}

/// One machine for each state of a session, one that is slow, one that cannot be reached, one that
/// is off, and many that work.
fn fleet() -> Fleet {
    let mut names: Vec<_> = (0..30).map(|at| format!("many{at}")).collect();
    let idle = &[SessionActivityState::Idle][..];
    let interrupted = Some(SessionGlanceOutcome::Interrupted);
    let states: Vec<(&str, Vec<SessionStatus>)> = vec![
        ("asks", vec![asking("Tabs", "p1", "Run rm -r build")]),
        ("fails", vec![failed("Tabs", "the stream broke")]),
        ("limited", vec![limited("Tabs", false)]),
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
    let found = gather(&providers, &all(), look::LIMIT, None).await;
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
    assert!(line("slow").contains("did not answer in the time"));
    assert!(line("empty").starts_with("no agent"));
    assert!(line("off").starts_with("stopped"));
    // The two that do not answer may work, and the silent one should.
    let uses = "machines: 32 working, 7 on without work, 1 off, 2 not known";
    assert!(lines.contains(&uses), "{text}");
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
async fn a_machine_that_cannot_tell_what_an_agent_does_is_not_without_work() {
    let fleet = Fleet::new(["untold", "works", "done"]);
    let unknown = || session("Old", &[SessionActivityState::Unknown], None, 9);
    fleet.agents("untold", &[finished("New"), unknown()]);
    fleet.agents("works", &[working("New"), unknown()]);
    fleet.agents("done", &[finished("New")]);
    let fakes = fleet.fakes();
    let found = gather(&fakes.providers(), &all(), look::LIMIT, None).await;
    let text = shown(&found);
    let uses = "machines: 1 working, 1 on without work, 1 not known";
    assert!(text.lines().any(|line| line == uses), "{text}");
}

#[tokio::test]
async fn an_old_look_is_shown_with_its_age() {
    let mut fleet = Fleet::new(["seen-before"]);
    fleet.agents("seen-before", &[working("Tabs")]);
    let look = async |fleet: &Fleet| {
        let fakes = fleet.fakes();
        gather(&fakes.providers(), &all(), look::LIMIT, None).await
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
        unread: false,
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
    checkout.unread = true;
    assert_eq!(branch(&checkout), "tabs ^1 ? #7");
}

const SOON: Duration = Duration::from_millis(50);

fn after(limit: Duration) -> Instant {
    Instant::now() + limit
}

/// The machine and the state of the first event.
fn first(waited: &MachinesWaited) -> (&str, &'static str) {
    assert_eq!(waited.outcome, WaitOutcome::Happened, "{waited:?}");
    let event = &waited.events[0];
    let state = event.agent.as_ref().map_or("", |agent| word(&agent.state));
    (&event.machine, state)
}

/// Ends once a look at this machine was told what its agents do now, however long that takes.
async fn looked_at(fleet: &Fleet, name: &str) {
    let (before, begun) = (fleet.looks(name), Instant::now());
    while fleet.looks(name) == before {
        assert!(begun.elapsed() < look::LIMIT, "nobody looked at {name}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// What waiting comes to when `change` happens after the first look at the first machine.
async fn waited_with(fleet: &Fleet, change: impl FnOnce(&Fakes)) -> MachinesWaited {
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let which = all();
    let ends = Some(Instant::now() + Duration::from_secs(30));
    let waited = wait_for(&providers, &which, ends, SOON);
    let change = async {
        looked_at(fleet, &fleet.fake.machines[0].name).await;
        change(&fakes);
    };
    join(change, waited).await.1.expect("waited")
}

#[tokio::test(flavor = "multi_thread")]
async fn waiting_ends_when_an_agent_ends_its_turn() {
    for (ends, state) in [
        (finished("Tabs"), "finished"),
        (failed("Tabs", "the stream broke"), "failed"),
        (asking("Tabs", "p1", "Run ls"), "waits for an answer"),
        (limited("Tabs", false), "at a usage limit"),
        (
            session("Tabs", &[SessionActivityState::Unknown], None, 1),
            "unknown",
        ),
    ] {
        let fleet = Fleet::new(["web", "done", "gone"]);
        let begun = working("Tabs");
        let mut ends = ends;
        ends.glance.session_id = begun.glance.session_id;
        fleet.agents("web", &[begun]);
        fleet.agents("done", &[finished("Docs"), failed("Old", "long ago")]);
        fleet.write("gone", "unreachable", "");
        let waited = waited_with(&fleet, |_| fleet.agents("web", &[ends])).await;
        assert_eq!(first(&waited), ("web", state));
        assert_eq!(waited.events.len(), 1);
        let text = serde_json::to_string(&waited).expect("json");
        let read: MachinesWaited = serde_json::from_str(&text).expect("waited");
        assert_eq!((read.version, read), (MACHINE_STATUS_VERSION, waited));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn waiting_goes_on_while_a_limited_agent_does() {
    let fleet = Fleet::new(["web"]);
    let mut begun = limited("Tabs", true);
    // As an external agent does.
    begun.glance.activity.states = vec![SessionActivityState::LimitWait];
    let mut ends = limited("Tabs", false);
    ends.glance.session_id = begun.glance.session_id;
    fleet.agents("web", &[begun]);
    let waited = waited_with(&fleet, |_| fleet.agents("web", &[ends])).await;
    assert_eq!(first(&waited), ("web", "at a usage limit"));
    // One that ended before is no reason to wait.
    let fakes = fleet.fakes();
    let waited = wait_for(&fakes.providers(), &all(), None, SOON).await;
    assert_eq!(waited.expect("waited").outcome, WaitOutcome::NothingWorks);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_older_bcode_tells_that_an_agent_stopped() {
    let fleet = Fleet::new(["old"]);
    let agent = working("Tabs");
    let id = agent.glance.session_id;
    fleet.agents("old", &[agent]);
    let sessions = std::fs::read_to_string(fleet.home("old").join("sessions")).expect("sessions");
    // Its list names no parent as `null`, and it knows no `session status`.
    let sessions = sessions.replacen('{', "{\"parent_id\":null,", 1);
    fleet.write("old", "sessions", &sessions);
    fleet.write("old", "does", "running");
    fleet.program(
        "old",
        "bcode",
        "#!/bin/sh\ncase \"$*\" in\n\"session list --all-directories --json\") cat \"$HOME/sessions\" ;;\n\
         \"session activity\"*) printf '%s\\t[\"%s\"]\\n' \"$3\" \"$(cat \"$HOME/does\")\"; echo >>\"$HOME/looks\" ;;\n\
         *) exit 2 ;;\nesac\n",
    );
    let waited = waited_with(&fleet, |_| fleet.write("old", "does", "idle")).await;
    assert_eq!(first(&waited), ("old", "ended"));
    let agent = waited.events[0].agent.as_ref().expect("agent");
    assert_eq!(agent.session_id, id);
}

#[tokio::test(flavor = "multi_thread")]
async fn one_that_never_answers_holds_up_nobody() {
    let fleet = Fleet::new(["web", "slow"]);
    // It takes 20 seconds for each look.
    fleet.write("slow", "slow", "");
    let begun = working("Tabs");
    let mut ends = finished("Tabs");
    ends.glance.session_id = begun.glance.session_id;
    fleet.agents("web", &[begun]);
    let start = Instant::now();
    let waited = waited_with(&fleet, |_| fleet.agents("web", &[ends])).await;
    assert_eq!(first(&waited), ("web", "finished"));
    assert!(start.elapsed() < Duration::from_secs(20));
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_works_is_only_said_where_everybody_tells() {
    let fleet = Fleet::new(["web", "gone", "mute"]);
    fleet.agents("web", &[finished("Tabs")]);
    fleet.write("gone", "unreachable", "");
    fleet.program("mute", "bcode", "#!/bin/sh\nexit 2\n");
    let fakes = fleet.fakes();
    let waited = wait_for(&fakes.providers(), &all(), None, SOON).await;
    let waited = waited.expect("waited");
    assert_eq!(waited.outcome, WaitOutcome::Unknown);
    assert_eq!(waited.problems.len(), 2, "{:?}", waited.problems);
    // The newest agents are still told.
    assert_eq!(waited.events[0].machine, "web");
}

#[tokio::test(flavor = "multi_thread")]
async fn waiting_does_not_last_when_nothing_works_or_the_time_is_up() {
    let fleet = Fleet::new(["web"]);
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    fleet.agents("web", &[finished("Tabs")]);
    let ended = async |limit: Option<Duration>| {
        let waited = wait_for(&providers, &all(), limit.map(after), SOON).await;
        waited.expect("waited")
    };
    let nothing = ended(None).await;
    assert_eq!(nothing.outcome, WaitOutcome::NothingWorks);
    assert_eq!(nothing.events.len(), 1);
    // A silent agent may go on.
    fleet.agents("web", &[silent("Tabs")]);
    assert_eq!(ended(Some(SOON)).await.outcome, WaitOutcome::TimeIsUp);
    // One that asks already is told at once.
    fleet.agents("web", &[asking("Tabs", "p1", "Run ls")]);
    assert_eq!(first(&ended(None).await).0, "web");
    let nobody = Which::new(&["wbe".to_owned()], false);
    assert!(wait_for(&providers, &nobody, None, SOON).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_that_ends_while_its_agent_works_is_told() {
    let fleet = Fleet::new(["web"]);
    fleet.agents("web", &[working("Tabs")]);
    let waited = waited_with(&fleet, |fakes| {
        fakes.set("web", MachineState::Stopped);
        // As when the connection ends with the machine.
        fleet.write("web", ".profile", "exit 255\n");
        fleet.write("web", "unreachable", "");
    })
    .await;
    assert_eq!(first(&waited), ("web", ""));
    let text = told(&waited.events[0]);
    assert!(text.contains("stopped"), "{text}");
}

/// What `most` makes of looks that take so many seconds.
async fn in_time(seconds: impl IntoIterator<Item = u64>) -> (usize, Vec<usize>, u64) {
    let began = tokio::time::Instant::now();
    let mut looks: Vec<BoxFuture<'_, bool>> = Vec::new();
    for seconds in seconds {
        looks.push(Box::pin(async move {
            tokio::time::sleep(Duration::from_secs(seconds)).await;
            seconds < 30
        }));
    }
    let (found, late) = most(looks, 48, |answered| *answered).await;
    let late = late.into_iter().collect();
    (found.len(), late, began.elapsed().as_secs())
}

#[tokio::test(start_paused = true)]
async fn those_that_waited_for_their_turn_get_as_long_as_the_first() {
    // Each of 64 takes 6 seconds, and 48 are looked at at once.
    assert_eq!(in_time([6; 64]).await, (64, vec![], 12));
    assert_eq!(in_time([15; 100]).await, (100, vec![], 45));
    // One of few that needs longer than all others is given up.
    let few = (0..40).map(|at| if at == 7 { 30 } else { 1 });
    assert_eq!(in_time(few).await, (39, vec![7], 10));
    // Of many, that one began with the first and has had its time already.
    let many = (0..64).map(|at| if at == 7 { 30 } else { 1 });
    assert_eq!(in_time(many).await, (63, vec![7], 11));
}

#[tokio::test]
async fn a_provider_that_failed_is_asked_again_for_the_next_look() {
    let mut fleet = Fleet::new(["web"]);
    fleet.fake.fails_at_first = 1;
    let fakes = fleet.fakes();
    let mut providers = fakes.providers().afresh();
    let found = gather(&providers, &all(), look::LIMIT, None).await;
    assert_eq!(found.machines.len(), 0);
    let problems = &found.problems;
    assert!(problems[0].ends_with("plugin.one: not yet"), "{problems:?}");
    providers.ask_again();
    let found = gather(&providers, &all(), look::LIMIT, None).await;
    assert_eq!((found.machines.len(), found.problems.len()), (1, 0));
    // One without a problem is not.
    fakes.asked();
    providers.ask_again();
    gather(&providers, &all(), look::LIMIT, None).await;
    assert!(!fakes.asked().contains(&"plugin.one describe".to_owned()));
}

#[tokio::test(flavor = "multi_thread")]
async fn nobody_looks_at_a_machine_that_sleeps() {
    let mut fleet = Fleet::new(["naps", "awake"]);
    fleet.fake.machines[0].state = MachineState::Stopped;
    fleet.fake.asleep = vec!["naps"];
    fleet.agents("naps", &[asking("Tabs", "p1", "Run ls")]);
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let found = gather(&providers, &all(), look::LIMIT, None).await;
    let naps = found.machines.iter().find(|one| one.machine.name == "naps");
    let naps = naps.expect("naps");
    assert!(naps.asleep && naps.look.is_none());
    assert!(shown(&found).contains("\nasleep"));
    let waited = wait_for(&providers, &all(), None, SOON).await;
    assert_eq!(waited.expect("waited").outcome, WaitOutcome::NothingWorks);
    let reached = fakes.asked();
    let reached = reached.iter().filter(|it| it.ends_with(" reach"));
    // Each look at the other one had a connection of its own, which would keep it awake.
    assert_eq!(reached.count(), 2);
}

/// What a machine with a damaged session tells: that session is only an issue.
async fn look_beside_a_damaged_session(agents: &[SessionStatus]) -> MachineLook {
    let fleet = Fleet::new(["web"]);
    fleet.agents("web", agents);
    let status = std::fs::read_to_string(fleet.home("web").join("status")).expect("status");
    let damaged = status.replace("\"issues\":[]", "\"issues\":[\"an old one is damaged\"]");
    assert_ne!(damaged, status);
    fleet.write("web", "status", &damaged);
    let found = gather(&fleet.fakes().providers(), &all(), look::LIMIT, None).await;
    let text = shown(&found);
    let lines: Vec<_> = text.lines().skip(1).collect();
    // The line of what is not known tells why, and hides none of the others.
    assert_eq!(lines.len(), agents.len() + 1, "{text}");
    assert!(lines[0].starts_with("unknown  web"), "{text}");
    assert!(lines[0].ends_with("an old one is damaged"), "{text}");
    let look = found.machines[0].look.clone().expect("look");
    assert!(look.agents_unknown);
    look
}

#[tokio::test]
async fn waiting_goes_on_while_an_agent_works_beside_a_damaged_session() {
    let works = look_beside_a_damaged_session(&[working("Tabs")]).await;
    let nothing = look_beside_a_damaged_session(&[]).await;
    let mut seen = Seen::default();
    for _ in 0..3 * MOST_LOST {
        assert_eq!(seen.take(&works), []);
        assert_eq!(seen.prospect(MachineState::Running), Prospect::Open);
    }
    assert!(seen.problem.is_some());
    // Looks that do not show it count, and only those that follow each other.
    for _ in 1..MOST_LOST {
        seen.take(&nothing);
    }
    assert_eq!(seen.prospect(MachineState::Running), Prospect::Open);
    seen.take(&works);
    for _ in 1..MOST_LOST {
        seen.take(&nothing);
    }
    assert_eq!(seen.prospect(MachineState::Running), Prospect::Open);
    seen.take(&nothing);
    assert_eq!(seen.prospect(MachineState::Running), Prospect::Unknown);
}

#[tokio::test]
async fn a_machine_that_does_not_tell_of_its_agents_is_not_shown_as_one_without() {
    let fleet = Fleet::new(["busy", "web"]);
    fleet.agents("busy", &[working("Docs")]);
    fleet.agents("web", &[asking("Tabs", "p1", "Run rm -r build")]);
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    gather(&providers, &all(), look::LIMIT, None).await;
    fleet.program("web", "bcode", "#!/bin/sh\nexit 2\n");
    // Also the second time, what was asked is still known.
    for _ in 0..2 {
        let found = gather(&providers, &all(), look::LIMIT, None).await;
        assert_eq!(found.machines[0].machine.name, "web");
        let text = shown(&found);
        let line = text.lines().nth(1).expect("line");
        assert!(line.starts_with("unknown  web"), "{text}");
        let asked = "waits for an answer: Run rm -r build";
        assert!(line.contains("as of ") && line.contains(asked), "{text}");
        assert!(!text.contains("no agent"), "{text}");
    }
    let one = &fleet.fake.machines[1];
    let provider = providers.all().await[0];
    let kept = look::kept(provider, one).expect("kept");
    assert_eq!(kept.agents.len(), 1);
    // Once it tells again, that counts.
    fleet.program("web", "bcode", "#!/bin/sh\ncat \"$HOME/status\"\n");
    fleet.agents("web", &[]);
    let text = shown(&gather(&providers, &all(), look::LIMIT, None).await);
    assert!(
        text.contains("no agent") && !text.contains("unknown"),
        "{text}"
    );
    assert_eq!(look::kept(provider, one).expect("kept").agents.len(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_watches_does_not_keep_a_machine_awake() {
    let mut fleet = Fleet::new(["quiet", "busy", "naps"]);
    fleet.agents("quiet", &[finished("Tabs")]);
    fleet.agents("busy", &[working("Docs")]);
    fleet.fake.machines[2].state = MachineState::Stopped;
    fleet.fake.asleep = vec!["naps"];
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let first = gather(&providers, &all(), look::LIMIT, None).await;
    let reached = || {
        let asked = fakes.asked().into_iter();
        asked.filter(|it| it.ends_with(" reach")).count()
    };
    assert_eq!(reached(), 2);
    let may_look = MayLook::default();
    let after = |found| {
        Some(Earlier {
            found,
            may_look: &may_look,
        })
    };
    let mut second = gather(&providers, &all(), look::LIMIT, after(&first)).await;
    // Only the one where somebody works anyway.
    assert_eq!(reached(), 1);
    let quiet = |found: &MachinesStatus| {
        let mut machines = found.machines.iter();
        let quiet = machines.find(|one| one.machine.name == "quiet");
        quiet.expect("quiet").look.clone().expect("look")
    };
    assert_eq!(quiet(&second), quiet(&first));
    second.observed_at_ms += 5 * MINUTE;
    assert!(shown(&second).contains("as of 5m ago"));
    // After a long time somebody looks again.
    let mut old = first.clone();
    for machine in &mut old.machines {
        if let Some(look) = &mut machine.look {
            look.observed_at_ms -= 61 * MINUTE;
        }
    }
    gather(&providers, &all(), look::LIMIT, after(&old)).await;
    assert_eq!(reached(), 2);

    // The same goes for waiting, which only the busy one is worth.
    // Deliberately hold quiet's first look until busy has already polled twice so we verify
    // synchronization on quiet completing its first observation and then staying unpolled
    // across subsequent busy ticks.
    let quiet_bcode = "#!/bin/sh\necho x >>\"$HOME/looked\"\n\
        while [ -d \"$HOME\" ] && [ ! -f \"$HOME/allow-quiet\" ]; do sleep 0.01; done\n\
        cat \"$HOME/status\"\necho x >>\"$HOME/finished\"\n";
    let busy_bcode =
        "#!/bin/sh\necho x >>\"$HOME/looked\"\ncat \"$HOME/status\"\necho x >>\"$HOME/finished\"\n";
    fleet.program("quiet", "bcode", quiet_bcode);
    fleet.program("busy", "bcode", busy_bcode);
    let count_file = |name: &str, file: &str| {
        std::fs::read_to_string(fleet.home(name).join(file)).map_or(0, |text| text.lines().count())
    };
    let which = all();
    let waited = wait_for(&providers, &which, None, SOON);
    let observed = async {
        let begun = Instant::now();
        while count_file("busy", "finished") < 2 || count_file("quiet", "looked") < 1 {
            assert!(
                begun.elapsed() < look::LIMIT,
                "busy did not complete two looks while quiet started its first"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(count_file("quiet", "finished"), 0);
        std::fs::write(fleet.home("quiet").join("allow-quiet"), "").expect("release quiet");
        while count_file("quiet", "finished") < 1 {
            assert!(
                begun.elapsed() < look::LIMIT,
                "quiet did not complete its first look"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let busy_after_quiet = count_file("busy", "finished");
        while count_file("busy", "finished") < busy_after_quiet + 2 {
            assert!(
                begun.elapsed() < look::LIMIT,
                "busy was not looked at again after quiet finished"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        busy_after_quiet
    };
    let busy_after_quiet = tokio::select! {
        waited = waited => panic!("wait ended before busy was looked at after quiet: {waited:?}"),
        busy_after_quiet = observed => busy_after_quiet,
    };
    assert_eq!(count_file("quiet", "looked"), 1);
    assert_eq!(count_file("quiet", "finished"), 1);
    assert!(count_file("busy", "finished") >= busy_after_quiet + 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn waiting_outlasts_a_machine_that_is_off_for_a_usage_limit() {
    let fleet = Fleet::new(["web"]);
    let begun = limited("Tabs", true);
    let mut ends = finished("Tabs");
    ends.glance.session_id = begun.glance.session_id;
    ends.glance.work.last_activity_ms = Some(current_unix_timestamp_ms());
    fleet.agents("web", &[begun]);
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let provider = providers.all().await[0];
    let web = crate::find::tests::machine("web", "web");
    let rests = record::Record {
        resting: Some(rest::Resting {
            until: crate::cli::now() + 60 * 60,
            ..rest::Resting::default()
        }),
        ..record::Record::default()
    };
    record::save(provider, &web, &rests).expect("saved");
    fakes.set("web", MachineState::Stopped);
    let one = One {
        provider,
        machine: provider.get("web").await.expect("machine"),
        named: true,
    };
    let problem = look_at(one, look::LIMIT).await.problem.expect("problem");
    assert!(problem.contains("for a usage limit"), "{problem}");

    let _ = fakes.asked();
    let which = all();
    let waited = wait_for(
        &providers,
        &which,
        Some(after(Duration::from_secs(30))),
        SOON,
    );
    let change = async {
        let begun = Instant::now();
        while !fakes
            .asked()
            .into_iter()
            .any(|it| it.ends_with(" list-machines"))
        {
            assert!(
                begun.elapsed() < look::LIMIT,
                "wait did not list machines while stopped"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Let at least one resting poll complete before waking the machine.
        tokio::time::sleep(SOON).await;
        fakes.set("web", MachineState::Running);
        record::save(provider, &web, &record::Record::default()).expect("saved");
        looked_at(&fleet, "web").await;
        fleet.agents("web", &[ends]);
    };
    let waited = join(waited, change).await.0.expect("waited");
    assert_eq!(first(&waited), ("web", "finished"));
}

#[tokio::test]
async fn one_that_a_command_sets_up_now_is_not_asked() {
    let records = tempfile::tempdir().expect("directory");
    record::use_directory(records.path().join("machines"));
    let mut start = Start::new("new", crate::cli::now());
    start.commitment.provider = "one".to_owned();
    start.machine = Some("new".to_owned());
    start.state = State::Made;
    let ((), held) = Starts::here()
        .reserve(0, |_| ((), Some(start)))
        .expect("reserved");
    let fleet = Fleet::new(["new", "web"]);
    fleet.agents("web", &[finished("Tabs")]);
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let found = gather(&providers, &all(), look::LIMIT, None).await;
    let text = shown(&found);
    let new = text.lines().find(|line| line.contains(" new "));
    let new = new.expect("a line");
    assert!(
        new.contains("starting") && new.contains("it is being set up"),
        "{text}"
    );
    let asked = |fakes: &Fakes| {
        let asked = fakes.asked().into_iter();
        asked.filter(|it| it.ends_with(" reach")).count()
    };
    assert_eq!(asked(&fakes), 1, "only the other one");
    // Then it is one as any other.
    drop(held);
    gather(&providers, &all(), look::LIMIT, None).await;
    assert_eq!(asked(&fakes), 1, "the connection to the other one is kept");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_end_that_comes_while_an_agent_works_is_told() {
    for (minutes, agent, expected) in [
        (10, working("Many"), true),
        (60, working("Many"), false),
        (10, finished("Many"), false),
    ] {
        let mut fleet = Fleet::new(["web"]);
        fleet.agents("web", &[agent]);
        fleet.fake.machines[0].stops_at = Some(crate::cli::now() + minutes * 60);
        let fakes = fleet.fakes();
        let providers = fakes.providers();
        let text = shown(&gather(&providers, &all(), look::LIMIT, None).await);
        let said = text.contains("bcode machine extend web");
        assert_eq!(said, expected, "{text}");
    }
}

/// One that works and is to be left alone, and one that works.
fn one_to_leave() -> Fleet {
    let mut fleet = Fleet::new(["costs", "web"]);
    for name in ["costs", "web"] {
        fleet.agents(name, &[working("Tabs")]);
        let bcode = "#!/bin/sh\necho x >>\"$HOME/looked\"\ncat \"$HOME/status\"\n";
        fleet.program(name, "bcode", bcode);
    }
    fleet.fake.leaves = Some("costs");
    fleet
}

/// How often somebody looked at a machine.
fn looks(fleet: &Fleet, name: &str) -> usize {
    let looks = std::fs::read_to_string(fleet.home(name).join("looked"));
    looks.expect("looks").lines().count()
}

/// How often its provider was asked whether a machine may be looked at.
fn questions(fakes: &Fakes) -> usize {
    let asked = fakes.asked().into_iter();
    asked.filter(|it| it.ends_with(" may-look")).count()
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_watches_leaves_a_machine_alone_when_its_provider_says_so() {
    let fleet = one_to_leave();
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let may_look = MayLook::default();
    // The user asked for this one.
    let mut found = gather(&providers, &all(), look::LIMIT, None).await;
    assert_eq!((looks(&fleet, "costs"), questions(&fakes)), (1, 0));
    for (round, asked) in [(2, 2), (3, 1)] {
        let before = Some(Earlier {
            found: &found,
            may_look: &may_look,
        });
        let next = gather(&providers, &all(), look::LIMIT, before).await;
        found = next;
        assert_eq!((looks(&fleet, "costs"), looks(&fleet, "web")), (1, round));
        // That one may be looked at counts for a while.
        assert_eq!(questions(&fakes), asked);
    }
    let text = shown(&found);
    let line = text.lines().find(|line| line.contains(" costs "));
    let line = line.expect("a line");
    assert!(line.starts_with("working"), "{text}");
    assert_eq!(line.matches("left alone, as it would cost").count(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn waiting_leaves_a_machine_alone_when_its_provider_says_so() {
    let fleet = one_to_leave();
    let web_working = working("Tabs");
    let mut web_done = finished("Tabs");
    web_done.glance.session_id = web_working.glance.session_id;
    fleet.agents("web", &[web_working]);
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let which = all();
    let waited = wait_for(&providers, &which, None, SOON);
    // `web`'s allowed `may-look` is cached in `MayLook`, so reaching 3 `may-look` calls
    // guarantees `costs`'s follow-up refusal completed and recorded its problem before `web`
    // finishes.
    let finish_after_refusal = async {
        let mut asked = 0;
        while asked < 3
            || std::fs::read_to_string(fleet.home("web").join("looked"))
                .map_or(0, |text| text.lines().count())
                < 2
        {
            asked += questions(&fakes);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        fleet.agents("web", &[web_done]);
    };
    let waited = tokio::time::timeout(Duration::from_secs(3), join(waited, finish_after_refusal))
        .await
        .expect("waiting did not finish within 3s after web completed")
        .0
        .expect("waited");
    assert_eq!(waited.outcome, WaitOutcome::Happened);
    assert!(
        waited
            .problems
            .iter()
            .any(|problem| problem.contains("it would cost something")),
        "{waited:?}"
    );
    assert_eq!(looks(&fleet, "costs"), 1);
    assert!(looks(&fleet, "web") >= 2);
    // It does not wait for ever for what it cannot see, and says why.
    let only = Which::new(&["costs".to_owned()], false);
    let waited = wait_for(&providers, &only, None, SOON).await;
    let waited = waited.expect("waited");
    assert_eq!(waited.outcome, WaitOutcome::Unknown);
    assert!(waited.problems[0].contains("it would cost something"));
    assert_eq!(looks(&fleet, "costs"), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_live_layer_is_named_until_its_process_ends() {
    let fleet = Fleet::new(["web"]);
    let fakes = fleet.fakes();
    let home = fleet.home("web").join(".local/state/bcode/machine-layers");
    std::fs::create_dir_all(&home).unwrap();
    let marker = home.join(format!(".active-{}.abcdef", std::process::id()));
    std::fs::write(&marker, "compiler\n\n").unwrap();
    let providers = fakes.providers();
    let mut found = gather(&providers, &all(), look::LIMIT, None).await;
    let text = shown(&found);
    assert!(
        text.contains("running layer") && text.contains("compiler"),
        "{text}"
    );
    for state in [
        MachineState::Stopped,
        MachineState::Failed,
        MachineState::Running,
    ] {
        found.machines[0].machine.state = state;
        found.machines[0].problem = (state == MachineState::Running).then(|| "unreachable".into());
        let text = shown(&found);
        assert!(
            !text.contains("compiler") && !text.contains("running layer"),
            "{text}"
        );
    }
    std::fs::remove_file(marker).unwrap();
    let text = shown(&gather(&providers, &all(), look::LIMIT, None).await);
    assert!(text.contains("no agent"), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn commands_are_shown_with_the_machine_that_they_are_on() {
    let fleet = Fleet::new(["web", "db"]);
    let fakes = fleet.fakes();
    let mut found = gather(&fakes.providers(), &all(), look::LIMIT, None).await;
    let web = found.machines.iter().find(|one| one.machine.name == "web");
    let web = web.expect("web");
    let run = |machine: &str, on: Option<RunMachine>| {
        let run = serde_json::json!({
            "id": format!("3f9a21c0-{machine}"), "machine": machine, "on": on,
            "command": "cargo test", "state": if on.is_some() { "running" } else { "waiting" },
            "asked_at_ms": found.observed_at_ms - 120_000, "out_bytes": 0, "err_bytes": 0,
        });
        serde_json::from_value::<Run>(run).expect("a command")
    };
    let runs = vec![
        run(
            "web",
            Some(RunMachine {
                provider: web.provider.clone(),
                id: web.machine.id.clone(),
                name: "web".to_owned(),
            }),
        ),
        run("later", None),
    ];
    let of = |names: &[&str]| {
        let names: Vec<_> = names.iter().map(|name| (*name).to_owned()).collect();
        let which = Which::new(&names, names.is_empty());
        let machines: Vec<_> = (found.machines.iter())
            .filter(|one| which.all || names.contains(&one.machine.name))
            .cloned()
            .collect();
        of_these(runs.clone(), &which, &machines)
    };
    assert_eq!(of(&[]), runs);
    assert_eq!(of(&["web"]), runs[..1]);
    assert_eq!(of(&["later"]), runs[1..]);
    assert_eq!(of(&["db"]), []);

    found.runs = runs;
    let text = shown(&found);
    let lines: Vec<_> = text.lines().collect();
    let on = lines.iter().position(|line| line.contains("  web"));
    assert!(lines[on.unwrap()].starts_with("busy "));
    let below = lines[on.expect("web") + 1];
    assert!(below.starts_with("command  "), "{text}");
    assert!(
        below.contains(" 2m ") && below.ends_with("3f9a21c0 cargo test"),
        "{text}"
    );
    let last = lines[lines.len() - 2];
    assert!(
        last.starts_with("command waiting") && last.contains("  later  "),
        "{text}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn one_session_is_shown_and_awaited_alone() {
    let fleet = Fleet::new(["web"]);
    let (mut tabs, docs) = (working("Tabs"), working("Docs"));
    fleet.agents("web", &[tabs.clone(), docs.clone()]);
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let id = docs.glance.session_id;
    let names = [format!("web/{}", &id.to_string()[..30])];
    let one = which(&providers, &names, None).await.expect("a session");
    let flagged = which(&providers, &["web".into()], Some(&id.to_string()[..30]))
        .await
        .unwrap();
    assert_eq!(one.sessions, flagged.sessions);
    let found = gather(&providers, &one, look::LIMIT, None).await;
    let agents = &found.machines[0].look.as_ref().expect("a look").agents;
    let ids: Vec<_> = agents.iter().map(|agent| agent.session_id).collect();
    assert_eq!(ids, [id]);

    // The other one ends, which is of no interest.
    tabs.glance.activity.states = finished("Tabs").glance.activity.states;
    let ends = Some(after(Duration::from_secs(3)));
    let (waited, ()) = join(wait_for(&providers, &one, ends, SOON), async {
        looked_at(&fleet, "web").await;
        fleet.agents("web", &[tabs, docs]);
    })
    .await;
    assert_eq!(waited.expect("waited").outcome, WaitOutcome::TimeIsUp);

    // What works for it asks for something, and so does another one.
    let mut asks = [asking("Below", "p-1", "ls"), asking("Other", "p-2", "ls")];
    asks[0].glance.parent_id = Some(id);
    let below = asks[0].glance.session_id;
    let all = [working("Docs"), asks[1].clone(), asks[0].clone()];
    let all = all.map(|mut one| {
        if one.glance.title.as_deref() == Some("Docs") {
            one.glance.session_id = id;
        }
        one
    });
    fleet.agents("web", &all);
    let waited = wait_for(&providers, &one, ends, SOON).await;
    let waited = waited.expect("waited");
    let agents: Vec<_> = (waited.events.iter())
        .filter_map(|event| Some(event.agent.as_ref()?.session_id))
        .collect();
    assert_eq!(
        (waited.outcome, agents),
        (WaitOutcome::Happened, vec![below])
    );
}

#[tokio::test]
async fn a_session_that_is_not_listed_is_not_taken_for_one_that_ended() {
    let fleet = Fleet::new(["web"]);
    fleet.agents("web", &[finished("Tabs")]);
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let names = [format!("web/{}", bcode_session_models::SessionId::new())];
    let one = which(&providers, &names, None).await.expect("a session");
    let waited = wait_for(&providers, &one, None, SOON).await;
    let waited = waited.expect("waited");
    assert_eq!(waited.outcome, WaitOutcome::Unknown);
    assert!(waited.problems[0].contains("no session"), "{waited:?}");
}

#[tokio::test]
async fn a_machine_that_is_called_like_a_session_is_still_found() {
    let fleet = Fleet::new(["deadbeef"]);
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let provider = &providers.all().await[0].info.provider_id;
    let names = [format!("{provider}/deadbeef")];
    let found = which(&providers, &names, None).await.expect("a machine");
    assert_eq!((found.names, found.sessions), (names.to_vec(), Vec::new()));
}

#[tokio::test]
async fn a_delayed_tool_is_timed_from_its_announcement() {
    let fleet = Fleet::new(["delayed"]);
    let mut agent = working("Test");
    agent.glance.work.tool_wait =
        serde_json::from_value(serde_json::json!({"tool":"Bash","since_ms":123})).unwrap();
    agent.glance.work.last_activity_ms = Some(240_123);
    fleet.agents("delayed", &[agent]);
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let mut found = gather(&providers, &all(), look::LIMIT, None).await;
    found.observed_at_ms = 300_123;
    let text = shown(&found);
    let line = text
        .lines()
        .find(|line| line.starts_with("silent"))
        .unwrap();
    assert_eq!(line.split_whitespace().nth(2), Some("5m"));
    assert!(line.contains("No start confirmed for Bash"));
}

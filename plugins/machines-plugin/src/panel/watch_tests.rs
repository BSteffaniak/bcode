use super::*;
use crate::{
    find::tests::Fakes,
    fleet::{Fleet as Machines, asking, failed, finished, working},
    placement::starts::{Start, State},
};
use bcode_machines_ui::models::Life;

/// Follows machines that fall asleep when nobody uses them, unless `sleepless`. Nothing here is
/// ever given back, as the daemon would not be either.
pub fn watch(
    mut machines: Machines,
    sleepless: bool,
) -> (&'static Machines, &'static Fakes, Watch) {
    // A provider tells which of its machines sleep, also when none does.
    if !sleepless && machines.fake.asleep.is_empty() {
        machines.fake.asleep.push("nobody");
    }
    let machines: &'static Machines = Box::leak(Box::new(machines));
    let fakes: &'static Fakes = Box::leak(Box::new(machines.fakes()));
    let providers = Arc::new(fakes.providers().quietly_after(None));
    let watch = Watch {
        providers: tokio::sync::Mutex::new(Some((providers, Instant::now()))),
        ..Watch::default()
    };
    (machines, fakes, watch)
}

#[test]
fn a_provider_that_was_slow_is_asked_again_soon_a_few_times() {
    let told = |problem: Option<&str>, unusable: Option<&str>| Listed {
        machines: Vec::new(),
        providers: vec![Known {
            info: MachineProviderInfo {
                provider_id: "fake".to_owned(),
                display_name: "Fake".to_owned(),
                problem: unusable.map(str::to_owned),
                not_set_up: false,
                existing: true,
                no_copies: true,
                disposable: false,
            },
            offers: Offers::default(),
            undeclared: None,
            lacks_sign_in: false,
            problem: problem.map(str::to_owned),
            allowance: None,
        }],
    };
    let mut seen = Seen::default();
    let mut next = |listed| {
        seen.take_list(listed);
        seen.next_list()
    };
    for _ in 0..SOON_AGAIN {
        assert_eq!(next(told(Some("late"), None)), LIST_SOON);
    }
    assert_eq!(next(told(Some("late"), None)), LIST_EVERY);
    assert_eq!(next(told(None, None)), LIST_EVERY);
    assert_eq!(next(told(Some("late"), None)), LIST_SOON);
    // One that is not set up does not hurry anybody.
    assert_eq!(next(told(None, None)), LIST_EVERY);
    assert_eq!(next(told(Some("no key"), Some("no key"))), LIST_EVERY);
}

#[test]
fn commands_that_nobody_told_are_asked_for_once_more() {
    let watch = Arc::new(Watch::default());
    let mut commands = Commands {
        changed: true,
        ..Commands::default()
    };
    let mut asked = 0;
    while commands.question(&watch).is_some() {
        asked += 1;
        assert!(commands.question(&watch).is_none(), "one at a time");
        commands.told(false);
    }
    assert_eq!(asked, 2);
    commands.changed = true;
    assert!(commands.question(&watch).is_some());
    commands.told(true);
    assert!(commands.question(&watch).is_none());
}

/// Do what [`Watch::follow`] does in one round, and return the machines that were asked.
pub async fn round(watch: &Watch) -> Vec<String> {
    let listed = watch.list().await.expect("list");
    watch.change(|seen| seen.take_list(listed));
    looks(watch).await
}

async fn looks(watch: &Watch) -> Vec<String> {
    let due = watch.change(Seen::due);
    let mut asked = Vec::new();
    for (key, thorough) in due {
        let result = watch.look(&key, thorough).await;
        watch.change(|seen| seen.take_look(&key, result));
        asked.push(key.id);
    }
    asked
}

pub fn key(watch: &Watch, id: &str) -> MachineKey {
    let find = |seen: &Seen| seen.machines.keys().find(|key| key.id == id).cloned();
    watch.read(find).expect("machine")
}

fn life(watch: &Watch, id: &str) -> Life {
    let shown = watch.read(|seen| fleet::fleet(seen, crate::cli::now()));
    let mut machines = shown.machines.into_iter();
    machines.find(|one| one.key.id == id).expect("machine").life
}

/// How often the way to a machine was asked for, which is what wakes one, and all else.
fn reached(fakes: &Fakes) -> usize {
    let asked = fakes.asked();
    asked.iter().filter(|it| it.ends_with(" reach")).count()
}

/// Let what is due be due now.
pub fn let_time_pass(watch: &Watch) {
    watch.change(|seen| {
        for one in seen.machines.values_mut() {
            one.next_look = one.next_look.map(|_| Instant::now());
            one.may_look = None;
            one.answered = None;
            one.attended = None;
        }
    });
}

#[tokio::test]
async fn only_a_machine_on_which_an_agent_works_is_looked_at_again() {
    let machines = Machines::new(["busy", "done", "waits"]);
    machines.agents("busy", &[working("Fix it")]);
    machines.agents("done", &[finished("Fixed it")]);
    machines.agents("waits", &[asking("Which one", "a", "This or that?")]);
    let (machines, fakes, watch) = watch(machines, false);
    assert_eq!(round(&watch).await, ["busy", "done", "waits"]);
    assert_eq!(reached(fakes), 3);

    let alone = |id: &str| {
        let key = key(&watch, id);
        watch.read(|seen| seen.machines[&key].left_alone_since().is_some())
    };
    assert!(!alone("busy") && alone("done") && alone("waits"));
    let way = watch.way(&key(&watch, "done")).await.expect("way");
    let channels = Arc::clone(&way.provider().await.expect("provider").channels);
    // An open connection may count as use.
    assert!(channels.take("done").is_none() && channels.take("waits").is_none());
    for _ in 0..3 {
        let_time_pass(&watch);
        assert_eq!(round(&watch).await, ["busy"]);
    }

    // It has done its work, which is seen once more.
    machines.agents("busy", &[finished("Fixed it")]);
    let_time_pass(&watch);
    assert_eq!(round(&watch).await, ["busy"]);
    let_time_pass(&watch);
    assert_eq!(round(&watch).await, Vec::<String>::new());
}

#[tokio::test]
async fn one_that_its_provider_wants_left_alone_is_only_reached_for_the_user() {
    let mut machines = Machines::new(["costs", "free"]);
    machines.fake.leaves = Some("costs");
    let (_, fakes, watch) = watch(machines, true);
    for _ in 0..3 {
        round(&watch).await;
        let_time_pass(&watch);
    }
    assert_eq!(reached(fakes), 1, "only the other one");
    let costs = key(&watch, "costs");
    let shown = watch.read(|seen| fleet::fleet(seen, crate::cli::now()));
    let one = shown.machines.iter().find(|one| one.key == costs);
    let one = one.expect("machine");
    assert_eq!(one.left_alone.as_deref(), Some("it would cost something"));
    // As `r` does, and as a new task does.
    for asks in [
        (|watch, key| {
            watch.change(|seen| seen.machines.get_mut(key).expect("machine").wanted = true);
        }) as fn(&Watch, &MachineKey),
        Watch::attend,
    ] {
        fakes.asked();
        asks(&watch, &costs);
        assert!(round(&watch).await.contains(&"costs".to_owned()));
        assert_eq!(reached(fakes), 1);
        // And not once more after that. The connection has ended too.
        let_time_pass(&watch);
        round(&watch).await;
        let way = watch.way(&costs).await.expect("way");
        let channels = Arc::clone(&way.provider().await.expect("provider").channels);
        assert!(channels.take("costs").is_none());
        assert_eq!(reached(fakes), 0);
        let_time_pass(&watch);
    }
}

#[tokio::test]
async fn a_machine_that_the_user_uses_is_looked_at_for_a_while() {
    let (_, _, watch) = watch(Machines::new(["web"]), false);
    round(&watch).await;
    let web = key(&watch, "web");
    watch.attend(&web);
    watch.change(|seen| {
        let one = seen.machines.get_mut(&web).expect("machine");
        one.next_look = Some(Instant::now());
    });
    assert_eq!(looks(&watch).await, ["web"]);
    assert!(watch.read(|seen| seen.machines[&web].next_look.is_some()));
}

#[tokio::test]
async fn one_that_fell_asleep_since_the_last_list_is_not_woken() {
    let mut machines = Machines::new(["naps"]);
    let session = working("Fix it");
    let id = session.glance.session_id;
    machines.agents("naps", &[session]);
    machines.write("naps", "history", "{\"events\": []}");
    machines.fake.asleep = vec!["naps"];
    let (_, fakes, watch) = watch(machines, false);
    round(&watch).await;
    let naps = key(&watch, "naps");
    fakes.set("naps", MachineState::Stopped);
    let_time_pass(&watch);
    fakes.asked();

    // The list still says that it runs.
    assert_eq!(life(&watch, "naps"), Life::Running);
    assert_eq!(looks(&watch).await, ["naps"]);
    assert!(watch.talk(&naps, &id).await.is_none());
    let way = watch.way_now(&naps).await.expect("way");
    assert_eq!(way.machine.state, MachineState::Stopped);
    assert_eq!(reached(fakes), 0);
    round(&watch).await;
    assert_eq!(life(&watch, "naps"), Life::Asleep);
    assert_eq!(reached(fakes), 0);
}

#[tokio::test]
async fn the_conversation_of_one_that_is_left_alone_is_read_once() {
    let machines = Machines::new(["web"]);
    let session = finished("Fixed it");
    let id = session.glance.session_id;
    machines.agents("web", &[session]);
    machines.write("web", "history", "{\"events\": []}");
    let (machines, _, watch) = watch(machines, false);
    round(&watch).await;
    let web = key(&watch, "web");
    let before = std::fs::read_to_string(machines.home("web").join("read")).unwrap_or_default();
    let watch = Arc::new(watch);
    let (sender, mut feed) = mpsc::channel(16);
    let follow = Arc::clone(&watch).follow_conversation(web, id, sender, || None);
    let follow = tokio::spawn(follow);
    // Many times as long as between two reads.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(matches!(feed.try_recv(), Ok(FeedEvent::Snapshot(_))));
    follow.abort();
    let read = std::fs::read_to_string(machines.home("web").join("read")).expect("read");
    assert_eq!(read.lines().count(), before.lines().count() + 1);
}

#[tokio::test]
async fn an_open_panel_leaves_those_that_sleep_or_are_off_alone() {
    let mut machines = Machines::new(["naps", "off"]);
    for machine in &mut machines.fake.machines {
        machine.state = MachineState::Stopped;
    }
    machines.fake.asleep = vec!["naps"];
    let (_, fakes, watch) = watch(machines, false);
    let watch = Arc::new(watch);
    let (sender, mut feed) = mpsc::channel(64);
    let follow = tokio::spawn(Arc::clone(&watch).follow(sender, || None));
    let first = feed.recv().await.expect("a list");
    assert!(matches!(first, FeedEvent::Snapshot(_)));
    // Also when the user wants to see everything anew.
    watch.look_at_all();
    tokio::time::sleep(Duration::from_secs(1)).await;
    follow.abort();
    assert_eq!(life(&watch, "naps"), Life::Asleep);
    assert_eq!(life(&watch, "off"), Life::Stopped);
    assert_eq!(reached(fakes), 0);
    assert_eq!(fakes.changes(), Vec::<String>::new());
}

#[tokio::test]
async fn why_a_machine_is_still_there_that_nobody_needs_is_told_until_it_is_needed() {
    let (_, _, watch) = watch(Machines::new(["unneeded"]), true);
    let mut start = Start::new("unneeded", crate::cli::now());
    start.commitment.provider = "one".to_owned();
    start.state = State::Done;
    start.machine = Some("unneeded".to_owned());
    let starts = Starts::here();
    drop(
        starts
            .reserve(0, |_| ((), Some(start.clone())))
            .expect("made"),
    );
    let told = async || {
        round(&watch).await;
        let shown = watch.read(|seen| fleet::fleet(seen, crate::cli::now()));
        shown.machines[0].needless.clone()
    };
    assert_eq!(told().await, None);
    (starts.is_kept(&start, "nobody can tell", true)).expect("noted");
    assert_eq!(told().await.as_deref(), Some("nobody can tell"));
    starts.has_task("one", "unneeded").expect("noted");
    assert_eq!(told().await, None);
}

#[tokio::test]
async fn machines_that_never_sleep_are_looked_at_as_before() {
    let (_, fakes, watch) = watch(Machines::new(["web"]), true);
    round(&watch).await;
    for _ in 0..2 {
        let_time_pass(&watch);
        assert_eq!(round(&watch).await, ["web"]);
    }
    assert_eq!(reached(fakes), 1, "the connection is kept");
}

#[tokio::test]
async fn fifty_machines_are_asked_some_at_a_time_and_shown_together() {
    let names: Vec<_> = (0..50).map(|n| format!("m{n}")).collect();
    let (_, fakes, watch) = watch(Machines::new(names.iter().map(|name| &**name)), true);
    let listed = watch.list().await.expect("list");
    watch.change(|seen| seen.take_list(listed));
    let first = watch.change(Seen::due);
    assert_eq!(first.len(), AT_ONCE);
    assert_eq!(watch.change(Seen::due).len(), 0);
    // Those that take long hold no other up, but not without a limit.
    let earlier = Instant::now().checked_sub(SLOW).expect("earlier");
    let get_slow = || {
        watch.change(|seen| {
            for one in seen.machines.values_mut() {
                one.looking = one.looking.map(|_| earlier);
            }
        });
    };
    get_slow();
    let second = watch.change(Seen::due);
    assert!(second.len() == AT_ONCE && !second.contains(&first[0]));
    get_slow();
    assert_eq!(watch.change(Seen::due).len(), LOOKS_AT_ONCE - 2 * AT_ONCE);
    get_slow();
    assert_eq!(watch.change(Seen::due).len(), 0);

    let watch = Arc::new(watch);
    let (sender, mut feed) = mpsc::channel(64);
    let redraws = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let redraw: Redraw = {
        let redraws = Arc::clone(&redraws);
        Arc::new(move || {
            redraws.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        })
    };
    let follow = Arc::clone(&watch).follow(sender, move || Some(Arc::clone(&redraw)));
    let follow = tokio::spawn(follow);
    let mut shown = 0;
    loop {
        let event = feed.recv().await.expect("a snapshot");
        shown += 1;
        if let FeedEvent::Snapshot(fleet) = event
            && fleet.machines.len() == 50
            && fleet.machines.iter().all(|one| one.reach == Reach::Reached)
        {
            break;
        }
    }
    follow.abort();
    assert_eq!(reached(fakes), 50);
    assert!(shown < 25, "{shown} times for 50 answers");
    assert!(redraws.load(std::sync::atomic::Ordering::Relaxed) <= shown);
}

#[tokio::test]
async fn the_panel_shows_what_matters_now_first() {
    let machines = Machines::new(["again"]);
    let mut agents = vec![working("Now")];
    agents.extend((0..12).map(|_| failed("Before", "cut off")));
    let mut helper = asking("Helper", "a", "This or that?");
    helper.glance.parent_id = Some(agents[0].glance.session_id);
    agents.push(helper);
    machines.agents("again", &agents);
    let (_, _, watch) = watch(machines, true);
    round(&watch).await;
    let shown = watch.read(|seen| fleet::fleet(seen, crate::cli::now()));
    let again = &shown.machines[0];
    let titles: Vec<_> = again.agents.iter().map(|agent| &*agent.title).collect();
    assert_eq!(titles[..3], ["Helper", "Now", "Before"]);
    assert_eq!(again.present_agents().count(), 2);
    // The others would only be more history.
    assert_eq!(titles.len(), 8);
}

#[tokio::test]
async fn whoever_waits_for_the_daemon_is_told_so_until_it_answers() {
    let machines = Machines::new(["web"]);
    let (_, _, watch) = watch(machines, true);
    let watch = Arc::new(watch);
    // Somebody else asks it already, and it does not answer.
    let held = watch.providers.lock().await;
    let (sender, mut feed) = bcode_machines_ui::Feed::channel();
    let following = tokio::spawn(Arc::clone(&watch).follow(sender, || None));
    let told = feed.events.recv().await;
    assert!(
        matches!(&told, Some(FeedEvent::State(FeedState::Waiting { what })) if what.contains("daemon")),
        "{told:?}"
    );
    drop(held);
    let told = feed.events.recv().await;
    assert_eq!(told, Some(FeedEvent::State(FeedState::Live)));
    let told = feed.events.recv().await;
    assert!(
        matches!(&told, Some(FeedEvent::Snapshot(fleet)) if fleet.machines.len() == 1),
        "{told:?}"
    );
    // Whoever follows it next has nothing to wait for.
    drop(feed);
    following.await.expect("it ends");
    let (sender, mut feed) = bcode_machines_ui::Feed::channel();
    let following = tokio::spawn(Arc::clone(&watch).follow(sender, || None));
    let told = feed.events.recv().await;
    assert!(matches!(&told, Some(FeedEvent::Snapshot(_))), "{told:?}");
    drop(feed);
    following.await.expect("it ends");
}

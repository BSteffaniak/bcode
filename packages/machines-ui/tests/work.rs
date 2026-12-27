//! Starting work, from the form into the session.
mod support;

use bcode_machines_ui::{
    FeedEvent, FeedState, HostError, Outcome,
    models::{
        Choice, Command, Configured, Disk, Doing, Fleet, Life, NewMachine, ProviderState, Reach,
    },
};
use support::{FakeHost, Given, Panel, agent, fleet, key, machine};

const WIDE: (u16, u16) = (140, 50);

fn two() -> Fleet {
    fleet(["one", "two"].map(machine).to_vec())
}

/// Two providers that work, of which the second has sizes and is the usual one.
fn choosy() -> Panel {
    let mut fleet = two();
    fleet.providers[1].state = ProviderState::Ready;
    fleet.providers[1].abilities.sizes = vec![
        Choice::plain("small").about("2 cpu"),
        Choice::plain("large").about("8 cpu"),
    ];
    let host = FakeHost::new();
    host.choices.lock().unwrap().usual_provider = Some("github".to_owned());
    let mut panel = Panel::new(host, WIDE);
    panel.show(fleet);
    panel.pause();
    panel
}

fn new(panel: &mut Panel) -> NewMachine {
    let commands = panel.commands();
    let [Command::Create(new)] = &commands[..] else {
        panic!("{commands:?}\n{}", panel.text());
    };
    new.clone()
}

/// Start work on a new machine, and return what was given to the host.
fn started(panel: &mut Panel) -> Given {
    panel.keys("c");
    panel.paste("Fix the cart");
    panel.keys("enter");
    panel.given().pop().expect("a machine is made")
}

fn done(panel: &mut Panel, given: Given, session: Option<&str>) {
    let outcome = Outcome {
        text: None,
        session: session.map(str::to_owned),
    };
    given.done.send(Ok(outcome)).expect("waited for");
    panel.settle();
}

fn opened(panel: &Panel) -> Vec<String> {
    panel.host.opened.lock().unwrap().clone()
}

/// The machine that `started` makes, once it is listed.
fn with_new() -> Fleet {
    let mut made = machine("shop-1");
    made.agents = vec![agent("s1", "Fix the cart", Doing::Working)];
    fleet(vec![machine("one"), machine("two"), made])
}

#[test]
fn a_prompt_and_enter_start_work_where_it_is_usual() {
    let mut panel = choosy();
    panel.keys("c");
    panel.paste("Fix the cart");
    panel.keys("shift+enter");
    panel.paste("and the total");
    assert!(panel.commands().is_empty(), "that was a new line");
    panel.keys("enter");
    let new = new(&mut panel);
    assert_eq!(new.task.unwrap().text, "Fix the cart\nand the total");
    assert_eq!(new.name, "shop-1");
    assert_eq!(new.provider.as_deref(), Some("github"));
    assert_eq!((new.size, new.disk, new.hours), (None, None, None));
    assert!(!panel.ui.has_dialog());
    assert!(panel.text().contains("shop-1"), "it has a row");
    // The next one gets another name, although this one is not there yet.
    panel.pause();
    panel.keys("c n e x t enter");
    assert_eq!(self::new(&mut panel).name, "shop-2");
}

#[test]
fn a_size_is_chosen_with_the_keyboard_or_the_mouse() {
    let mut panel = choosy();
    panel.keys("c x tab down down enter");
    assert_eq!(new(&mut panel).size.as_deref(), Some("large"));
    panel.pause();
    panel.keys("c y");
    panel.pause();
    panel.click("small, 2 cpu");
    panel.keys("enter");
    let new = new(&mut panel);
    assert_eq!(new.size.as_deref(), Some("small"));
    assert_eq!(new.provider.as_deref(), Some("github"));
}

#[test]
fn what_is_not_signed_in_shows_why_and_is_passed_over() {
    let mut panel = Panel::with(two(), WIDE);
    panel.keys("c x");
    assert!(panel.text().contains("run `gh auth login`"));
    assert!(panel.text().contains("38h left"), "{}", panel.text());
    panel.pause();
    panel.click_last("GitHub Actions");
    panel.keys("down enter");
    let commands = panel.commands();
    assert!(
        matches!(&commands[..], [Command::Task { machine, .. }] if *machine == key("boat", "one")),
        "{commands:?}"
    );
}

#[test]
fn a_provider_without_a_sign_in_gets_it_and_the_form_waits() {
    let signed_out = |fleet: &mut Fleet| {
        fleet.providers.remove(0);
        fleet.providers[0].lacks_sign_in = true;
    };
    let mut before = fleet(Vec::new());
    signed_out(&mut before);
    let mut after = before.clone();
    after.providers[0].state = ProviderState::Ready;
    after.providers[0].lacks_sign_in = false;
    let host = FakeHost::new();
    host.choices.lock().unwrap().usual_provider = Some("github".to_owned());
    let mut panel = Panel::new(host, WIDE);
    panel.show(before);
    panel.keys("c");
    panel.paste("Fix the cart");
    assert!(panel.text().contains("sign in first"), "{}", panel.text());
    panel.keys("enter");
    assert_eq!(opened(&panel), ["github"]);
    assert!(panel.commands().is_empty(), "nothing is made without it");
    assert!(panel.ui.has_dialog());
    panel.show(after);
    assert!(!panel.text().contains("sign in first"), "{}", panel.text());
    panel.pause();
    panel.keys("enter");
    let new = new(&mut panel);
    assert_eq!(new.provider.as_deref(), Some("github"));
    assert_eq!(new.task.unwrap().text, "Fix the cart");
}

#[test]
fn where_nothing_can_be_made_no_form_opens() {
    let mut fleet = fleet(Vec::new());
    fleet.providers.remove(0);
    let mut panel = Panel::with(fleet, WIDE);
    panel.keys("c");
    assert!(panel.commands().is_empty());
    let text = panel.text();
    assert!(
        text.contains("Not possible: ") && !panel.ui.has_dialog(),
        "{text}"
    );
}

#[test]
fn idle_machines_come_first_and_those_out_of_reach_not_at_all() {
    let mut fleet = fleet(["busy", "far", "asleep", "idle"].map(machine).to_vec());
    fleet.machines[0].agents = vec![agent("a", "Old work", Doing::Working)];
    fleet.machines[1].reach = Reach::Unreachable("connection timed out".to_owned());
    fleet.machines[2].life = Life::Asleep;
    let mut panel = Panel::with(fleet, WIDE);
    panel.keys("c");
    let row = |panel: &mut Panel, text: &str| panel.find(text).map(|at| at.y);
    let idle = row(&mut panel, "idle · boat.dev, idle").expect("the idle one");
    let busy = row(&mut panel, "busy · boat.dev, an agent works there").expect("the busy one");
    let asleep = row(&mut panel, "asleep · boat.dev, asleep").expect("the one asleep");
    assert!(idle < busy && busy < asleep);
    assert_eq!(row(&mut panel, "far · "), None);
}

#[test]
fn the_selected_machine_gets_the_task_and_several_get_it_at_once() {
    let mut panel = Panel::with(two(), WIDE);
    panel.keys("down t");
    let text = panel.text();
    assert!(text.contains("Where") && text.contains("Start work"));
    panel.paste("Fix the cart");
    panel.keys("enter");
    let commands = panel.commands();
    let [Command::Task { machine, task }] = &commands[..] else {
        panic!("{commands:?}");
    };
    assert_eq!((&*machine.id, &*task.text), ("two", "Fix the cart"));
    panel.pause();
    panel.keys("* t");
    assert!(!panel.text().contains("Where"), "{}", panel.text());
    panel.paste("Update everything");
    panel.keys("enter");
    assert_eq!(panel.commands().len(), 2);
}

#[test]
fn more_is_folded_and_opens_for_what_is_wrong_in_it() {
    let mut panel = Panel::with(two(), WIDE);
    panel.keys("c x");
    let text = panel.text();
    assert!(text.contains("▸ More") && !text.contains("Hours"), "{text}");
    panel.keys("tab tab space");
    let text = panel.text();
    assert!(text.contains("▾ More") && text.contains("Hours"), "{text}");
    panel.keys("tab");
    panel.paste("two");
    // Closed again, it tells what is set.
    panel.keys("shift+tab space");
    let text = panel.text();
    assert!(
        text.contains("name two") && !text.contains("Hours"),
        "{text}"
    );
    // From every other field, enter starts.
    panel.keys("tab enter");
    assert!(panel.commands().is_empty());
    assert!(panel.text().contains("there is one of this name"));
    // The field that is wrong has the keyboard.
    panel.paste("-and-a-half");
    panel.keys("enter");
    assert_eq!(new(&mut panel).name, "two-and-a-half");
}

#[test]
fn fields_of_a_new_machine_are_not_asked_for_one_that_is_there() {
    let mut panel = choosy();
    panel.keys("t tab tab right");
    let text = panel.text();
    assert!(
        text.contains("Harness") && !text.contains("Hours"),
        "{text}"
    );
    panel.keys("shift+tab up up up up up up");
    assert!(panel.text().contains("Hours"), "{}", panel.text());
}

#[test]
fn a_new_machine_begins_with_a_snapshot_of_its_provider() {
    let mut panel = choosy();
    panel.keys("c x");
    panel.pause();
    panel.click("▸ More");
    assert!(!panel.text().contains("Disk"), "github has no snapshot");
    panel.click("boat.dev      ");
    assert!(panel.text().contains("snapshot base"), "{}", panel.text());
    panel.click("snapshot base");
    panel.keys("enter");
    let new = new(&mut panel);
    assert_eq!(new.disk, Some(Disk::Snapshot("boat/base".to_owned())));
    assert_eq!(new.provider.as_deref(), Some("boat"));
}

#[test]
fn enter_leads_into_the_session_once_the_machine_is_listed() {
    let mut panel = Panel::with(two(), WIDE);
    let given = started(&mut panel);
    (given.progress)("it starts".to_owned());
    panel.settle();
    let text = panel.text();
    assert!(text.contains("it starts"), "its details tell: {text}");
    done(&mut panel, given, Some("s1"));
    assert!(opened(&panel).is_empty(), "it is not listed yet");
    panel.show(with_new());
    assert_eq!(opened(&panel), ["s1"]);
    // Once is enough.
    panel.show(with_new());
    assert_eq!(opened(&panel), ["s1"]);
}

#[test]
fn nothing_takes_the_screen_from_somebody_who_went_on() {
    for keys in ["down", "/", "?", "c", ":"] {
        let mut panel = Panel::with(two(), WIDE);
        let given = started(&mut panel);
        panel.pause();
        panel.keys(keys);
        panel.show(with_new());
        done(&mut panel, given, Some("s1"));
        assert!(opened(&panel).is_empty(), "{keys}");
        if keys == "down" {
            let text = panel.text();
            assert!(text.contains("shop-1: the agent has the task"), "{text}");
        }
    }
}

#[test]
fn a_task_for_a_machine_leads_into_its_session() {
    let mut panel = Panel::with(two(), WIDE);
    panel.keys("c x");
    panel.pause();
    panel.click("two · boat.dev, idle");
    panel.keys("enter");
    let given = panel.given().pop().expect("a task");
    done(&mut panel, given, Some("s2"));
    assert_eq!(opened(&panel), ["s2"]);
}

#[test]
fn without_a_prompt_the_machine_itself_opens() {
    let mut panel = Panel::with(two(), WIDE);
    panel.keys("t enter");
    assert_eq!(opened(&panel), ["machine one"]);
    assert!(panel.commands().is_empty() && !panel.ui.has_dialog());
    panel.pause();
    panel.keys("c enter");
    let given = panel.given().pop().expect("a machine is made");
    assert!(matches!(&given.command, Command::Create(new) if new.task.is_none()));
    panel.show(with_new());
    done(&mut panel, given, None);
    assert_eq!(opened(&panel), ["machine one", "machine shop-1"]);
}

#[test]
fn without_a_place_for_the_session_its_conversation_is_shown() {
    let mut host = FakeHost::new();
    host.can_open = false;
    let mut panel = Panel::new(host, WIDE);
    panel.show(two());
    panel.pause();
    let given = started(&mut panel);
    panel.show(with_new());
    done(&mut panel, given, Some("s1"));
    assert!(opened(&panel).is_empty());
    let followed = panel.host.followed.lock().unwrap().clone();
    assert_eq!(&*followed.last().expect("one is followed").session, "s1");
}

#[test]
fn what_was_written_is_kept_until_it_is_started() {
    let mut panel = Panel::with(two(), WIDE);
    panel.keys("c");
    panel.paste("Fix the cart");
    panel.keys("esc");
    panel.pause();
    let given = {
        panel.keys("c enter");
        panel.given().pop().expect("a machine is made")
    };
    assert!(matches!(&given.command, Command::Create(new) if new.task.is_some()));
    let failed = Err(HostError::failed("no machine is free"));
    given.done.send(failed).expect("waited for");
    panel.settle();
    assert!(panel.text().contains("no machine is free"));
    panel.pause();
    panel.keys("c");
    assert!(panel.text().contains("Fix the cart"), "{}", panel.text());
    panel.keys("enter");
    assert_eq!(panel.commands().len(), 1);
    panel.pause();
    panel.keys("c");
    let text = panel.text();
    assert!(
        text.contains("Empty: makes a machine"),
        "it is started: {text}"
    );
}

#[test]
fn a_narrow_form_puts_what_is_left_below_the_name() {
    let mut fleet = two();
    fleet.machines[0].name = "買い物かごの合計を直す機械".to_owned();
    let mut panel = Panel::with(fleet, (44, 40));
    panel.keys("c");
    let lines = panel.lines();
    let last = |text: &str| lines.iter().rposition(|line| line.contains(text));
    let (name, left) = (last("買い物かご"), last("3h left"));
    assert!(name.is_some() && left > name, "{}", lines.join("\n"));
    for size in [(0, 0), (1, 1), (5, 3), (12, 9), (30, 12), (44, 40)] {
        panel.size = size;
        for keys in ["", "tab", "down", "tab", "space"] {
            panel.keys(keys);
            for line in panel.lines() {
                let width = bmux_tui::text_width::display_width(&line);
                assert!(width <= usize::from(size.0), "{size:?}: {line}");
            }
        }
        panel.keys("shift+tab shift+tab");
    }
}

/// Two providers that work, and nobody said which is the usual one.
fn undecided() -> Fleet {
    let mut fleet = two();
    fleet.providers[1].state = ProviderState::Ready;
    fleet
}

#[test]
fn the_agent_that_got_the_task_is_shown_and_not_an_older_one() {
    let mut host = FakeHost::new();
    host.can_open = false;
    let mut panel = Panel::new(host, WIDE);
    let mut one = machine("one");
    one.agents = vec![agent("old", "Old work", Doing::NeedsAnswer)];
    panel.show(fleet(vec![one.clone()]));
    panel.pause();
    let shown = |panel: &Panel| {
        let agent = panel.ui.selected_agent().expect("an agent");
        agent.id.clone()
    };
    assert_eq!(shown(&panel), "old");
    panel.keys("t x enter");
    let given = panel.given().pop().expect("a task");
    done(&mut panel, given, Some("new"));
    // The machine has not told of it yet.
    assert_eq!(shown(&panel), "old");
    assert!(panel.text().contains("it is ready"), "{}", panel.text());
    one.agents
        .push(agent("new", "Fix the cart", Doing::Working));
    panel.show(fleet(vec![one.clone()]));
    assert_eq!(shown(&panel), "new");
    let followed = panel.host.followed.lock().unwrap().clone();
    assert_eq!(&*followed.last().expect("one is followed").session, "new");
    assert_eq!(
        panel.ui.message(),
        Some("one: the agent has the task"),
        "nothing else is told"
    );
    panel.pause();
    panel.show(fleet(vec![one]));
    assert_eq!(shown(&panel), "new", "it stays");
    // What is written goes there.
    panel.keys("m h i enter");
    let commands = panel.commands();
    assert!(
        matches!(&commands[..], [Command::Message { session, .. }] if session.session == "new"),
        "{commands:?}"
    );
}

#[test]
fn what_is_never_listed_is_not_waited_for_forever() {
    let mut panel = Panel::with(two(), WIDE);
    let given = started(&mut panel);
    done(&mut panel, given, Some("s1"));
    // It is done, so that nobody is asked whether to leave.
    assert!(panel.keys("q").exit);
    panel.start += std::time::Duration::from_secs(61);
    panel.settle();
    let text = panel.text();
    assert!(text.contains("the list does not show it yet"), "{text}");
    assert!(!text.contains("being created"), "{text}");
    assert!(opened(&panel).is_empty());
}

#[test]
fn the_only_provider_is_not_named_so_that_a_configured_size_counts() {
    let mut panel = Panel::with(two(), WIDE);
    let mut choices = support::choices();
    choices.configured = vec![Configured {
        profile: Some("rust".to_owned()),
        provider: "boat".to_owned(),
        size: Some("small".to_owned()),
        hours: 4.0,
        named: false,
    }];
    panel.tell_choices(FeedEvent::Snapshot(choices));
    panel.keys("c x");
    let text = panel.text();
    let terms = "size small · price not known · ends by itself after 4h";
    assert!(text.contains(terms) && text.contains("hours 4"), "{text}");
    panel.keys("enter");
    let new = new(&mut panel);
    assert_eq!((new.provider, new.size), (None, None));
}

#[test]
fn nothing_is_made_before_the_settings_are_known() {
    let mut host = FakeHost::new();
    host.reading = true;
    let mut panel = Panel::new(host, WIDE);
    panel.show(undecided());
    panel.pause();
    panel.keys("c");
    assert!(!panel.ui.has_dialog());
    assert!(panel.text().contains("still being read"));
    // A machine that is there can have work, and a new one not yet.
    panel.keys("t x tab up up up enter");
    assert!(panel.commands().is_empty());
    assert!(panel.text().contains("still being read"));
    panel.keys("esc");
    panel.tell_choices(FeedEvent::State(FeedState::Stale {
        reason: "line 3 is odd".to_owned(),
    }));
    panel.keys("c");
    assert!(!panel.ui.has_dialog());
    assert!(panel.text().contains("line 3 is odd"));

    let mut choices = support::choices();
    choices.usual_provider = Some("github".to_owned());
    panel.tell_choices(FeedEvent::Snapshot(choices));
    panel.keys("c enter");
    assert_eq!(new(&mut panel).provider.as_deref(), Some("github"));
}

#[test]
fn an_open_form_follows_what_changes_and_keeps_what_was_chosen() {
    let mut fleet = undecided();
    let mut panel = Panel::with(fleet.clone(), WIDE);
    panel.keys("t x tab tab enter");
    panel.pause();
    panel.keys("tab tab");
    panel.paste("4711");
    // Snapshots arrive late, a machine is new, and the other one works.
    let mut choices = support::choices();
    choices.snapshots[0].name = "late".to_owned();
    panel.tell_choices(FeedEvent::Snapshot(choices));
    fleet.machines[0].agents = vec![agent("a", "Old work", Doing::Working)];
    fleet.machines.push(machine("extra"));
    panel.show(fleet.clone());
    let text = panel.text();
    assert!(text.contains("Start work on one"), "{text}");
    assert!(text.contains("one · boat.dev, an agent works there"));
    let row = |panel: &mut Panel, text: &str| panel.find(text).expect(text).y;
    let (one, two) = (row(&mut panel, "one · boat"), row(&mut panel, "two · boat"));
    assert!(one < two && two < row(&mut panel, "extra · boat"));
    assert!(text.contains("4711"), "{text}");
    // The keyboard is where it was, on the model.
    panel.paste("x");
    assert!(panel.text().contains("4711x"), "{}", panel.text());
    // One that is gone is not replaced by another.
    fleet.machines.remove(0);
    panel.show(fleet);
    let text = panel.text();
    assert!(text.contains("one cannot take work any more"), "{text}");
    panel.keys("enter");
    assert!(panel.commands().is_empty());
    assert!(panel.text().contains("a place is needed"));
    panel.pause();
    panel.click("boat.dev     ");
    assert!(panel.text().contains("snapshot late"), "{}", panel.text());
}

#[test]
fn of_several_providers_none_is_chosen_until_somebody_says_which() {
    let mut panel = Panel::with(undecided(), WIDE);
    panel.keys("c x enter");
    assert!(panel.commands().is_empty());
    let text = panel.text();
    assert!(text.contains("a place is needed"), "{text}");
    // The keyboard is on the places.
    panel.keys("down down enter");
    assert_eq!(new(&mut panel).provider.as_deref(), Some("github"));
    // From then on it is the usual one.
    panel.pause();
    panel.keys("c y enter");
    assert_eq!(new(&mut panel).provider.as_deref(), Some("github"));
    // The host remembers it, too.
    let host = FakeHost::new();
    host.choices.lock().unwrap().last_provider = Some("github".to_owned());
    let mut panel = Panel::new(host, WIDE);
    panel.show(undecided());
    panel.pause();
    panel.keys("c z enter");
    assert_eq!(new(&mut panel).provider.as_deref(), Some("github"));
}

#[test]
fn a_configured_provider_that_does_not_work_is_not_replaced() {
    let host = FakeHost::new();
    host.choices.lock().unwrap().usual_provider = Some("github".to_owned());
    let mut panel = Panel::new(host, WIDE);
    panel.show(two());
    panel.pause();
    panel.keys("c x enter");
    assert!(panel.commands().is_empty());
    assert!(panel.text().contains("a place is needed"));
}

#[test]
fn the_title_and_the_terms_follow_the_chosen_place() {
    let mut panel = choosy();
    panel.keys("t");
    let text = panel.text();
    assert!(text.contains("Start work on one"), "{text}");
    assert!(text.contains("price not known · ends in 3h"), "{text}");
    assert!(text.contains("Empty: Bcode opens there"), "{text}");
    panel.keys("tab up");
    let text = panel.text();
    assert!(text.contains("Start work at boat.dev"), "{text}");
    assert!(text.contains("ends by itself after 2h"), "{text}");
    assert!(text.contains("Empty: makes a machine"), "{text}");
    panel.keys("up tab enter");
    panel.pause();
    let text = panel.text();
    assert!(
        text.contains("Start work at GitHub Actions · large"),
        "{text}"
    );
    // The hours of the form count, also in what is told.
    panel.keys("tab tab tab 5");
    let text = panel.text();
    assert!(text.contains("ends by itself after 5h"), "{text}");
}

#[test]
fn whoever_goes_down_the_places_stays_there() {
    let mut panel = Panel::with(two(), WIDE);
    panel.keys("c x tab down down down down down enter");
    let commands = panel.commands();
    assert!(
        matches!(&commands[..], [Command::Task { machine, .. }] if machine.id == "two"),
        "{commands:?}"
    );
}

#[test]
fn enter_unfolds_more_and_a_held_key_starts_nothing() {
    let mut panel = Panel::with(two(), WIDE);
    panel.keys("c x tab tab");
    assert!(panel.text().contains("unfold"), "{}", panel.text());
    panel.keys("enter enter enter");
    assert!(panel.commands().is_empty());
    assert!(panel.text().contains("▾ More"), "{}", panel.text());
    panel.pause();
    panel.keys("enter");
    assert_eq!(panel.commands().len(), 1);
}

#[test]
fn a_start_that_failed_halfway_goes_on_with_its_machine() {
    let mut panel = Panel::with(two(), WIDE);
    let given = started(&mut panel);
    panel.show(with_new());
    let why = "No agent on shop-1 works on the task: no harness\nGive it later";
    given
        .done
        .send(Err(HostError::failed(why)))
        .expect("waited for");
    panel.settle();
    panel.pause();
    panel.keys("c");
    let text = panel.text();
    assert!(text.contains("Start work on shop-1"), "{text}");
    assert!(text.contains("It failed before: No agent"), "{text}");
    assert!(text.contains("Fix the cart"), "{text}");
    // Leaving changes nothing about that.
    panel.keys("esc c enter");
    let commands = panel.commands();
    let [Command::Task { machine, task }] = &commands[..] else {
        panic!("{commands:?}");
    };
    assert_eq!((&*machine.id, &*task.text), ("shop-1", "Fix the cart"));
    panel.pause();
    panel.keys("c");
    assert!(panel.text().contains("Start work at boat.dev"));
}

#[test]
fn why_a_start_failed_is_told_at_its_own_machine_only() {
    let mut panel = Panel::with(two(), WIDE);
    let given = started(&mut panel);
    panel.show(with_new());
    let failed = |given: Given, why| given.done.send(Err(HostError::failed(why)));
    failed(given, "no harness").expect("waited for");
    panel.settle();
    panel.pause();
    // The text is offered at another machine too, but it did not fail there.
    panel.click("two");
    panel.keys("t");
    let text = panel.text();
    assert!(text.contains("Start work on two"), "{text}");
    assert!(text.contains("Fix the cart"), "{text}");
    assert!(!text.contains("It failed before"), "{text}");
    panel.keys("enter");
    let given = panel.given().pop().expect("a task");
    failed(given, "no space").expect("waited for");
    panel.settle();
    panel.pause();
    panel.keys("t");
    let text = panel.text();
    assert!(text.contains("Start work on two"), "{text}");
    assert!(text.contains("It failed before: no space"), "{text}");
}

#[test]
fn what_is_wrong_with_a_place_goes_away_with_the_choice() {
    let mut panel = Panel::with(two(), WIDE);
    let given = started(&mut panel);
    panel.show(with_new());
    let failed = Err(HostError::failed("no harness"));
    given.done.send(failed).expect("waited for");
    panel.settle();
    panel.pause();
    panel.keys("c tab");
    assert!(panel.text().contains("It failed before"));
    panel.keys("up");
    let text = panel.text();
    assert!(!text.contains("Start work on shop-1"), "{text}");
    assert!(!text.contains("It failed before"), "{text}");
}

#[test]
fn the_message_leads_to_the_agent_that_got_the_task() {
    let mut panel = Panel::with(two(), WIDE);
    let given = started(&mut panel);
    panel.pause();
    panel.keys("down");
    let mut made = with_new();
    let older = agent("old", "Old work", Doing::NeedsAnswer);
    let new = std::mem::replace(&mut made.machines[2].agents, vec![older]);
    panel.show(made.clone());
    done(&mut panel, given, Some("s1"));
    let told = "shop-1: the agent has the task";
    assert!(!panel.text().contains(told), "its agent is not listed yet");
    made.machines[2].agents.extend(new);
    panel.show(made);
    let text = panel.text();
    assert!(
        text.contains(told) && text.contains("There, o opens it"),
        "{text}"
    );
    panel.pause();
    panel.click("shop-1");
    panel.pause();
    panel.keys("o");
    assert_eq!(opened(&panel), ["s1"]);
}

#[test]
fn texts_of_two_starts_are_both_kept() {
    let mut panel = Panel::with(two(), WIDE);
    let first = started(&mut panel);
    panel.pause();
    panel.keys("c");
    panel.paste("Second work");
    let failed = Err(HostError::failed("no machine is free"));
    first.done.send(failed).expect("waited for");
    panel.settle();
    panel.keys("esc");
    panel.pause();
    let text = |panel: &mut Panel| {
        let new = new(panel);
        new.task
            .unwrap_or_else(|| panic!("no task\n{}", panel.text()))
            .text
    };
    panel.keys("c enter");
    assert_eq!(text(&mut panel), "Second work");
    panel.pause();
    panel.keys("c enter");
    assert_eq!(text(&mut panel), "Fix the cart");
}

#[test]
fn a_cancelled_or_dismissed_start_gives_its_text_back() {
    let mut panel = Panel::with(two(), WIDE);
    let given = started(&mut panel);
    panel.pause();
    panel.keys("shift+k");
    assert!(given.done.is_closed(), "it was cancelled");
    panel.keys("c enter");
    let given = panel.given().pop().expect("it is started again");
    let task = given.command.clone();
    let Command::Create(new) = task else {
        panic!("{task:?}");
    };
    assert_eq!(new.task.expect("a task").text, "Fix the cart");
    let failed = Err(HostError::failed("no machine is free"));
    given.done.send(failed).expect("waited for");
    panel.settle();
    // Until the message about it is gone.
    panel.start += std::time::Duration::from_secs(9);
    panel.settle();
    panel.keys("shift+k c");
    assert!(!panel.text().contains("no machine is free"));
    assert!(panel.text().contains("Fix the cart"));
}

#[test]
fn a_disk_of_another_machine_and_a_place_are_of_the_chosen_provider() {
    let mut fleet = undecided();
    fleet.providers[1].abilities.places = vec![Choice::plain("me/shop")];
    let host = FakeHost::new();
    host.choices.lock().unwrap().usual_provider = Some("boat".to_owned());
    let mut panel = Panel::new(host, WIDE);
    panel.show(fleet);
    panel.pause();
    panel.keys("c x");
    panel.pause();
    panel.click("▸ More");
    assert!(!panel.text().contains("me/shop"));
    panel.click("copy of two");
    panel.click_last("GitHub Actions");
    assert!(!panel.text().contains("copy of two"));
    panel.click("me/shop");
    panel.keys("enter");
    let there = new(&mut panel);
    assert_eq!(there.place.as_deref(), Some("me/shop"));
    assert_eq!(there.disk, None);
    panel.pause();
    panel.keys("c y");
    panel.pause();
    panel.click("▸ More");
    panel.click("copy of two");
    panel.keys("enter");
    let copy = new(&mut panel);
    assert_eq!(copy.disk, Some(Disk::Machine("boat/two".to_owned())));
    assert_eq!(copy.place, None);
}

#[test]
fn what_is_not_known_of_a_machine_is_not_called_idle() {
    let mut fleet = fleet(["quiet", "odd", "idle"].map(machine).to_vec());
    fleet.machines[0].reach = Reach::Unasked;
    fleet.machines[1].agents = vec![agent("a", "Old work", Doing::Unknown)];
    let mut panel = Panel::with(fleet, WIDE);
    panel.keys("c");
    let text = panel.text();
    for name in ["quiet", "odd"] {
        let told = format!("{name} · boat.dev, not known what it does");
        assert!(text.contains(&told), "{text}");
    }
}

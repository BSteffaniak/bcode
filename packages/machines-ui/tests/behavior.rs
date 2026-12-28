//! What the panel does.
mod support;

use std::collections::{BTreeMap, BTreeSet};

use bcode_machines_ui::{
    FeedEvent, FeedState, Focus, HostError, Outcome,
    models::{
        Abilities, Ability, Answer, Ask, AskKind, Choice, Command, Conversation, Direction, Doing,
        Entry, Fleet, Life, MachineStatus, OffUntil, OwnAction, Parameter, QuestionAnswer,
        Relevance, Replaced, Speaker,
    },
};
use bmux_tui::{
    event::{MouseButton, MouseEventKind},
    geometry::Point,
    style::Color,
};
use support::{Panel, agent, fleet, key, machine, many, permission, question, talk};

const WIDE: (u16, u16) = (140, 40);

/// Three machines without agents.
fn three() -> Fleet {
    fleet(["one", "two", "three"].map(machine).to_vec())
}

fn asking(ask: Ask) -> Fleet {
    asking_all(vec![ask])
}

fn asking_all(asks: Vec<Ask>) -> Fleet {
    let mut agent = agent("a", "Fix the cart", Doing::NeedsAnswer);
    agent.asks = asks;
    let mut one = machine("one");
    one.agents = vec![agent];
    fleet(vec![one])
}

fn machines_of(commands: &[Command]) -> BTreeSet<String> {
    commands
        .iter()
        .filter_map(|command| Some(command.machine()?.id.clone()))
        .collect()
}

#[test]
fn an_action_is_for_the_marked_machines() {
    let mut panel = Panel::with(three(), WIDE);
    panel.keys("space j space u");
    let commands = panel.commands();
    assert_eq!(commands.len(), 2);
    assert!(
        commands
            .iter()
            .all(|command| matches!(command, Command::Sync { .. }))
    );
    // Marks end with the action, so that the next one is for the selected machine alone.
    panel.keys("u");
    assert_eq!(panel.commands().len(), 1);
}

#[test]
fn all_shown_machines_are_marked_and_unmarked_at_once() {
    let mut panel = Panel::with(three(), WIDE);
    panel.keys("*");
    assert!(panel.text().contains("3 marked"), "{}", panel.text());
    panel.keys("* u");
    assert_eq!(panel.commands().len(), 1);
}

#[test]
fn a_filter_leaves_what_fits_and_marking_all_takes_only_that() {
    let mut panel = Panel::with(three(), WIDE);
    panel.keys("/ t w o enter");
    let text = panel.text();
    assert!(
        text.contains("two") && !text.contains("three"),
        "the others are gone:\n{text}"
    );
    panel.keys("* u");
    assert_eq!(
        machines_of(&panel.commands()),
        BTreeSet::from(["two".to_owned()])
    );
    panel.keys("escape");
    assert!(panel.text().contains("three"));
}

#[test]
fn a_permission_is_answered_in_place() {
    for (keys, answer) in [
        ("a", Answer::Allow { remember: false }),
        ("shift+a", Answer::Allow { remember: true }),
        ("d", Answer::Deny),
    ] {
        let mut panel = Panel::with(asking(permission("p1")), WIDE);
        assert!(
            panel.text().contains("cargo publish --dry-run"),
            "what is asked is shown"
        );
        panel.keys(keys);
        let commands = panel.commands();
        let [
            Command::Answer {
                ask,
                answer: given,
                session,
            },
        ] = &commands[..]
        else {
            panic!("{commands:?}");
        };
        assert_eq!((&**ask, &*session.session), ("p1", "a"));
        assert_eq!(*given, answer);
        // It is not asked twice.
        panel.keys(keys);
        assert!(panel.commands().is_empty());
    }
}

#[test]
fn an_answer_that_did_not_arrive_is_asked_for_again() {
    let mut panel = Panel::with(asking(permission("p1")), WIDE);
    panel.keys("a");
    let given = panel.given().pop().expect("an answer");
    assert!(!panel.text().contains("cargo publish"));
    given
        .done
        .send(Err(HostError::failed("the connection ended")))
        .expect("waited for");
    panel.settle();
    let text = panel.text();
    assert!(text.contains("cargo publish"), "{text}");
    assert!(text.contains("the connection ended"), "{text}");
}

#[test]
fn questions_are_answered_one_after_the_other() {
    let mut panel = Panel::with(asking(question("q1")), WIDE);
    panel.keys("2");
    assert!(panel.commands().is_empty(), "there is another question");
    panel.pause();
    panel.click("fmt");
    panel.click("tests");
    panel.keys("enter");
    let commands = panel.commands();
    let [
        Command::Answer {
            answer: Answer::Questions { answers },
            ..
        },
    ] = &commands[..]
    else {
        panic!("{commands:?}\n{}", panel.text());
    };
    let chosen = |values: &[&str]| QuestionAnswer {
        chosen: values.iter().map(|value| (*value).to_owned()).collect(),
        text: None,
    };
    assert_eq!(*answers, [chosen(&["Postgres"]), chosen(&["fmt", "tests"])]);
}

#[test]
fn a_message_goes_to_the_agent_and_comes_back_when_it_fails() {
    let mut one = machine("one");
    one.agents = vec![agent("a", "Fix the cart", Doing::Working)];
    let mut panel = Panel::with(fleet(vec![one]), WIDE);
    panel.keys("m");
    // Letters are text now, and no actions.
    panel.paste("quit the loop");
    panel.keys("enter");
    let given = panel.given().pop().expect("a message");
    assert!(
        matches!(&given.command, Command::Message { text, .. } if text == "quit the loop"),
        "{:?}",
        given.command
    );
    given
        .done
        .send(Err(HostError::failed("no route")))
        .expect("waited for");
    panel.settle();
    let text = panel.text();
    assert!(text.contains("quit the loop") && !text.contains("being sent"));
    assert!(text.contains("no route"), "{text}");
}

#[test]
fn a_message_that_failed_and_what_was_written_since_are_both_kept() {
    let mut one = machine("one");
    one.agents = vec![agent("a", "Fix the cart", Doing::Working)];
    let mut panel = Panel::with(fleet(vec![one]), WIDE);
    panel.keys("m");
    panel.paste("quit the loop");
    panel.keys("enter");
    panel.paste("then run the tests");
    let given = panel.given().pop().expect("a message");
    let failed = HostError::failed("no route");
    given.done.send(Err(failed)).expect("waited for");
    panel.settle();
    panel.keys("enter");
    let commands = panel.commands();
    assert!(
        matches!(&commands[..], [Command::Message { text, .. }]
            if text == "quit the loop\nthen run the tests"),
        "{commands:?}"
    );
}

#[test]
fn progress_is_on_the_row_and_can_be_cancelled() {
    let mut panel = Panel::with(three(), WIDE);
    panel.keys("u");
    let given = panel.given().pop().expect("a command");
    (given.progress)("sending your settings".to_owned());
    panel.settle();
    assert!(panel.text().contains("sending your settings"));
    panel.keys("shift+k");
    assert!(given.done.is_closed(), "the work was dropped");
    let text = panel.text();
    assert!(
        text.contains("· ") && text.contains("stopped waiting. It may still happen"),
        "{text}"
    );
}

#[test]
fn a_failure_stays_until_it_is_dismissed() {
    let mut panel = Panel::with(three(), WIDE);
    panel.keys("u");
    let given = panel.given().pop().expect("a command");
    given
        .done
        .send(Err(HostError::failed("the token expired")))
        .expect("waited for");
    panel.settle();
    // On its row, also after the notice is gone.
    panel.start += std::time::Duration::from_mins(5);
    panel.settle();
    panel.ui.advance(panel.start);
    assert!(panel.text().contains("the token expired"));
    panel.keys("shift+k");
    assert!(!panel.text().contains("the token expired"));
}

#[test]
fn deleting_names_what_would_be_lost_and_needs_a_second_step() {
    let mut panel = Panel::with(fleet(vec![machine("one")]), WIDE);
    panel.keys("shift+d");
    let text = panel.text();
    assert!(text.contains("shop: 2 commits not pushed"), "{text}");
    // The safe answer has the keyboard.
    panel.keys("enter");
    assert!(panel.commands().is_empty());
    panel.keys("shift+d");
    panel.pause();
    panel.click_last("Delete");
    assert!(matches!(&panel.commands()[..], [Command::Delete { .. }]));
}

#[test]
fn a_question_is_not_answered_by_accident() {
    for (keys, opened) in [
        // The key of the action twice, and then what has the keyboard.
        ("shift+d shift+d shift+d", true),
        ("shift+d enter enter enter", false),
        ("x x enter enter", false),
        // Found by typing, where enter is what opens the form for it.
        (": d e l e t e enter enter enter", true),
    ] {
        let mut panel = Panel::with(fleet(vec![machine("one")]), WIDE);
        panel.keys(keys);
        assert!(panel.commands().is_empty(), "{keys}");
        assert_eq!(panel.ui.has_dialog(), opened, "{keys}");
    }
    // The second press of a double click is where the button is.
    let mut panel = Panel::with(fleet(vec![machine("one")]), WIDE);
    panel.keys("shift+d");
    panel.click_last("Delete");
    assert!(panel.commands().is_empty() && panel.ui.has_dialog());
}

#[test]
fn a_held_key_that_sends_a_form_does_not_leave_the_question_after_it() {
    let mut fleet = fleet(vec![machine("one")]);
    let abilities = &mut fleet.providers[0].abilities;
    abilities
        .loses
        .insert(Ability::Extend, "its warmth".to_owned());
    let mut panel = Panel::with(fleet, WIDE);
    panel.keys("e");
    panel.pause();
    panel.keys("enter enter enter");
    assert!(panel.commands().is_empty());
    assert!(panel.text().contains("its warmth"), "{}", panel.text());
    // Once the user can have read it, the same key leaves.
    panel.pause();
    panel.keys("enter");
    assert!(panel.commands().is_empty() && !panel.ui.has_dialog());
}

#[test]
fn nobody_can_agree_before_the_losses_are_known() {
    let mut panel = Panel::with(three(), WIDE);
    let (tell, told) = tokio::sync::oneshot::channel();
    *panel.host.withheld.lock().unwrap() = Some(told);
    panel.keys("shift+d");
    let text = panel.text();
    assert!(text.contains("looking for what is only there"), "{text}");
    panel.pause();
    panel.click_last("Delete");
    // The button that leaves everything as it is keeps the keyboard.
    panel.keys("tab");
    assert!(panel.commands().is_empty() && panel.ui.has_dialog());
    panel.keys("enter");
    assert!(panel.commands().is_empty() && !panel.ui.has_dialog());
    // What the first question asked for is no answer to the next one.
    let (_never, told) = tokio::sync::oneshot::channel();
    *panel.host.withheld.lock().unwrap() = Some(told);
    panel.keys("shift+d");
    tell.send(Ok(Vec::new())).unwrap();
    panel.settle();
    assert!(panel.commands().is_empty());
    assert!(panel.text().contains("looking for what is only there"));
}

#[test]
fn a_question_names_every_machine_and_what_is_not_known() {
    let mut panel = Panel::with(three(), WIDE);
    *panel.host.losses.lock().unwrap() = Err(HostError::failed("it does not answer"));
    panel.keys("x");
    let text = panel.text();
    let name = panel.ui.selected_machine().unwrap().name.clone();
    assert!(text.contains(&format!("Stop {name}?")), "{text}");
    assert!(text.contains("it does not answer"), "{text}");
    panel.keys("escape * shift+d");
    let text = panel.text();
    assert!(text.contains("Delete 3 machines?"), "{text}");
    let asked = &text[text.find("Delete 3 machines?").unwrap()..];
    assert!(
        ["one", "two", "three"]
            .iter()
            .all(|name| asked.contains(name))
    );
}

#[test]
fn what_loses_nothing_is_done_without_a_question() {
    let mut own = machine("tower");
    own.existing = true;
    let mut panel = Panel::with(fleet(vec![own]), WIDE);
    *panel.host.losses.lock().unwrap() = Ok(Vec::new());
    panel.keys("shift+d");
    assert!(!panel.ui.has_dialog());
    assert!(matches!(&panel.commands()[..], [Command::Delete { .. }]));
}

#[test]
fn what_keeps_the_first_list_away_is_told() {
    let mut panel = Panel::new(support::FakeHost::new(), WIDE);
    assert!(panel.text().contains("Looking for your machines"));
    panel.go_offline();
    let text = panel.text();
    assert!(text.contains("the daemon is gone"), "{text}");
    assert!(!text.contains("Looking for"), "{text}");
    let what = "the engine".to_owned();
    panel.publish(FeedEvent::State(FeedState::Waiting { what }));
    let text = panel.text();
    assert!(text.contains("Waiting for the engine"), "{text}");
    panel.keys("c");
    let text = panel.text();
    assert!(text.contains("the engine does not answer yet"), "{text}");
    assert!(!text.contains("no provider is ready"), "{text}");
    assert!(!text.contains("the daemon is gone"), "{text}");
    panel.publish(FeedEvent::State(FeedState::Live));
    assert!(panel.text().contains("Looking for your machines"));
    panel.publish(FeedEvent::Snapshot(three()));
    assert!(panel.text().contains("two"));
}

#[test]
fn stopping_asks_first_only_where_something_may_be_lost() {
    let idle = MachineStatus {
        agents: Vec::new(),
        checkouts: Vec::new(),
        ..machine("idle")
    };
    let mut panel = Panel::with(fleet(vec![idle.clone()]), WIDE);
    *panel.host.losses.lock().unwrap() = Ok(Vec::new());
    panel.keys("x");
    assert!(!panel.ui.has_dialog());
    assert!(
        matches!(&panel.commands()[..], [Command::Stop { agreed: false, .. }]),
        "{}",
        panel.text()
    );
    // The host knows more than the list, which may be old.
    let mut panel = Panel::with(fleet(vec![idle]), WIDE);
    panel.keys("x");
    let text = panel.text();
    assert!(text.contains("shop: 2 commits not pushed"), "{text}");
    assert!(panel.commands().is_empty());
    panel.pause();
    panel.click_last("Stop");
    assert!(matches!(
        &panel.commands()[..],
        [Command::Stop { agreed: true, .. }]
    ));
}

fn every(panel: &mut Panel) -> Vec<Vec<String>> {
    let sizes = [
        (0, 0),
        (1, 1),
        (2, 3),
        (7, 2),
        (12, 5),
        (39, 9),
        (56, 34),
        (100, 14),
        (250, 60),
        (3, 80),
    ];
    sizes
        .map(|size| {
            panel.size = size;
            panel.lines()
        })
        .to_vec()
}

#[test]
fn every_size_can_be_drawn_and_clicked() {
    for keys in ["", ":", "?", "c", "shift+d", "enter", "/"] {
        let mut panel = Panel::with(many(), WIDE);
        panel.say(talk());
        panel.keys(keys);
        for lines in every(&mut panel) {
            let height = u16::try_from(lines.len()).unwrap();
            assert_eq!(height, panel.size.1.min(height));
        }
        for size in [(1, 1), (12, 5), (39, 9)] {
            panel.size = size;
            // Wherever it is clicked, nothing outside of the screen is hit.
            for at in [(0, 0), (size.0 - 1, size.1 - 1), (200, 200)] {
                panel.click_at(Point::new(at.0, at.1));
            }
        }
    }
}

#[test]
fn what_is_selected_and_read_stays_through_resizing() {
    let mut panel = Panel::with(many(), (140, 24));
    while panel
        .ui
        .selected_machine()
        .is_none_or(|one| one.name != "docs")
    {
        panel.keys("j");
    }
    let entries = (0..60)
        .map(|number| Entry {
            at: None,
            speaker: Speaker::Agent,
            text: format!("entry-{number} {}", "and some more words ".repeat(9)),
        })
        .collect();
    panel.say(Conversation {
        entries,
        earlier: false,
    });
    assert!(panel.text().contains("entry-59"), "the end is followed");
    panel.keys("tab");
    panel.keys("pageup pageup pageup");
    let first = |panel: &mut Panel| {
        let text = panel.text();
        let at = text.find("entry-").expect("an entry");
        text[at..].split(' ').next().unwrap().to_owned()
    };
    let read = first(&mut panel);
    assert_ne!(read, "entry-59");
    panel.size = (110, 24);
    let after = first(&mut panel);
    let number = |entry: &str| entry["entry-".len()..].parse::<i32>().unwrap();
    assert!(
        (number(&read) - number(&after)).abs() <= 1,
        "{read} {after}"
    );
    assert_eq!(panel.ui.selected_machine().unwrap().name, "docs");
}

#[test]
fn rows_tabs_and_the_menu_are_reached_with_the_mouse() {
    let mut panel = Panel::with(many(), WIDE);
    panel.click("login");
    assert_eq!(panel.ui.selected_machine().unwrap().name, "login");
    let mut tab = panel.find("Load").expect("the tab before it");
    tab.x += 8;
    panel.click_at(tab);
    assert!(panel.text().contains("Identifier"));
    let row = panel.find("docs").expect("a row");
    panel.mouse(MouseEventKind::Down(MouseButton::Right), row);
    assert_eq!(panel.ui.selected_machine().unwrap().name, "docs");
    let text = panel.text();
    assert!(text.contains("Interrupt the agent"), "{text}");
    panel.click("Interrupt the agent");
    let commands = panel.commands();
    assert!(
        matches!(&commands[..], [Command::Interrupt { .. }]),
        "{commands:?}\n{text}"
    );
    // Where the menu was, the list is again.
    assert!(!panel.text().contains("Interrupt the agent"));
}

#[test]
fn a_narrow_list_shows_the_details_with_a_second_click() {
    let mut panel = Panel::with(many(), (44, 24));
    panel.click("login");
    assert_eq!(panel.ui.selected_machine().unwrap().name, "login");
    assert!(panel.text().contains("cart"), "the list is still there");
    panel.click("login");
    assert!(panel.text().contains("Conversation"), "{}", panel.text());
}

#[test]
fn a_dialog_covers_what_is_under_it() {
    let mut panel = Panel::with(many(), WIDE);
    let row = panel.find("login").expect("a row");
    let before = panel.ui.selected_machine().unwrap().name.clone();
    panel.keys("?");
    panel.click_at(row);
    assert_eq!(panel.ui.selected_machine().unwrap().name, before);
}

#[test]
fn sessions_and_shells_are_opened_by_the_host() {
    let mut one = machine("one");
    one.agents = vec![agent("a", "Fix the cart", Doing::Finished)];
    let mut panel = Panel::with(fleet(vec![one]), WIDE);
    panel.keys("o");
    panel.keys("s");
    assert_eq!(*panel.host.opened.lock().unwrap(), ["a", "one"]);
}

/// A provider that can do little by itself, and one thing that no other can.
fn special() -> Fleet {
    let mut fleet = three();
    let provider = &mut fleet.providers[0];
    provider.abilities = Abilities {
        missing: BTreeMap::from([(
            Ability::Stop,
            "its machines keep nothing once they are off".to_owned(),
        )]),
        limits: BTreeMap::from([(
            Ability::Extend,
            "a machine runs for six hours at most".to_owned(),
        )]),
        longest_hours: BTreeMap::from([(Ability::Extend, 6.0)]),
        loses: BTreeMap::from([(Ability::SignOut, "its saved token".to_owned())]),
        sizes: vec![Choice::plain("small"), Choice::plain("large")],
        places: Vec::new(),
        actions: vec![
            OwnAction {
                id: "defrost".to_owned(),
                title: "Defrost".to_owned(),
                about: "Warms the disk up.".to_owned(),
                of_machine: true,
                ..OwnAction::default()
            },
            OwnAction {
                id: "wipe".to_owned(),
                title: "Wipe the cache".to_owned(),
                about: "Everything in the cache is deleted.".to_owned(),
                loses: Some("the cache with 40 GB".to_owned()),
                of_machine: true,
                parameters: vec![Parameter {
                    id: "depth".to_owned(),
                    title: "Depth".to_owned(),
                    required: true,
                    ..Parameter::default()
                }],
            },
            OwnAction {
                id: "thaw".to_owned(),
                title: "Thaw everything".to_owned(),
                ..OwnAction::default()
            },
        ],
    };
    fleet
}

#[test]
fn whatever_a_provider_says_is_lost_is_asked_for() {
    let mut fleet = special();
    for ability in [Ability::Extend, Ability::Rename, Ability::Create] {
        let abilities = &mut fleet.providers[0].abilities;
        abilities.loses.insert(ability, "its warmth".to_owned());
    }
    for keys in [
        "e enter",
        "shift+r ctrl+a ctrl+k b a c k enter",
        "c n e w enter",
    ] {
        let mut panel = Panel::with(fleet.clone(), WIDE);
        panel.keys(keys);
        assert!(panel.commands().is_empty(), "{keys}");
        let text = panel.text();
        assert!(text.contains("its warmth"), "{keys}: {text}");
        // The safe answer has the keyboard.
        panel.pause();
        panel.keys("enter");
        assert!(!panel.ui.has_dialog() && panel.commands().is_empty());
        if keys.starts_with('c') {
            panel.keys("c");
            assert!(panel.text().contains("│ new "), "what was written is kept");
        }
    }
    let mut panel = Panel::with(fleet, WIDE);
    panel.keys("e");
    panel.keys("enter");
    panel.keys("tab enter");
    let commands = panel.commands();
    assert!(
        matches!(&commands[..], [Command::Agreed { to, .. }] if matches!(**to, Command::Extend { .. })),
        "{commands:?}"
    );
}

#[test]
fn what_a_provider_cannot_do_is_refused_with_its_reason() {
    let mut panel = Panel::with(special(), WIDE);
    panel.keys("x");
    assert!(panel.commands().is_empty());
    let why = "its machines keep nothing once they are off";
    assert!(panel.text().contains(why), "{}", panel.text());
    panel.keys("e");
    let text = panel.text();
    assert!(
        text.contains("a machine runs for six hours at most"),
        "{text}"
    );
    panel.keys("ctrl+a");
    panel.keys("end backspace backspace 9 enter");
    assert!(panel.commands().is_empty());
    assert!(panel.text().contains("at most 6"), "{}", panel.text());
    panel.keys("backspace 5 enter");
    let commands = panel.commands();
    assert!(
        matches!(&commands[..], [Command::Extend { hours, .. }] if (*hours - 5.0).abs() < 0.01),
        "{commands:?}"
    );
}

#[test]
fn a_long_reason_hides_neither_the_action_nor_its_key() {
    let mut panel = Panel::with(special(), (50, 20));
    panel.keys(": s t o p");
    let lines = panel.lines();
    let line = lines.iter().find(|line| line.contains("its machines"));
    let line = line.unwrap_or_else(|| panic!("no reason in\n{}", lines.join("\n")));
    assert!(line.contains(" Stop ") && line.contains(" x "), "{line}");
}

#[test]
fn an_action_of_a_provider_is_shown_and_done_without_knowing_it() {
    let own = |action: &str, on: Option<&str>, arguments: &[(&str, &str)]| Command::Own {
        provider: "boat".to_owned(),
        machine: on.map(|name| key("boat", name)),
        action: action.to_owned(),
        arguments: arguments
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect(),
    };
    let mut panel = Panel::with(special(), WIDE);
    let selected = panel.ui.selected_machine().unwrap().name.clone();
    panel.keys(": d e f r enter");
    assert_eq!(panel.commands(), [own("defrost", Some(&selected), &[])]);
    // One that may lose something is asked for, with what is only there.
    panel.keys(": w i p e enter");
    panel.pause();
    panel.keys("7 enter");
    assert!(panel.commands().is_empty());
    let text = panel.text();
    assert!(
        text.contains("Everything in the cache is deleted"),
        "{text}"
    );
    assert!(text.contains("the cache with 40 GB"), "{text}");
    panel.keys("tab enter");
    assert_eq!(
        panel.commands(),
        [own("wipe", Some(&selected), &[("depth", "7")]).agreed()]
    );
    // One about the provider needs no machine.
    let mut none = special();
    none.machines.clear();
    let mut panel = Panel::with(none, WIDE);
    panel.keys(": t h a w enter");
    assert_eq!(panel.commands(), [own("thaw", None, &[])]);
}

#[test]
fn a_machine_is_renamed_to_what_no_other_is_called() {
    let mut panel = Panel::with(three(), WIDE);
    let selected = panel.ui.selected_machine().unwrap().clone();
    let other = three()
        .machines
        .into_iter()
        .find(|one| one.name != selected.name)
        .unwrap();
    panel.keys("shift+r ctrl+a ctrl+k");
    panel.paste(&other.name);
    panel.keys("enter");
    assert!(panel.commands().is_empty());
    assert!(panel.text().contains("there is one of this name"));
    panel.paste("-2");
    panel.keys("enter");
    assert_eq!(
        panel.commands(),
        [Command::Rename {
            machine: selected.key,
            name: format!("{}-2", other.name)
        }]
    );
}

#[test]
fn one_that_does_not_answer_is_brought_back_after_a_question() {
    let mut panel = Panel::with(three(), WIDE);
    let machine = panel.ui.selected_machine().unwrap().key.clone();
    panel.keys("shift+b");
    panel.settle();
    let text = panel.text();
    assert!(text.contains("Programs there end"), "{text}");
    assert!(text.contains("shop: 2 commits not pushed"), "{text}");
    // The button that leaves everything as it is comes first.
    panel.keys("enter");
    assert!(panel.commands().is_empty());
    panel.keys("shift+b");
    panel.keys("tab enter");
    assert_eq!(panel.commands(), [Command::Recover { machine }]);
}

#[test]
fn a_credential_is_only_revoked_after_a_question_and_replaced_in_the_terminal() {
    let mut panel = Panel::with(three(), WIDE);
    let revoke = |done| Command::Revoke {
        fingerprint: "a1b2c3d4".to_owned(),
        name: "GitHub sign-in a1b2c3d4".to_owned(),
        done,
    };
    for (steps, done) in [("right", false), ("right right", true)] {
        panel.keys("shift+t");
        panel.settle();
        assert!(panel.text().contains("a1b2c3d4, in use"));
        panel.keys("tab");
        panel.keys(steps);
        panel.keys("enter");
        assert!(panel.commands().is_empty());
        let text = panel.text();
        assert!(text.contains("Revoke GitHub sign-in a1b2c3d4?"), "{text}");
        assert!(text.contains("Git and gh on cart"), "{text}");
        // The safe answer has the keyboard.
        panel.pause();
        panel.keys("enter");
        assert!(panel.commands().is_empty());
        panel.keys("shift+t");
        panel.settle();
        panel.keys("tab");
        panel.keys(steps);
        panel.keys("enter");
        panel.pause();
        panel.keys("tab enter");
        assert_eq!(panel.commands(), [revoke(done)]);
    }
    panel.keys("shift+t");
    panel.settle();
    // One that has ended cannot be ended again.
    panel.keys("right tab right enter");
    assert!(panel.text().contains("it has ended already"));
    // The field with the error has the keyboard.
    panel.keys("tab left enter");
    assert_eq!(*panel.host.opened.lock().unwrap(), ["replace claude"]);
    // It is about the kind, so any of that kind will do.
    panel.keys("shift+t");
    panel.settle();
    panel.keys("right tab right right right enter");
    let opened = panel.host.opened.lock().unwrap().clone();
    assert_eq!(opened, ["replace claude", "give claude"]);
    assert!(panel.commands().is_empty());
}

#[test]
fn what_can_be_done_with_a_credential_depends_on_its_kind() {
    let mut panel = Panel::with(three(), WIDE);
    panel.keys("shift+t");
    panel.settle();
    panel.keys("tab right");
    assert!(panel.text().contains("Ends it at its service at once"));
    // The other credential is one that only the user can end.
    panel.keys("shift+tab right");
    let text = panel.text();
    assert!(text.contains("Only you can end it"), "{text}");
    assert!(!text.contains("Ends it at its service at once"), "{text}");
}

#[test]
fn the_result_of_a_revocation_is_shown_whole() {
    let mut panel = Panel::with(three(), WIDE);
    let machines: Vec<_> = (0..60).map(|number| format!("machine{number}")).collect();
    let left = format!("A copy is left on {}.", machines.join(", "));
    let told = Outcome {
        text: Some(format!("It is revoked.\n{left}")),
        session: None,
    };
    for (result, says) in [
        (Ok(told), "revoked"),
        (Err(HostError::failed(left.clone())), "A copy"),
    ] {
        panel.keys("shift+t");
        panel.settle();
        panel.keys("tab right enter");
        panel.pause();
        panel.keys("tab enter");
        let given = panel.given().pop().expect("a command");
        given.done.send(result).expect("somebody waits");
        panel.settle();
        let text = panel.text();
        assert!(text.contains(says) && text.contains("machine59."), "{text}");
        panel.pause();
        panel.keys("enter");
        assert!(!panel.text().contains("machine59."));
    }
}

#[test]
fn a_snapshot_is_kept_and_deleted_after_a_question() {
    let mut panel = Panel::with(three(), WIDE);
    let machine = panel.ui.selected_machine().unwrap().key.clone();
    panel.keys("shift+c enter");
    let name = machine.id.clone();
    assert_eq!(panel.commands(), [Command::SaveSnapshot { machine, name }]);
    panel.keys("shift+x enter");
    assert!(panel.commands().is_empty());
    assert!(panel.text().contains("Delete the snapshot base?"));
    panel.keys("tab enter");
    let (provider, name) = ("boat".to_owned(), "base".to_owned());
    assert_eq!(
        panel.commands(),
        [Command::DeleteSnapshot { provider, name }]
    );
    assert!(panel.text().contains("being done"), "{}", panel.text());
}

#[test]
fn files_are_copied_both_ways_and_to_several_at_once() {
    let mut panel = Panel::with(three(), WIDE);
    let machine = panel.ui.selected_machine().unwrap().key.clone();
    panel.keys("f right tab");
    panel.paste("notes.md");
    panel.keys("enter");
    assert_eq!(
        panel.commands(),
        [Command::Copy {
            machine,
            direction: Direction::Here,
            from: "notes.md".to_owned(),
            to: String::new(),
        }]
    );
    panel.keys("* f");
    assert!(!panel.text().contains("from the machine"));
    panel.keys("tab a enter");
    let commands = panel.commands();
    assert!(commands.len() > 1);
    assert!(commands.iter().all(|command| matches!(
        command,
        Command::Copy {
            direction: Direction::There,
            ..
        }
    )));
}

#[test]
fn what_exists_is_replaced_only_after_a_question() {
    let mut panel = Panel::with(three(), WIDE);
    let machine = panel.ui.selected_machine().unwrap().clone();
    let there = "~/docs/notes.md as it is now";
    let paths = vec!["docs/notes.md".to_owned()];
    *panel.host.replaced.lock().unwrap() = Ok(Replaced {
        lines: vec![there.to_owned()],
        paths: paths.clone(),
    });
    let copy = |panel: &mut Panel| {
        panel.keys("f tab");
        panel.paste("notes.md");
        panel.keys("tab");
        panel.paste("docs/");
        panel.keys("enter");
    };
    copy(&mut panel);
    let text = panel.text();
    let title = format!("Copy files to {}?", machine.name);
    for part in [&*title, there, "is replaced", "Replace"] {
        assert!(text.contains(part), "{part}: {text}");
    }
    assert!(panel.commands().is_empty());
    // Leaving it is what the keyboard is on.
    panel.pause();
    panel.keys("enter");
    assert!(panel.commands().is_empty() && !panel.ui.has_dialog());
    copy(&mut panel);
    panel.keys("tab enter");
    let given = Command::Copy {
        machine: machine.key.clone(),
        direction: Direction::There,
        from: "notes.md".to_owned(),
        to: "docs/".to_owned(),
    };
    // That file alone may be replaced.
    assert_eq!(panel.commands(), [given.agreed_to(paths)]);

    // From it, this computer is what loses something.
    panel.keys("f right tab");
    panel.paste("notes.md");
    panel.keys("enter");
    let text = panel.text();
    assert!(text.contains("This computer"), "{text}");
    panel.keys("escape");

    // The settings too, and also when it cannot be told.
    *panel.host.replaced.lock().unwrap() = Err(HostError::failed("it does not answer"));
    panel.keys("u");
    let text = panel.text();
    let unknown = "it is not known what would be replaced: it does not answer";
    assert!(text.contains(unknown), "{text}");
    assert!(panel.commands().is_empty());
    panel.keys("tab enter");
    let machine = machine.key;
    assert_eq!(panel.commands(), [Command::Sync { machine }.agreed()]);
}

#[test]
fn the_account_at_a_provider_is_managed_from_the_palette() {
    let mut fleet = special();
    fleet.providers[0]
        .abilities
        .missing
        .insert(Ability::Check, "it has nothing to ask".to_owned());
    let mut panel = Panel::with(fleet, WIDE);
    panel.keys(": s i g n space i n enter");
    assert_eq!(*panel.host.opened.lock().unwrap(), ["boat"]);
    panel.keys(": b o a t space c h e c k");
    let text = panel.text();
    assert!(text.contains("it has nothing to ask"), "{text}");
    panel.keys("enter");
    assert!(panel.commands().is_empty());
    panel.keys(": b o a t space o u t enter");
    let text = panel.text();
    assert!(text.contains("its saved token"), "{text}");
    panel.keys("tab enter");
    let provider = "boat".to_owned();
    assert_eq!(panel.commands(), [Command::SignOut { provider }]);
}

#[test]
fn a_stopped_machine_tells_how_long_its_disk_is_kept() {
    let mut one = machine("one");
    one.life = bcode_machines_ui::models::Life::Stopped;
    one.kept_until = Some(support::NOW + 9 * 86_400);
    let mut panel = Panel::with(fleet(vec![one]), WIDE);
    let text = panel.text();
    assert!(text.contains("its disk is kept for 9d"), "{text}");
}

#[test]
fn one_that_is_left_alone_tells_how_old_that_is() {
    let mut one = machine("one");
    one.left_alone_since = Some(support::NOW - 12 * 60);
    let mut panel = Panel::with(fleet(vec![one]), WIDE);
    let text = panel.text();
    assert!(text.contains("seen 12m ago"), "{text}");
    panel.keys("] ] ]");
    let text = panel.text();
    assert!(text.contains("running, and left alone"), "{text}");
}

#[test]
fn one_that_its_provider_wants_left_alone_tells_why() {
    let mut one = machine("one");
    one.left_alone = Some("it would cost something".to_owned());
    one.reach = bcode_machines_ui::models::Reach::Unasked;
    let mut panel = Panel::with(fleet(vec![one]), WIDE);
    let text = panel.text();
    // The list has room for its beginning, and the machine's own tab tells all of it.
    assert!(text.contains("it would cost"), "{text}");
    panel.keys("] ] ]");
    let text = panel.text();
    assert!(
        text.contains("left alone: it would cost something"),
        "{text}"
    );
}

#[test]
fn one_that_sleeps_is_told_apart_and_can_be_used() {
    let mut one = machine("one");
    one.life = bcode_machines_ui::models::Life::Asleep;
    let machine = one.key.clone();
    let mut panel = Panel::with(fleet(vec![one]), WIDE);
    let text = panel.text();
    assert!(text.contains("z one") && text.contains("asleep"), "{text}");
    assert!(text.contains("wakes when it is used"), "{text}");
    // Nothing there is stopped or brought back.
    panel.keys("x shift+b");
    assert!(panel.commands().is_empty() && !panel.ui.has_dialog());
    panel.keys("s");
    assert_eq!(panel.host.opened.lock().unwrap().len(), 1);
    panel.keys("shift+s enter");
    let hours = None;
    assert_eq!(panel.commands(), [Command::Start { machine, hours }]);
}

#[test]
fn what_a_provider_wrote_down_is_shown_or_why_not() {
    let mut panel = Panel::with(three(), WIDE);
    panel.keys("shift+l");
    panel.settle();
    let text = panel.text();
    assert!(text.contains("6.50 hours"), "{text}");
    assert!(text.contains("13:20 the host was restarted"), "{text}");
    panel.keys("escape");
    *panel.host.notes.lock().unwrap() = Err(HostError::failed("it is gone"));
    panel.keys("shift+l");
    panel.settle();
    assert!(panel.text().contains("✗ it is gone"), "{}", panel.text());
}

/// One machine with these agents, and whether each asks for something.
fn team(agents: &[(&str, &str, bool)]) -> Fleet {
    let mut one = machine("one");
    one.agents = agents
        .iter()
        .map(|(id, title, asks)| {
            let doing = if *asks {
                Doing::NeedsAnswer
            } else {
                Doing::Working
            };
            let mut agent = agent(id, title, doing);
            if *asks {
                agent.asks = vec![permission(&format!("{id}-asks"))];
            }
            agent
        })
        .collect();
    fleet(vec![one, machine("two")])
}

fn select(panel: &mut Panel, name: &str) {
    for _ in 0..30 {
        if (panel.ui.selected_machine()).is_some_and(|one| one.name == name) {
            return;
        }
        panel.keys("j");
    }
    panic!("no {name} in\n{}", panel.text());
}

#[test]
fn a_text_stays_with_its_agent_whatever_happens_meanwhile() {
    let calm = team(&[("a", "Fix the cart", false), ("b", "Write docs", false)]);
    let mut panel = Panel::with(calm, WIDE);
    select(&mut panel, "one");
    let session = panel.ui.selected_agent().unwrap().id.clone();
    panel.keys("m x");
    // Another agent there gets more urgent, and then nothing is left of the machine in the list.
    panel.show(team(&[
        ("a", "Fix the cart", session != "a"),
        ("b", "Write docs", session != "b"),
    ]));
    panel.keys("d");
    assert_eq!(panel.ui.focus(), Focus::Composer);
    let mut gone = team(&[("a", "Fix the cart", false), ("b", "Write docs", false)]);
    gone.machines.remove(0);
    panel.show(gone);
    panel.keys("shift+d x enter");
    assert_eq!(panel.ui.focus(), Focus::Composer, "letters are still text");
    assert!(panel.commands().is_empty() && !panel.ui.has_dialog());
    let text = panel.text();
    assert!(text.contains("xdDx"), "what was written is kept:\n{text}");
    assert!(text.contains("cannot be reached now"), "{text}");
    // It comes back, and gets the text.
    panel.show(team(&[
        ("a", "Fix the cart", false),
        ("b", "Write docs", false),
    ]));
    panel.keys("enter");
    let commands = panel.commands();
    assert!(
        matches!(&commands[..], [Command::Message { session: to, text }]
            if to.session == session && text == "xdDx"),
        "{commands:?}"
    );
}

#[test]
fn a_filter_that_drops_the_row_takes_no_text_away() {
    let mut panel = Panel::with(team(&[("a", "Fix the cart", false)]), WIDE);
    panel.keys("/ c a r t enter m h i");
    let mut other = team(&[("a", "Something else", false)]);
    other.machines[0].agents[0].branch = None;
    panel.show(other);
    panel.keys("d enter");
    let commands = panel.commands();
    assert!(
        matches!(&commands[..], [Command::Message { text, .. }] if text == "hid"),
        "{commands:?}"
    );
}

#[test]
fn a_message_does_not_become_an_answer_by_itself() {
    let mut calm = asking(question("q1"));
    calm.machines[0].agents[0].asks.clear();
    let mut panel = Panel::with(calm, WIDE);
    panel.keys("m g o");
    panel.show(asking(question("q1")));
    panel.pause();
    panel.keys("enter enter");
    assert!(panel.commands().is_empty());
    let text = panel.text();
    assert!(text.contains("It asks something now"), "{text}");
    // Now it is known where it goes.
    panel.pause();
    panel.keys("enter");
    assert!(panel.commands().is_empty(), "there is another question");
    assert!(panel.text().contains("Question 2 of 2"));
}

#[test]
fn what_is_asked_about_a_machine_is_answered_also_without_an_agent_there() {
    let running = machine("one");
    let mut off = machine("one");
    off.life = Life::Stopped;
    let mut busy = machine("one");
    busy.agents = vec![agent("a", "Fix the cart", Doing::Working)];
    for mut one in [running, off, busy] {
        let life = one.life;
        one.asks = vec![permission("size")];
        let mut panel = Panel::with(fleet(vec![one.clone()]), WIDE);
        let text = panel.text();
        assert!(text.contains("Approve once"), "{life:?} {text}");
        panel.keys("a");
        let commands = panel.commands();
        assert!(
            matches!(
                &commands[..],
                [Command::Answer { session, ask, answer: Answer::Allow { .. } }]
                    if ask == "size" && session.machine == one.key && session.session.is_empty()
            ),
            "{commands:?}"
        );
        // It is not asked again until it is gone.
        panel.show(fleet(vec![one]));
        assert!(!panel.text().contains("Approve once"));
    }
    // What an agent asks holds it up, and comes first.
    let mut both = asking(permission("p1"));
    both.machines[0].asks = vec![permission("size")];
    let mut panel = Panel::with(both, WIDE);
    assert!(panel.text().contains("1 more after this"));
    panel.keys("a");
    panel.pause();
    panel.keys("a");
    let asked: Vec<_> = (panel.commands().into_iter())
        .map(|command| match command {
            Command::Answer { ask, session, .. } => (ask, session.session),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(
        asked,
        [
            ("p1".to_owned(), "a".to_owned()),
            ("size".to_owned(), String::new())
        ]
    );
}

#[test]
fn a_held_key_or_a_double_click_answers_one_request_only() {
    let two = || asking_all(vec![permission("p1"), permission("p2")]);
    let asked = |panel: &mut Panel| -> Vec<String> {
        let commands = panel.commands().into_iter();
        commands
            .map(|command| match command {
                Command::Answer { ask, .. } => ask,
                other => panic!("{other:?}"),
            })
            .collect()
    };
    let mut panel = Panel::with(two(), WIDE);
    panel.keys("a a a");
    panel.keys("shift+a a");
    assert!(panel.text().contains("Allowed. Next request"));
    assert_eq!(asked(&mut panel), ["p1"]);
    panel.pause();
    panel.keys("a a");
    assert!(panel.text().contains("Allowed") && !panel.text().contains("Not possible"));
    assert_eq!(asked(&mut panel), ["p2"]);

    let mut panel = Panel::with(two(), WIDE);
    let button = panel.find("Approve once a").expect("the button");
    panel.click_at(button);
    panel.click_at(button);
    assert_eq!(asked(&mut panel), ["p1"]);
    panel.pause();
    panel.click("Approve once a");
    assert_eq!(asked(&mut panel), ["p2"]);
}

#[test]
fn what_arrives_between_a_frame_and_a_key_changes_nothing() {
    // Another request.
    let mut panel = Panel::with(asking(permission("p1")), WIDE);
    panel.arrive(asking(permission("p2")));
    panel.keys("a");
    let commands = panel.commands();
    assert!(
        matches!(&commands[..], [Command::Answer { ask, .. }] if ask == "p1"),
        "{commands:?}"
    );
    // The new one is on the screen now, but not for long enough.
    panel.keys("a");
    assert!(panel.commands().is_empty());

    // A click where another button is by now.
    let mut panel = Panel::with(asking(permission("p1")), WIDE);
    let button = panel.find("Approve once a").expect("the button");
    let mut longer = asking(permission("p2"));
    longer.machines[0].agents[0].asks[0].kind = AskKind::Permission {
        tool: "shell".to_owned(),
        detail: "one\ntwo\nthree".to_owned(),
        can_remember: false,
    };
    panel.arrive(longer);
    panel.mouse(MouseEventKind::Down(MouseButton::Left), button);
    let commands = panel.commands();
    assert!(
        matches!(&commands[..], [Command::Answer { ask, .. }] if ask == "p1"),
        "{commands:?}"
    );
}

#[test]
fn a_key_does_nothing_to_the_machine_that_took_the_place_of_another() {
    let mut panel = Panel::with(three(), WIDE);
    let first = panel.ui.selected_machine().unwrap().key.clone();
    let mut rest = three();
    rest.machines.retain(|one| one.key != first);
    panel.arrive(rest);
    // The one that was on the screen is meant.
    panel.keys("u");
    assert_eq!(
        panel.commands(),
        [Command::Sync {
            machine: first.clone()
        }]
    );
    let now = panel.ui.selected_machine().unwrap().key.clone();
    assert_ne!(now, first);
    let text = panel.text();
    assert!(
        text.contains(&format!("{} is gone. Now at {}", first.id, now.id)),
        "{text}"
    );
    panel.keys("u x shift+d");
    assert!(panel.commands().is_empty() && !panel.ui.has_dialog());
    panel.pause();
    panel.keys("u");
    let machine = now.clone();
    assert_eq!(panel.commands(), [Command::Sync { machine }]);
    panel.keys("shift+u");
    assert_eq!(panel.commands(), [Command::GoOn { machine: now }]);
}

#[test]
fn one_that_is_off_until_it_is_used_can_be_used() {
    let mut off = machine("off");
    off.life = Life::Stopped;
    off.agents.clear();
    let mut panel = Panel::with(fleet(vec![off.clone()]), WIDE);
    panel.keys("s");
    assert!(panel.host.opened.lock().unwrap().is_empty());

    off.off_until = Some(OffUntil::Used);
    let mut panel = Panel::with(fleet(vec![off]), WIDE);
    let text = panel.text();
    assert!(text.contains("nobody used it"), "{text}");
    panel.keys("s");
    assert_eq!(*panel.host.opened.lock().unwrap(), ["off"]);
}

#[test]
fn agents_go_on_also_on_a_machine_that_is_off_for_the_limit() {
    for (life, rests) in [
        (Life::Stopped, true),
        (Life::Stopping, true),
        (Life::Stopped, false),
    ] {
        let mut off = machine("off");
        (off.life, off.off_until) = (life, rests.then_some(OffUntil::LimitReset));
        let key = off.key.clone();
        let mut panel = Panel::with(fleet(vec![off]), WIDE);
        panel.keys("shift+u");
        let given = rests.then_some(Command::GoOn { machine: key });
        assert_eq!(panel.commands(), Vec::from_iter(given), "{}", panel.text());
    }
}

#[test]
fn what_went_away_behind_a_dialog_is_told_by_its_name() {
    // A form, and a question.
    for key in ["f", "shift+d"] {
        let mut panel = Panel::with(three(), WIDE);
        let first = panel.ui.selected_machine().unwrap().clone();
        panel.keys(key);
        let mut rest = three();
        rest.machines.retain(|one| one.key != first.key);
        panel.show(rest.clone());
        panel.show(rest);
        assert!(panel.ui.has_dialog());
        panel.keys("escape");
        let now = panel.ui.selected_machine().unwrap().name.clone();
        let text = panel.text();
        let told = format!("{} is gone. Now at {now}", first.name);
        assert!(text.contains(&told), "{told}: {text}");
    }
}

#[test]
fn the_palette_does_what_is_highlighted_also_when_its_rows_move() {
    let mut panel = Panel::with(three(), WIDE);
    panel.keys(":");
    // Go to what is possible now, and will not be in a moment.
    let highlighted = |panel: &mut Panel, words: &str| {
        let at = panel.find(words).expect("an action");
        let (buffer, _) =
            bcode_machines_ui::run::render_buffer(&mut panel.ui, WIDE.0, WIDE.1, panel.start);
        let style = |x: u16| buffer.get(Point::new(x, at.y)).unwrap().style.bg;
        style(at.x) != style(at.x - 8)
    };
    while !highlighted(&mut panel, "Copy files to it") {
        panel.keys("down");
    }
    let mut asleep = three();
    for machine in &mut asleep.machines {
        machine.life = Life::Stopped;
    }
    panel.arrive(asleep);
    panel.settle();
    panel.keys("enter");
    // It moved down to the others that cannot be done, and nothing took its place.
    let text = panel.text();
    assert!(text.contains("Not possible: no running machine"), "{text}");
    assert!(panel.commands().is_empty() && !panel.ui.has_dialog());

    // The machine is gone that it was opened for.
    panel.show(three());
    panel.keys(":");
    panel.paste("send settings");
    let selected = panel.ui.selected_machine().unwrap().key.clone();
    let mut rest = three();
    rest.machines.retain(|one| one.key != selected);
    panel.show(rest);
    panel.keys("enter");
    assert!(panel.commands().is_empty());
    let text = panel.text();
    assert!(
        text.contains("choose again") || text.contains("is gone"),
        "{text}"
    );
}

#[test]
fn leaving_names_what_still_runs_and_cancels_nothing() {
    let mut panel = Panel::with(three(), WIDE);
    panel.keys("u");
    let given = panel.given().pop().expect("a command");
    (given.progress)("sending your settings".to_owned());
    assert!(!panel.keys("q").exit);
    let text = panel.text();
    assert!(text.contains("Close the panel?"), "{text}");
    let asked = &text[text.find("Close the panel?").unwrap()..];
    assert!(asked.contains("sending your settings"), "{text}");
    // The safe answer has the keyboard.
    assert!(!panel.keys("enter").exit && !panel.ui.has_dialog());
    panel.keys("ctrl+c");
    assert!(panel.keys("tab enter").exit);
    drop(panel.ui);
    assert!(!given.done.is_closed(), "it goes on");
    // Nothing is asked when nothing runs.
    assert!(Panel::with(three(), WIDE).keys("q").exit);
}

#[test]
fn the_menu_of_an_unmarked_row_is_for_that_row_alone() {
    let mut panel = Panel::with(three(), WIDE);
    panel.keys("space");
    let marked = panel.ui.marked().iter().next().unwrap().clone();
    let other = ["one", "two", "three"]
        .into_iter()
        .find(|name| *name != marked.id)
        .unwrap();
    let menu = |panel: &mut Panel, name: &str| {
        let row = panel.find(&format!("○ {name}")).expect("a row");
        panel.mouse(MouseEventKind::Down(MouseButton::Right), row);
        // The second press of the same button runs nothing.
        panel.mouse(MouseEventKind::Down(MouseButton::Right), row);
        assert!(panel.commands().is_empty() && panel.ui.has_dialog());
        panel.text()
    };
    let text = menu(&mut panel, other);
    assert!(text.contains(&format!("╭ {other} ")), "{text}");
    panel.click("Send settings");
    assert_eq!(
        machines_of(&panel.commands()),
        BTreeSet::from([other.to_owned()])
    );
    // The marks are for what comes next.
    assert_eq!(panel.ui.marked().len(), 1);
    panel.keys("*");
    // Also those that a filter hides.
    panel.keys("/ t w o enter");
    let text = panel.text();
    assert!(text.contains("3 marked, 2 not shown"), "{text}");
    assert!(
        text.contains("for 3 marked machines, 2 not shown"),
        "{text}"
    );
    let row = panel.find("◆ ○ two").expect("a row");
    panel.mouse(MouseEventKind::Down(MouseButton::Right), row);
    let text = panel.text();
    assert!(text.contains("╭ 3 marked machines, 2 not shown"), "{text}");
    panel.click("Send settings");
    assert_eq!(panel.commands().len(), 3);
}

#[test]
fn marked_machines_that_vanish_are_told_and_not_replaced() {
    let mut panel = Panel::with(three(), WIDE);
    panel.keys("j space");
    let marked = panel.ui.marked().iter().next().unwrap().clone();
    let mut rest = three();
    rest.machines.retain(|one| one.key != marked);
    panel.show(rest);
    let text = panel.text();
    assert!(text.contains(&format!("gone now: {}", marked.id)), "{text}");
    panel.keys("u shift+d");
    assert!(panel.commands().is_empty() && !panel.ui.has_dialog());
}

fn long(lines: usize) -> Fleet {
    let detail: Vec<_> = (1..=lines).map(|line| format!("line-{line}.")).collect();
    let mut fleet = asking(permission("p1"));
    fleet.machines[0].agents[0].asks[0].kind = AskKind::Permission {
        tool: "shell".to_owned(),
        detail: detail.join("\n"),
        can_remember: false,
    };
    fleet
}

#[test]
fn a_long_request_is_read_with_the_keyboard() {
    let mut panel = Panel::with(long(200), WIDE);
    panel.say(talk());
    let text = panel.text();
    assert!(
        text.contains("line-1.") && !text.contains("line-60."),
        "{text}"
    );
    assert!(text.contains("more lines"), "{text}");
    panel.keys("tab pagedown");
    let text = panel.text();
    assert!(
        text.contains("│ line-8.") && !text.contains("│ line-1."),
        "{text}"
    );
    panel.keys("shift+g");
    let text = panel.text();
    assert!(
        text.contains("line-200.") && text.contains("this is the end"),
        "{text}"
    );
    // It gets the place of everything below it, and gives it back.
    panel.keys("v");
    let text = panel.text();
    assert!(!text.contains("Write to the agent"), "{text}");
    assert!(text.matches("line-").count() > 20, "{text}");
    assert!(text.contains("Approve a"), "{text}");
    panel.keys("v");
    assert!(panel.text().contains("Write to the agent"));
}

#[test]
fn where_only_the_list_is_shown_nothing_is_answered() {
    let mut panel = Panel::with(long(200), (44, 24));
    panel.keys("a");
    assert!(panel.commands().is_empty());
    let text = panel.text();
    assert!(
        text.contains("line-1.") && text.contains("Read it before"),
        "{text}"
    );
    panel.keys("a");
    assert!(panel.commands().is_empty());
    panel.pause();
    panel.keys("a");
    assert_eq!(panel.commands().len(), 1);
}

#[test]
fn the_second_press_on_an_action_does_not_send_its_form() {
    let mut panel = Panel::with(three(), WIDE);
    panel.keys(": e x t e n d");
    panel.pause();
    let row = panel.find("Extend the time left").expect("a row");
    panel.click_at(row);
    panel.click_last("Extend");
    assert!(panel.commands().is_empty() && panel.ui.has_dialog());
    panel.pause();
    panel.click_last("Extend");
    let given = panel.commands().len();
    assert_eq!(given, 1, "{}", panel.text());
}

#[test]
fn where_nothing_can_be_seen_only_leaving_works() {
    let mut panel = Panel::with(asking(permission("p1")), WIDE);
    for size in [(19, 40), (140, 5)] {
        panel.size = size;
        panel.settle();
        panel.keys("a u : enter escape shift+d tab enter c");
        panel.mouse(MouseEventKind::Down(MouseButton::Left), Point::new(3, 2));
        panel.paste("text");
        assert!(panel.commands().is_empty() && !panel.ui.has_dialog());
        assert!(panel.keys("q").exit);
    }
    // Typed into a text it is a letter, and no reason to leave.
    panel.size = WIDE;
    panel.pause();
    panel.keys("m h");
    panel.size = (19, 5);
    panel.settle();
    assert!(!panel.keys("q").exit);
    assert!(panel.keys("ctrl+c").exit);
}

#[test]
fn the_search_goes_to_the_agent_that_asks_and_back() {
    let team = team(&[
        ("a", "Fix the cart", true),
        ("b", "Write docs", false),
        ("c", "Tidy up", true),
    ]);
    let mut panel = Panel::with(team, WIDE);
    select(&mut panel, "two");
    for id in ["a", "c", "a"] {
        panel.keys("n");
        assert_eq!(panel.ui.selected_agent().unwrap().id, id);
    }
    let text = panel.text();
    assert!(text.contains("p back from there"), "{text}");
    panel.keys("p");
    assert_eq!(panel.ui.selected_machine().unwrap().name, "two");
    panel.keys("p");
    assert_eq!(panel.ui.selected_machine().unwrap().name, "two");
}

#[test]
fn the_agent_of_a_machine_stays_until_another_is_chosen() {
    let calm = team(&[("a", "Fix the cart", false), ("b", "Write docs", false)]);
    let mut panel = Panel::with(calm, WIDE);
    select(&mut panel, "one");
    let shown = panel.ui.selected_agent().unwrap().id.clone();
    let (a, b) = (shown != "a", shown != "b");
    panel.show(team(&[("a", "Fix the cart", a), ("b", "Write docs", b)]));
    panel.pause();
    panel.keys("a i");
    let commands = panel.commands();
    assert!(
        matches!(&commands[..], [Command::Interrupt { session }] if session.session == shown),
        "{commands:?}"
    );
    panel.keys("a");
    let text = panel.text();
    assert!(
        text.contains("! Not possible") && text.contains("does: n"),
        "{text}"
    );
}

fn colors(theme: &bcode_machines_ui::ComponentTheme) -> Vec<Option<Color>> {
    let surfaces = theme.surfaces;
    let states = theme.state_surfaces;
    [
        theme.canvas,
        surfaces.normal,
        surfaces.raised,
        surfaces.overlay,
        surfaces.scrim.unwrap_or_default(),
        theme.text,
        theme.accent,
        theme.title,
        theme.focused,
        theme.hover,
        theme.selected,
        theme.selected_inactive,
        theme.disabled,
        theme.muted,
        theme.link,
        theme.info,
        theme.success,
        theme.warning,
        theme.error,
        states.info,
        states.success,
        states.warning,
        states.error,
        theme.border,
        theme.border_focused,
    ]
    .iter()
    .flat_map(|style| [style.fg, style.bg])
    .chain([None, Some(Color::Default)])
    .collect()
}

/// Themes that differ in every color.
fn themes() -> Vec<bcode_machines_ui::ComponentTheme> {
    use bcode_tui_theme::{
        appearance::{AppearanceSources, ThemePreferences},
        components::component_styles,
    };
    let nowhere = std::path::PathBuf::from("/nowhere");
    [
        "bcode-dark",
        "bcode-light",
        "dracula",
        "solarized",
        "gruvbox",
    ]
    .map(|name| {
        let resolution = AppearanceSources {
            configured: ThemePreferences {
                name: name.to_owned(),
                ..ThemePreferences::default()
            },
            user_config_dir: nowhere.clone(),
            project_root: nowhere.clone(),
            ..AppearanceSources::default()
        }
        .resolve(bmux_tui::capabilities::TerminalBackground::Unknown);
        let theme = resolution.resolved.expect("a bundled theme");
        let accent = theme.color("accent").unwrap_or_default();
        component_styles(Some(&theme), accent).component
    })
    .to_vec()
}

#[test]
fn every_color_is_of_the_theme_also_when_that_changes() {
    let themes = themes();
    let mut panel = Panel::with(many(), WIDE);
    panel.say(talk());
    for keys in ["", "] ] ", ":", "escape ?", "escape c", "escape shift+d"] {
        panel.keys(keys);
        for theme in &themes {
            {
                let mut current = panel.host.theme.lock().unwrap();
                *current = (*theme, current.1 + 1);
            }
            let (buffer, _) =
                bcode_machines_ui::run::render_buffer(&mut panel.ui, WIDE.0, WIDE.1, panel.start);
            let known = colors(theme);
            let mut seen = BTreeSet::new();
            for y in 0..WIDE.1 {
                for x in 0..WIDE.0 {
                    let style = buffer.get(Point::new(x, y)).expect("a cell").style;
                    for color in [style.fg, style.bg] {
                        assert!(
                            known.contains(&color),
                            "{color:?} at {x},{y} after {keys:?} is not of the theme"
                        );
                        seen.insert(format!("{color:?}"));
                    }
                }
            }
            assert!(seen.len() > 3, "{seen:?}");
        }
    }
}

/// A machine with an agent that works and four that ended before, and one that is off.
fn with_older_agents() -> Fleet {
    let mut busy = machine("busy");
    busy.agents = vec![
        agent("a", "Now", Doing::Working),
        agent("b", "Newest", Doing::Finished),
        agent("c", "Second", Doing::Failed),
        agent("d", "Third", Doing::Finished),
        agent("e", "Oldest", Doing::Finished),
    ];
    let mut off = machine("resting");
    off.life = Life::Stopped;
    fleet(vec![busy, machine("spare"), off])
}

#[test]
fn older_agents_share_a_row_until_one_is_selected() {
    let mut panel = Panel::with(with_older_agents(), WIDE);
    // The one that works needs no row beside that of its machine.
    assert_eq!(panel.ui.selected_agent().unwrap().id, "a");
    let text = panel.text();
    assert!(
        text.contains("busy") && text.contains("Now") && text.contains("▸ 4 older"),
        "{text}"
    );
    for title in ["Newest", "Second", "Third", "Oldest"] {
        assert!(!text.contains(title), "{title}: {text}");
    }
    panel.keys("down");
    let text = panel.text();
    assert!(!text.contains("▸"), "{text}");
    for title in ["Newest", "Second", "Third", "Oldest"] {
        assert!(text.contains(title), "{title}: {text}");
    }
    assert_eq!(panel.ui.selected_agent().unwrap().id, "b");
    panel.keys("down down down");
    assert_eq!(panel.ui.selected_agent().unwrap().id, "e");
    panel.keys("down");
    assert_eq!(panel.ui.selected_machine().unwrap().name, "spare");
    assert!(panel.text().contains("▸ 4 older"), "{}", panel.text());
}

#[test]
fn what_is_history_needs_nobody() {
    let with = |name: &str, does: &[Doing]| {
        let mut one = machine(name);
        one.agents = (does.iter().enumerate())
            .map(|(at, doing)| agent(&format!("{name}-{at}"), &format!("{name} {at}"), *doing))
            .collect();
        one
    };
    let mut panel = Panel::with(
        fleet(vec![
            with("again", &[Doing::Working, Doing::Failed]),
            with("better", &[Doing::Finished, Doing::Failed]),
            with("worse", &[Doing::Failed, Doing::Finished]),
            with("asked", &[Doing::Finished, Doing::NeedsAnswer]),
        ]),
        WIDE,
    );
    let text = panel.text();
    let at = |what: &str| text.find(what).unwrap_or_else(|| panic!("{what}: {text}"));
    let order = [
        "needs somebody 3",
        "? asked",
        "✗ worse",
        "✓ better",
        "│ working 1 ",
        "● again",
    ];
    assert!(order.map(at).is_sorted(), "{text}");
    assert!(text.contains("✗ 1 failed"), "{text}");
    // Selected first is the one that matters most, and searched for only what is not history.
    assert_eq!(panel.ui.selected_agent().unwrap().id, "asked-1");
    let mut searched = Vec::new();
    for _ in 0..4 {
        panel.keys("n");
        searched.push(panel.ui.selected_agent().unwrap().id.clone());
    }
    assert_eq!(searched, ["asked-1", "asked-0", "worse-0", "better-0"]);
    // The count of those that failed leaves none whose failure is history.
    panel.click("✗ 1 failed");
    let text = panel.text();
    assert!(text.contains("✗ worse"), "{text}");
    assert!(
        !text.contains("✓ better") && !text.contains("● again"),
        "{text}"
    );
}

#[test]
fn a_failure_beside_an_agent_that_works_needs_somebody() {
    let mut machines = ["beside", "works"].map(machine);
    machines[0].agents = vec![
        agent("goes-on", "Goes on", Doing::Working),
        agent("broke", "Broke", Doing::Failed),
    ];
    machines[1].agents = vec![agent("busy", "Busy", Doing::Working)];
    let mut fleet = fleet(machines.to_vec());
    // It ended while the other one worked already.
    fleet.machines[0].agents[1].relevance = Relevance::Ended;
    let mut panel = Panel::with(fleet, WIDE);
    let text = panel.text();
    for told in ["needs somebody 1", "● 2 working", "✗ 1 failed", "✗ Broke"] {
        assert!(text.contains(told), "{told}: {text}");
    }
    // What works matters most, and what is looked for is the failure rather than the machine.
    assert_eq!(panel.ui.selected_agent().unwrap().id, "goes-on");
    for _ in 0..2 {
        panel.keys("n");
        assert_eq!(panel.ui.selected_agent().unwrap().id, "broke");
    }
}

#[test]
fn one_that_goes_on_by_itself_after_a_limit_is_among_those_that_work() {
    let mut machines = ["asks", "limited", "works"].map(machine);
    for (machine, doing) in
        (machines.iter_mut()).zip([Doing::NeedsAnswer, Doing::Limited, Doing::Working])
    {
        machine.agents = vec![agent(&machine.name, "Fix it", doing)];
    }
    let mut fleet = fleet(machines.to_vec());
    fleet.machines[1].agents[0].relevance = Relevance::Works;
    let mut panel = Panel::with(fleet, WIDE);
    let text = panel.text();
    assert!(
        text.contains("needs somebody 1") && text.contains("│ working 2 "),
        "{text}"
    );
    assert!(text.contains("● 2 working"), "{text}");
    // By provider they are in one group, and the one that asks still comes first.
    panel.keys("b");
    let text = panel.text();
    let at = |what: &str| text.find(what).unwrap_or_else(|| panic!("{what}: {text}"));
    assert!(at("? asks") < at("⧗ limited"), "{text}");
}

#[test]
fn the_head_tells_work_apart_from_being_on() {
    for (size, words) in [
        (WIDE, "● 1 working   ○ 1 on without work   ■ 1 off"),
        ((80, 24), "● 1 working   ○ 1 on without work   ■ 1 off"),
        ((50, 20), "● 1 working ○ 1 no work ■ 1 off"),
        ((34, 20), "● 1 ○ 1 ■ 1"),
    ] {
        let mut panel = Panel::with(with_older_agents(), size);
        let text = panel.text();
        assert!(text.contains(words), "{size:?}: {text}");
        let on = panel.find("○ 1").expect("the count");
        panel.click_at(on);
        let text = panel.text();
        assert!(text.contains("spare"), "{size:?}: {text}");
        assert!(
            !text.contains("● busy") && !text.contains("■ resting"),
            "{size:?}: {text}"
        );
        // Once more, and all of them are there again.
        panel.pause();
        panel.click_at(on);
        assert!(panel.text().contains("● busy"), "{size:?}");
    }
}

#[test]
fn a_filter_finds_older_agents() {
    let mut panel = Panel::with(with_older_agents(), WIDE);
    panel.keys("/ t h i r d");
    let text = panel.text();
    assert!(text.contains("Third") && !text.contains("▸"), "{text}");
}

#[test]
fn machines_that_are_on_are_apart_from_those_that_are_off() {
    let mut panel = Panel::with(with_older_agents(), WIDE);
    let text = panel.text();
    let at = |what: &str| text.find(what).unwrap_or_else(|| panic!("{what}: {text}"));
    assert!(text.contains("3 machines, 2 on"), "{text}");
    assert!(
        at("without work 1") < at("spare") && at("spare") < at("off 1"),
        "{text}"
    );
}

#[test]
fn a_machine_that_nobody_needs_says_why_it_is_still_there() {
    let mut one = machine("web-m2");
    let needed = Panel::with(fleet(vec![one.clone()]), WIDE).text();
    assert!(!needed.contains("still there"), "{needed}");
    one.needless = Some("it is still there: it does not answer".to_owned());
    for size in [WIDE, (80, 30)] {
        let mut panel = Panel::with(fleet(vec![one.clone()]), size);
        if size != WIDE {
            panel.keys("enter");
        }
        let text = panel.text();
        assert!(text.contains("! it is still there: it does"), "{text}");
    }
}

/// Send this to the agent, and tell when it is done.
fn send(panel: &mut Panel, text: &str) -> support::Given {
    panel.paste(text);
    panel.keys("enter");
    let given = panel.given().pop().expect("a message");
    assert!(matches!(&given.command, Command::Message { text: sent, .. } if sent == text));
    given
}

fn fail(panel: &mut Panel, given: support::Given) {
    let failed = HostError::failed("no route");
    given.done.send(Err(failed)).expect("waited for");
    panel.settle();
}

fn sent_text(panel: &mut Panel) -> String {
    match &panel.commands()[..] {
        [Command::Message { text, .. }] => text.clone(),
        other => panic!("{other:?}"),
    }
}

#[test]
fn messages_that_failed_come_back_in_the_order_in_which_they_were_sent() {
    for (first_fails_first, since) in [(true, ""), (false, ""), (true, "third"), (false, "third")] {
        let mut one = machine("one");
        one.agents = vec![agent("a", "Fix the cart", Doing::Working)];
        let mut panel = Panel::with(fleet(vec![one]), WIDE);
        panel.keys("m");
        let first = send(&mut panel, "first");
        let second = send(&mut panel, "second");
        if !since.is_empty() {
            panel.paste(since);
        }
        let order = if first_fails_first {
            [first, second]
        } else {
            [second, first]
        };
        for given in order {
            fail(&mut panel, given);
        }
        panel.keys("enter");
        let expected = format!("first\nsecond\n{since}");
        assert_eq!(sent_text(&mut panel), expected.trim());
    }
}

#[test]
fn a_message_that_failed_does_not_get_into_an_answer() {
    let mut one = machine("one");
    one.agents = vec![agent("a", "Fix the cart", Doing::Working)];
    let mut panel = Panel::with(fleet(vec![one]), WIDE);
    panel.keys("m");
    let message = send(&mut panel, "then run the tests");
    panel.keys("esc");
    let mut only = question("q1");
    if let AskKind::Questions { questions } = &mut only.kind {
        questions.truncate(1);
    }
    panel.show(asking(only));
    panel.pause();
    panel.keys("m");
    panel.paste("Maria");
    fail(&mut panel, message);
    let text = panel.text();
    assert!(text.contains("again after your answer"), "{text}");
    panel.paste("DB");
    panel.keys("enter");
    let commands = panel.commands();
    let [
        Command::Answer {
            answer: Answer::Questions { answers },
            ..
        },
    ] = &commands[..]
    else {
        panic!("{commands:?}");
    };
    assert_eq!(answers[0].text.as_deref(), Some("MariaDB"));
    // Then it is offered again, and goes as the message that it was.
    let text = panel.text();
    assert!(text.contains("then run the tests"), "{text}");
    panel.pause();
    panel.keys("enter");
    assert_eq!(sent_text(&mut panel), "then run the tests");
    assert!(panel.text().matches("then run the tests").count() == 1);
}

#[test]
fn a_message_that_came_back_and_was_changed_stays_whole_when_another_fails() {
    let mut one = machine("one");
    one.agents = vec![agent("a", "Fix the cart", Doing::Working)];
    let mut panel = Panel::with(fleet(vec![one]), WIDE);
    panel.keys("m");
    let first = send(&mut panel, "first");
    let second = send(&mut panel, "second");
    fail(&mut panel, first);
    panel.paste(", and more");
    fail(&mut panel, second);
    panel.keys("enter");
    assert_eq!(sent_text(&mut panel), "second\nfirst, and more");
}
